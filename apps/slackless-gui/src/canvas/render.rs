//! Canvas reader views, document chrome (header, find bar, outline, embedded files strip,
//! updated banner, delete confirmation, keyboard focus regions & shortcuts), and layout
//! orchestration (`F-COLLAB-125..126`, `F-COLLAB-128`, `F-COLLAB-132`, `F-COLLAB-140`,
//! `F-COLLAB-145`, `F-COLLAB-152`, `F-COLLAB-155..156`, `F-COLLAB-158`, `F-COLLAB-160..174`,
//! `F-COLLAB-182..185`, `F-COLLAB-194..196`).

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::rc::Rc;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{InputEvent, Textarea, TextareaState};
use gpui_kit::component::menu::{ContextMenuExt as _, DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Sizable as _, Size, h_flex, v_flex,
};
use gpui_kit::gpui::prelude::FluentBuilder as _;
use gpui_kit::gpui::{
    Anchor, AnyElement, App, AppContext as _, Bounds, ClipboardItem, Div, Element, ElementId,
    Entity, FocusHandle, Focusable as _, FontWeight, GlobalElementId, InspectorElementId,
    InteractiveElement as _, IntoElement, KeyDownEvent, LayoutId, ListOffset, MouseButton,
    ParentElement as _, Pixels, SharedString, Stateful, StatefulInteractiveElement as _,
    Styled as _, Window, div, list, px,
};
use slackless_core::api::CanvasEditOp;
use slackless_core::types::UserId;

use crate::canvas::blocks::{
    CanvasBlockDrag, CanvasBlockRenderCtx, SectionEditCtx, append_section_edit_menu_items,
    build_block_callbacks, render_block, render_drag_handle, render_inline_section_actions_bar,
    render_section_actions_button,
};
use crate::canvas::comments::{render_comments_drawer, sample_comment_threads};
use crate::canvas::editor::{CanvasEditorCtx, render_canvas_editor};
use crate::canvas::export::{canvas_print_allowed, download_canvas_pdf, trigger_canvas_print};
use crate::canvas::format::{canvas_file_markdown, detect_slash_query, is_image_filename};
use crate::canvas::keyboard::{
    CanvasActivation, CanvasFocusRegion, activate_focused_block, clamp_visible_block, cycle_region,
    step_visible_block, toggle_section_actions_visible,
};
use crate::canvas::model::{CanvasBlock, CanvasDoc, fixture};
use crate::canvas::parse::{classify_media_url, resolve_canvas_emoji};
use crate::canvas::share::render_share_panel;
use crate::canvas::{
    CanvasActions, CanvasListEntry, CanvasListItemKind, CanvasPendingScroll, CanvasUiState,
    CanvasUploadCompleteFn, OpenBrowserFn, UploadedCanvasFile, commit_block_edit,
    current_canvas_doc, editor_is_dirty, ensure_focus_handle, mutate_ui, reconcile_live_doc,
    reveal_canvas_list_item, section_replace_op, sync_canvas_list, sync_editor_change, ui_state,
};

/// Shared document-level render context passed to header, banner, body, drawer, and key helpers.
struct CanvasDocCtx<'a> {
    key: &'a str,
    canvas: &'a CanvasDoc,
    server_md: &'a str,
    ui: &'a CanvasUiState,
    actions: &'a CanvasActions,
    can_edit: bool,
    is_fixture: bool,
}

/// The Canvas tab body in fixture mode: scrollable, centered, editable document.
pub fn canvas_view(
    query: &str,
    search: Option<&Entity<TextareaState>>,
    actions: CanvasActions,
    cx: &App,
) -> Stateful<Div> {
    const KEY: &str = "fixture";
    let state = ui_state(KEY, cx);
    let canvas = state.local_doc.unwrap_or_else(fixture);
    render_canvas_doc(KEY, &canvas, None, query, search, actions, cx)
}

/// Native live Canvas reader & editor (`F-COLLAB-125`, `F-COLLAB-132..136`, `F-SHELL-264`,
/// `F-SHELL-266`): shows loading, error state with browser fallback, or the parsed live canvas.
pub fn live_canvas_view(
    file_id: &str,
    loaded: Option<&Result<CanvasDoc, String>>,
    query: &str,
    search: Option<&Entity<TextareaState>>,
    actions: CanvasActions,
    cx: &App,
) -> Stateful<Div> {
    let open_browser = actions.open_browser.clone();
    match loaded {
        None => render_loading_state(open_browser, cx),
        Some(Err(err)) => render_error_state(err, open_browser, cx),
        Some(Ok(doc)) => {
            let state = reconcile_live_doc(file_id, doc, cx);
            let active = state.local_doc.as_ref().unwrap_or(doc);
            render_canvas_doc(
                file_id,
                active,
                Some(doc.to_markdown()),
                query,
                search,
                actions,
                cx,
            )
        }
    }
}

/// Standalone render helper for a popped-out Canvas window (`F-COLLAB-128`, `F-SHELL-148`).
pub fn render_popout_canvas(
    key: &str,
    doc: &CanvasDoc,
    query: &str,
    search: Option<&Entity<TextareaState>>,
    actions: CanvasActions,
    is_fixture: bool,
    cx: &App,
) -> Stateful<Div> {
    let state = if is_fixture {
        ui_state(key, cx)
    } else {
        reconcile_live_doc(key, doc, cx)
    };
    let active = state.local_doc.as_ref().unwrap_or(doc);
    let live_server_md = (!is_fixture).then(|| doc.to_markdown());
    render_canvas_doc(key, active, live_server_md, query, search, actions, cx)
}

/// "Read-only" pill shared by the canvas and list headers.
pub fn read_only_badge(cx: &App) -> Div {
    let theme = cx.theme();
    h_flex()
        .flex_none()
        .items_center()
        .gap_1()
        .px_2()
        .py_0p5()
        .rounded_md()
        .border_1()
        .border_color(theme.border)
        .text_xs()
        .text_color(theme.muted_foreground)
        .child(
            Icon::new(IconName::Lock)
                .text_color(theme.muted_foreground)
                .size(px(12.)),
        )
        .child("Read-only")
}

fn render_loading_state(open_browser: Option<OpenBrowserFn>, cx: &App) -> Stateful<Div> {
    v_flex()
        .id("canvas-loading")
        .size_full()
        .items_center()
        .justify_center()
        .gap_3()
        .text_sm()
        .text_color(cx.theme().muted_foreground)
        .child("Loading canvas…")
        .when_some(open_browser, |col, open| {
            col.child(
                Button::new("canvas-loading-browser")
                    .outline()
                    .with_size(Size::Small)
                    .icon(IconName::ExternalLink)
                    .label("Open in browser")
                    .on_click(move |_, window, cx| open(window, cx)),
            )
        })
}

fn render_error_state(err: &str, open_browser: Option<OpenBrowserFn>, cx: &App) -> Stateful<Div> {
    v_flex()
        .id("canvas-error")
        .debug_selector(|| "canvas-error".to_owned())
        .size_full()
        .items_center()
        .justify_center()
        .gap_3()
        .px_8()
        .text_sm()
        .child(
            div()
                .font_weight(FontWeight::SEMIBOLD)
                .child("Could not load canvas preview"),
        )
        .child(
            div()
                .text_xs()
                .text_color(cx.theme().muted_foreground)
                .child(err.to_owned()),
        )
        .when_some(open_browser, |col, open| {
            col.child(
                Button::new("canvas-err-browser")
                    .debug_selector(|| "canvas-err-browser".to_owned())
                    .outline()
                    .with_size(Size::Small)
                    .icon(IconName::ExternalLink)
                    .label("Open in browser")
                    .on_click(move |_, window, cx| open(window, cx)),
            )
        })
}

fn render_deleted_state(key: &str, is_fixture: bool, cx: &App) -> Stateful<Div> {
    let theme = cx.theme();
    let k_restore = key.to_owned();
    v_flex()
        .id(SharedString::from(format!("canvas-deleted-{key}")))
        .size_full()
        .items_center()
        .justify_center()
        .gap_3()
        .px_8()
        .child(
            Icon::new(IconName::Trash)
                .size(px(28.))
                .text_color(theme.muted_foreground),
        )
        .child(
            div()
                .text_sm()
                .font_weight(FontWeight::SEMIBOLD)
                .child("Canvas deleted"),
        )
        .child(
            div()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child("This canvas has been permanently deleted."),
        )
        .when(is_fixture, |col| {
            col.child(
                Button::new(SharedString::from(format!("canvas-restore-{key}")))
                    .debug_selector(|| format!("canvas-restore-{key}"))
                    .outline()
                    .with_size(Size::Small)
                    .icon(IconName::RotateCcw)
                    .label("Restore sample canvas")
                    .on_click(move |_, window, cx| {
                        mutate_ui(
                            &k_restore,
                            |s| {
                                s.deleted = false;
                                s.confirm_delete = false;
                            },
                            window,
                            cx,
                        );
                    }),
            )
        })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CanvasListSlot {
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
    Block(usize),
}

struct CanvasListRenderData {
    key: String,
    canvas: CanvasDoc,
    server_md: String,
    ui: CanvasUiState,
    actions: CanvasActions,
    can_edit: bool,
    is_fixture: bool,
    needle: String,
    match_note: Option<String>,
    search: Option<Entity<TextareaState>>,
    outline_headings: Vec<(usize, u8, String)>,
    visible_indices: Vec<usize>,
    block_start_ix: usize,
    max_w: Pixels,
    slots: Vec<CanvasListSlot>,
}

/// Custom element that synchronizes [`CanvasUiState::main_scroll`] inside `request_layout`
/// (where `&mut App` is available even before the first interaction creates `CanvasUiStore`)
/// and delegates layout, prepaint, and paint directly to GPUI's virtualized [`list`].
struct CanvasListElement {
    key: String,
    entries: Vec<CanvasListEntry>,
    reader_mode: bool,
    query: String,
    data: Rc<CanvasListRenderData>,
}

impl Element for CanvasListElement {
    type RequestLayoutState = AnyElement;
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        Some(ElementId::Name(SharedString::from(format!(
            "canvas-list-{}",
            self.key
        ))))
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let list_state =
            sync_canvas_list(&self.key, &self.entries, self.reader_mode, &self.query, cx);
        let data = Rc::clone(&self.data);
        let mut list_el = list(list_state, move |ix, _window, cx| {
            render_list_slot(&data, ix, cx)
        })
        .flex_1()
        .min_h_0()
        .w_full()
        .py_6()
        .into_any_element();
        let layout_id = list_el.request_layout(window, cx);
        (layout_id, list_el)
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        list_el: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        list_el.prepaint(window, cx);
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        list_el: &mut Self::RequestLayoutState,
        _prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        list_el.paint(window, cx);
    }
}

fn hash_canvas_block(block: &CanvasBlock, h: &mut DefaultHasher) {
    std::mem::discriminant(block).hash(h);
    match block {
        CanvasBlock::Heading { level, text } => {
            level.hash(h);
            text.hash(h);
        }
        CanvasBlock::Paragraph(text) | CanvasBlock::CodeBlock(text) | CanvasBlock::Quote(text) => {
            text.hash(h);
        }
        CanvasBlock::Bullets(items) | CanvasBlock::NumberedList(items) => {
            items.hash(h);
        }
        CanvasBlock::Checklist(items) => {
            items.hash(h);
        }
        CanvasBlock::Table { header, rows } => {
            header.hash(h);
            rows.hash(h);
        }
        CanvasBlock::Image {
            url,
            alt,
            width,
            height,
        } => {
            url.hash(h);
            alt.hash(h);
            width.hash(h);
            height.hash(h);
        }
        CanvasBlock::MediaEmbed {
            kind,
            title,
            url,
            file_id,
            duration,
            mime,
        } => {
            std::mem::discriminant(kind).hash(h);
            title.hash(h);
            url.hash(h);
            file_id.hash(h);
            duration.hash(h);
            mime.hash(h);
        }
        CanvasBlock::ProfileCard {
            user_id,
            display_name,
            title,
            handle,
        } => {
            user_id.hash(h);
            display_name.hash(h);
            title.hash(h);
            handle.hash(h);
        }
        CanvasBlock::DocEmbed {
            kind,
            file_id,
            title,
            url,
        } => {
            std::mem::discriminant(kind).hash(h);
            file_id.hash(h);
            title.hash(h);
            url.hash(h);
        }
        CanvasBlock::Divider => {}
    }
}

fn header_fingerprint(doc_ctx: &CanvasDocCtx<'_>) -> u64 {
    let mut h = DefaultHasher::new();
    let ui = doc_ctx.ui;
    let actions = doc_ctx.actions;
    doc_ctx.canvas.title.hash(&mut h);
    doc_ctx.canvas.meta.hash(&mut h);
    doc_ctx.can_edit.hash(&mut h);
    ui.editing.hash(&mut h);
    ui.reader_mode.hash(&mut h);
    ui.share_open.hash(&mut h);
    ui.comments_open.hash(&mut h);
    (ui.keyboard.region == CanvasFocusRegion::Header).hash(&mut h);
    ui.pinned_tab.hash(&mut h);
    ui.access_requested.hash(&mut h);
    ui.link_copied.hash(&mut h);
    actions.on_pin_tab.is_some().hash(&mut h);
    actions.on_upload_file.is_some().hash(&mut h);
    actions.on_pop_out.is_some().hash(&mut h);
    actions.open_browser.is_some().hash(&mut h);
    actions.on_request_access.is_some().hash(&mut h);
    h.finish()
}

fn editor_fingerprint(ui: &CanvasUiState, cx: &App) -> u64 {
    let mut h = DefaultHasher::new();
    ui.remote_changed_while_editing.hash(&mut h);
    ui.confirm_discard.hash(&mut h);
    ui.emoji_popover_open.hash(&mut h);
    ui.slash_menu_open.hash(&mut h);
    ui.slash_dismissed_at.hash(&mut h);
    if let Some(ed) = ui.editor.as_ref() {
        let st = ed.read(cx);
        let val = st.value();
        // `Textarea` uses `auto_grow(10, 24)`, so line-count changes up to 24+ and active slash
        // command queries are the only text mutations that can change the editor item's height.
        val.matches('\n').count().min(25).hash(&mut h);
        let slash = detect_slash_query(&val, st.selected_range().end);
        slash
            .as_ref()
            .map(|(r, q)| (r.start, q.as_str()))
            .hash(&mut h);
    }
    h.finish()
}

fn block_fingerprint(
    block_ix: usize,
    block: &CanvasBlock,
    block_count: usize,
    can_edit: bool,
    ui: &CanvasUiState,
) -> u64 {
    let mut h = DefaultHasher::new();
    hash_canvas_block(block, &mut h);
    (ui.keyboard.region == CanvasFocusRegion::Document
        && ui.keyboard.focused_block == Some(block_ix))
    .hash(&mut h);
    (ui.keyboard.section_menu_block == Some(block_ix)).hash(&mut h);
    (ui.adding_checklist_block == Some(block_ix)).hash(&mut h);
    (ui.editing_image_block == Some(block_ix)).hash(&mut h);
    can_edit.hash(&mut h);
    (block_count > 1).hash(&mut h);
    h.finish()
}

fn render_canvas_doc(
    key: &str,
    canvas: &CanvasDoc,
    live_server_md: Option<String>,
    query: &str,
    search: Option<&Entity<TextareaState>>,
    actions: CanvasActions,
    cx: &App,
) -> Stateful<Div> {
    let is_fixture = live_server_md.is_none();
    let ui = ui_state(key, cx);
    if ui.deleted {
        return render_deleted_state(key, is_fixture, cx);
    }
    let server_md = live_server_md.unwrap_or_else(|| {
        if ui.editing {
            canvas.to_markdown()
        } else {
            String::new()
        }
    });
    let can_edit = is_fixture
        || (actions.on_edit.is_some() && actions.meta.as_ref().is_none_or(|meta| meta.editable));

    let doc_ctx = CanvasDocCtx {
        key,
        canvas,
        server_md: &server_md,
        ui: &ui,
        actions: &actions,
        can_edit,
        is_fixture,
    };

    let needle = query.trim().to_lowercase();
    let visible_indices: Vec<usize> = canvas
        .blocks
        .iter()
        .enumerate()
        .filter_map(|(ix, b)| b.matches(&needle).then_some(ix))
        .collect();
    let match_note = (!needle.is_empty()).then(|| {
        format!(
            "{} matching {}",
            visible_indices.len(),
            if visible_indices.len() == 1 {
                "section"
            } else {
                "sections"
            }
        )
    });

    let outline_headings: Vec<(usize, u8, String)> = canvas
        .blocks
        .iter()
        .enumerate()
        .filter_map(|(block_ix, b)| match b {
            CanvasBlock::Heading { level, text } if !text.is_empty() => {
                Some((block_ix, *level, text.clone()))
            }
            _ => None,
        })
        .collect();
    let has_outline = outline_headings.len() >= 2;
    let embedded_files = if !ui.reader_mode {
        canvas.embedded_files()
    } else {
        Vec::new()
    };

    let mut slots: Vec<CanvasListSlot> = Vec::with_capacity(8 + visible_indices.len().max(1));
    let mut entries: Vec<CanvasListEntry> = Vec::with_capacity(8 + visible_indices.len().max(1));

    slots.push(CanvasListSlot::Header);
    entries.push(CanvasListEntry {
        kind: CanvasListItemKind::Header,
        fingerprint: header_fingerprint(&doc_ctx),
    });

    if ui.confirm_delete {
        slots.push(CanvasListSlot::DeleteConfirm);
        entries.push(CanvasListEntry {
            kind: CanvasListItemKind::DeleteConfirm,
            fingerprint: 0,
        });
    }
    if !ui.editing && editor_is_dirty(&ui, cx) {
        slots.push(CanvasListSlot::DraftBanner);
        entries.push(CanvasListEntry {
            kind: CanvasListItemKind::DraftBanner,
            fingerprint: 0,
        });
    }
    if let Some(note) = actions.updated_note.as_ref() {
        let mut h = DefaultHasher::new();
        note.hash(&mut h);
        actions.on_refresh_canvas.is_some().hash(&mut h);
        actions.on_dismiss_updated.is_some().hash(&mut h);
        slots.push(CanvasListSlot::UpdatedBanner);
        entries.push(CanvasListEntry {
            kind: CanvasListItemKind::UpdatedBanner,
            fingerprint: h.finish(),
        });
    }
    if !ui.share_open
        && !ui.comments_open
        && let Some((is_err, msg)) = actions.status_banner.as_ref()
    {
        let mut h = DefaultHasher::new();
        is_err.hash(&mut h);
        msg.hash(&mut h);
        slots.push(CanvasListSlot::StatusBanner);
        entries.push(CanvasListEntry {
            kind: CanvasListItemKind::StatusBanner,
            fingerprint: h.finish(),
        });
    }
    if !ui.reader_mode {
        if search.is_some() {
            let mut h = DefaultHasher::new();
            needle.hash(&mut h);
            match_note.hash(&mut h);
            slots.push(CanvasListSlot::FindBar);
            entries.push(CanvasListEntry {
                kind: CanvasListItemKind::FindBar,
                fingerprint: h.finish(),
            });
        }
        if has_outline {
            let mut h = DefaultHasher::new();
            (ui.keyboard.region == CanvasFocusRegion::Outline).hash(&mut h);
            outline_headings.hash(&mut h);
            slots.push(CanvasListSlot::OutlineBar);
            entries.push(CanvasListEntry {
                kind: CanvasListItemKind::OutlineBar,
                fingerprint: h.finish(),
            });
        }
        if !embedded_files.is_empty() {
            let mut h = DefaultHasher::new();
            ui.files_strip_open.hash(&mut h);
            embedded_files.len().hash(&mut h);
            for item in &embedded_files {
                item.kind_label.hash(&mut h);
                item.title.hash(&mut h);
            }
            slots.push(CanvasListSlot::FilesStrip);
            entries.push(CanvasListEntry {
                kind: CanvasListItemKind::FilesStrip,
                fingerprint: h.finish(),
            });
        }
    }

    let block_start_ix = slots.len();
    if ui.editing {
        slots.push(CanvasListSlot::Editor);
        entries.push(CanvasListEntry {
            kind: CanvasListItemKind::Editor,
            fingerprint: editor_fingerprint(&ui, cx),
        });
    } else if visible_indices.is_empty() {
        slots.push(CanvasListSlot::EmptyState);
        entries.push(CanvasListEntry {
            kind: CanvasListItemKind::EmptyState,
            fingerprint: u64::from(needle.is_empty()),
        });
    } else {
        let block_count = canvas.blocks.len();
        for &block_ix in &visible_indices {
            if let Some(block) = canvas.blocks.get(block_ix) {
                slots.push(CanvasListSlot::Block(block_ix));
                entries.push(CanvasListEntry {
                    kind: CanvasListItemKind::Block,
                    fingerprint: block_fingerprint(block_ix, block, block_count, can_edit, &ui),
                });
            }
        }
    }

    let max_w = px(if ui.reader_mode { 680. } else { 760. });
    let drawer = render_side_drawer(&doc_ctx, cx);
    let search_focus = search.map(|s| s.read(cx).focus_handle(cx));
    let handle_key_down = build_canvas_key_handler(
        &doc_ctx,
        has_outline,
        search_focus,
        visible_indices.clone(),
        block_start_ix,
    );
    let focus_handle = ui.focus_handle.clone();
    let reader_mode = ui.reader_mode;

    let render_data = CanvasListRenderData {
        key: key.to_owned(),
        canvas: canvas.clone(),
        server_md,
        ui,
        actions,
        can_edit,
        is_fixture,
        needle: needle.clone(),
        match_note,
        search: search.cloned(),
        outline_headings,
        visible_indices,
        block_start_ix,
        max_w,
        slots,
    };

    let main_scroll = v_flex()
        .id("canvas-scroll")
        .flex_1()
        .min_w_0()
        .h_full()
        .min_h_0()
        .on_scroll(|_, _, _| crate::perf::record_scroll_activity())
        .child(CanvasListElement {
            key: key.to_owned(),
            entries,
            reader_mode,
            query: needle,
            data: Rc::new(render_data),
        });

    let root = h_flex()
        .id(SharedString::from(format!("canvas-root-{key}")))
        .size_full()
        .flex_1()
        .min_h_0()
        .when_some(focus_handle, |el, fh| el.track_focus(&fh))
        .on_key_down(handle_key_down)
        .child(main_scroll);

    if let Some(side) = drawer {
        root.child(side)
    } else {
        root
    }
}

fn render_canvas_header(doc_ctx: &CanvasDocCtx<'_>, cx: &App) -> Div {
    let theme = cx.theme();
    let key = doc_ctx.key;
    let ui = doc_ctx.ui;
    let actions = doc_ctx.actions;

    let effective_permalink = actions
        .meta
        .as_ref()
        .and_then(|m| m.permalink.as_deref())
        .filter(|s| !s.is_empty())
        .or(actions.canvas_url.as_deref())
        .unwrap_or("https://slackless.slack.com/docs/T01SAMPLE/F01CANVAS")
        .to_owned();

    let key_copy_link = key.to_owned();
    let copy_link_btn = Button::new(SharedString::from(format!("canvas-copy-link-{key}")))
        .outline()
        .with_size(Size::XSmall)
        .icon(if ui.link_copied {
            IconName::Check
        } else {
            IconName::Link
        })
        .label(if ui.link_copied {
            "Copied"
        } else {
            "Copy link"
        })
        .tooltip("Copy canvas permalink")
        .on_click(move |_, window, cx| {
            cx.write_to_clipboard(ClipboardItem::new_string(effective_permalink.clone()));
            mutate_ui(&key_copy_link, |s| s.link_copied = true, window, cx);
            crate::actions::notify(
                "Link copied",
                "Canvas link copied to clipboard.",
                window,
                cx,
            );
        });

    let key_share = key.to_owned();
    let share_btn = Button::new(SharedString::from(format!("canvas-share-btn-{key}")))
        .debug_selector(|| format!("canvas-share-btn-{key}"))
        .when(ui.share_open, |b| b.primary())
        .when(!ui.share_open, |b| b.outline())
        .with_size(Size::XSmall)
        .icon(IconName::UserPlus)
        .label("Share")
        .tooltip("Share canvas & manage access permissions")
        .on_click(move |_, window, cx| {
            let input = cx.new(|cx| {
                TextareaState::new(window, cx)
                    .placeholder("Channel or user IDs (e.g. C01ENG, U01ALICE)")
                    .auto_grow(1, 2)
            });
            mutate_ui(
                &key_share,
                |s| {
                    s.share_open = !s.share_open;
                    if s.share_open {
                        s.comments_open = false;
                        if s.share_target_input.is_none() {
                            s.share_target_input = Some(input);
                        }
                    }
                },
                window,
                cx,
            );
        });

    let key_reader = key.to_owned();
    let reader_btn = Button::new(SharedString::from(format!("canvas-reader-{key}")))
        .when(ui.reader_mode, |b| b.primary())
        .when(!ui.reader_mode, |b| b.outline())
        .with_size(Size::XSmall)
        .icon(IconName::Eye)
        .label(if ui.reader_mode {
            "Exit reader"
        } else {
            "Reader"
        })
        .tooltip("Toggle distraction-free Reader View")
        .on_click(move |_, window, cx| {
            mutate_ui(
                &key_reader,
                |s| {
                    s.reader_mode = !s.reader_mode;
                    if s.reader_mode && s.keyboard.region == CanvasFocusRegion::Outline {
                        s.keyboard.region = CanvasFocusRegion::Document;
                    }
                },
                window,
                cx,
            );
        });

    let key_pin = key.to_owned();
    let pin_tab_btn = actions.on_pin_tab.clone().map(|pin_cb| {
        let already = ui.pinned_tab;
        Button::new(SharedString::from(format!("canvas-pin-tab-{key}")))
            .debug_selector(|| format!("canvas-pin-tab-{key}"))
            .outline()
            .with_size(Size::XSmall)
            .icon(IconName::Pin)
            .label(if already {
                "Pinned to tabs"
            } else {
                "Pin to channel tabs"
            })
            .disabled(already)
            .tooltip("Pin this canvas to the channel header tabs")
            .on_click(move |_, window, cx| {
                mutate_ui(&key_pin, |s| s.pinned_tab = true, window, cx);
                pin_cb(window, cx);
            })
    });

    let key_req = key.to_owned();
    let req_btn = (!doc_ctx.can_edit)
        .then(|| actions.on_request_access.clone())
        .flatten()
        .map(|req| {
            let already = ui.access_requested;
            Button::new(SharedString::from(format!("canvas-request-access-{key}")))
                .debug_selector(|| format!("canvas-request-access-{key}"))
                .outline()
                .with_size(Size::XSmall)
                .icon(IconName::Lock)
                .label(if already {
                    "Access requested"
                } else {
                    "Request edit"
                })
                .disabled(already)
                .on_click(move |_, window, cx| {
                    mutate_ui(&key_req, |s| s.access_requested = true, window, cx);
                    req(window, cx);
                })
        });

    let popout_btn = actions.on_pop_out.clone().map(|pop| {
        let doc = doc_ctx.canvas.clone();
        Button::new(SharedString::from(format!("canvas-popout-{key}")))
            .debug_selector(|| format!("canvas-popout-{key}"))
            .outline()
            .with_size(Size::XSmall)
            .icon(IconName::ExternalLink)
            .label("Pop out")
            .tooltip("Open canvas in a new window")
            .on_click(move |_, window, cx| pop(doc.clone(), window, cx))
    });

    let header_focused = ui.keyboard.region == CanvasFocusRegion::Header;
    h_flex()
        .items_center()
        .flex_wrap()
        .gap_2()
        .when(header_focused, |row| {
            row.p_1p5().rounded_md().border_1().border_color(theme.ring)
        })
        .child(
            Icon::new(IconName::LayoutTemplate)
                .text_color(theme.link)
                .size(px(18.)),
        )
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .child(
                    div()
                        .font_weight(FontWeight::SEMIBOLD)
                        .truncate()
                        .child(resolve_canvas_emoji(&doc_ctx.canvas.title)),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(doc_ctx.canvas.meta.clone()),
                ),
        )
        .when(!doc_ctx.can_edit, |row| row.child(read_only_badge(cx)))
        .child(copy_link_btn)
        .child(share_btn)
        .child(reader_btn)
        .child(render_comments_toggle_btn(doc_ctx))
        .children(pin_tab_btn)
        .children(render_header_upload_btn(doc_ctx))
        .children(render_edit_toggle_btn(doc_ctx))
        .children(req_btn)
        .children(popout_btn)
        .when_some(actions.open_browser.clone(), |row, open| {
            row.child(
                Button::new("canvas-open-browser")
                    .outline()
                    .with_size(Size::XSmall)
                    .icon(IconName::ExternalLink)
                    .label("Open in browser")
                    .on_click(move |_, window, cx| open(window, cx)),
            )
        })
        .child(render_overflow_menu_btn(doc_ctx))
}

fn render_edit_toggle_btn(doc_ctx: &CanvasDocCtx<'_>) -> Option<impl IntoElement> {
    if !doc_ctx.can_edit {
        return None;
    }
    let key = doc_ctx.key;
    let key_edit = key.to_owned();
    let canvas_for_edit = doc_ctx.canvas.clone();
    let server_md_for_edit = doc_ctx.server_md.to_owned();
    let is_fixture = doc_ctx.is_fixture;
    let editing = doc_ctx.ui.editing;
    Some(
        Button::new(SharedString::from(format!("canvas-edit-toggle-{key}")))
            .debug_selector(|| format!("canvas-edit-toggle-{key}"))
            .outline()
            .with_size(Size::XSmall)
            .icon(if editing {
                IconName::Eye
            } else {
                IconName::Pencil
            })
            .label(if editing { "Preview" } else { "Edit" })
            .tooltip("Toggle canvas reader / markdown editor")
            .on_click(move |_, window, cx| {
                let prev = ui_state(&key_edit, cx);
                let should_open = !prev.editing;
                if should_open {
                    if prev.editor.is_some() {
                        // Resume preserved dirty draft without wiping in-progress edits.
                        let latest_server = server_md_for_edit.clone();
                        mutate_ui(
                            &key_edit,
                            |s| {
                                s.editing = true;
                                s.confirm_discard = false;
                                s.emoji_popover_open = false;
                                s.slash_menu_open = false;
                                s.slash_dismissed_at = None;
                                if !is_fixture
                                    && s.base_revision_md
                                        .as_deref()
                                        .is_some_and(|b| b != latest_server.as_str())
                                {
                                    s.remote_changed_while_editing = true;
                                }
                            },
                            window,
                            cx,
                        );
                        return;
                    }
                    let md = canvas_for_edit.to_markdown();
                    let base_md = if is_fixture {
                        md.clone()
                    } else {
                        server_md_for_edit.clone()
                    };
                    let editor = cx.new(|cx| {
                        TextareaState::new(window, cx)
                            .auto_grow(10, 24)
                            .default_value(md.clone())
                            .placeholder("Write canvas markdown… (type / for insert commands)")
                    });
                    let k_sub = key_edit.clone();
                    cx.subscribe(&editor, move |ed, event: &InputEvent, cx| {
                        if let InputEvent::Change = event {
                            let (val, slash_start) = {
                                let st = ed.read(cx);
                                let val = st.value();
                                let slash_start = detect_slash_query(&val, st.selected_range().end)
                                    .map(|(r, _)| r.start);
                                (val, slash_start)
                            };
                            sync_editor_change(&k_sub, &val, slash_start, cx);
                        }
                    })
                    .detach();
                    mutate_ui(
                        &key_edit,
                        |s| {
                            s.editing = true;
                            s.base_revision_md = Some(base_md);
                            s.editor_initial_md = Some(md.clone());
                            s.remote_changed_while_editing = false;
                            s.confirm_discard = false;
                            s.emoji_popover_open = false;
                            s.slash_menu_open = false;
                            s.slash_dismissed_at = None;
                            s.undo_stack = vec![md.clone()];
                            s.redo_stack.clear();
                            s.last_editor_text = Some(md);
                            s.last_edit_at = None;
                            s.editor = Some(editor);
                        },
                        window,
                        cx,
                    );
                } else {
                    let is_dirty = editor_is_dirty(&prev, cx);
                    mutate_ui(
                        &key_edit,
                        |s| {
                            s.editing = false;
                            s.confirm_discard = false;
                            s.emoji_popover_open = false;
                            s.slash_menu_open = false;
                            s.slash_dismissed_at = None;
                            if !is_dirty {
                                s.editor = None;
                                s.base_revision_md = None;
                                s.editor_initial_md = None;
                                s.remote_changed_while_editing = false;
                                s.last_editor_text = None;
                                s.last_edit_at = None;
                            }
                        },
                        window,
                        cx,
                    );
                }
            }),
    )
}

/// Header "Upload file" button in read mode (`F-COLLAB-140`).
fn render_header_upload_btn(doc_ctx: &CanvasDocCtx<'_>) -> Option<impl IntoElement> {
    if !doc_ctx.can_edit || doc_ctx.ui.editing {
        return None;
    }
    let upload_cb = doc_ctx.actions.on_upload_file.clone()?;
    let key = doc_ctx.key;
    let k_up = key.to_owned();
    let doc_up = doc_ctx.canvas.clone();
    let server_md_up = (!doc_ctx.is_fixture).then(|| doc_ctx.server_md.to_owned());
    let edit_cb = doc_ctx.actions.on_edit.clone();
    let is_fixture = doc_ctx.is_fixture;

    Some(
        Button::new(SharedString::from(format!("canvas-header-upload-{key}")))
            .debug_selector(|| format!("canvas-header-upload-{key}"))
            .outline()
            .with_size(Size::XSmall)
            .icon(IconName::Plus)
            .label("Upload file")
            .tooltip("Upload a file or image into this canvas")
            .on_click(move |_, window, cx| {
                let k_done = k_up.clone();
                let doc_done = doc_up.clone();
                let server_md_done = server_md_up.clone();
                let edit_done = edit_cb.clone();
                let on_done: CanvasUploadCompleteFn = Rc::new(
                    move |uploaded: UploadedCanvasFile, window: &mut Window, cx: &mut App| {
                        if !is_fixture && uploaded.url.starts_with("file://") {
                            return;
                        }
                        let md = canvas_file_markdown(&uploaded.filename, &uploaded.url);
                        let mut updated = current_canvas_doc(&k_done, &doc_done, cx);
                        let block = if is_image_filename(&uploaded.filename) {
                            CanvasBlock::Image {
                                url: uploaded.url.clone(),
                                alt: uploaded.filename.clone(),
                                width: None,
                                height: None,
                            }
                        } else if let Some((kind, mime)) = classify_media_url(&uploaded.filename) {
                            CanvasBlock::MediaEmbed {
                                kind,
                                title: uploaded.filename.clone(),
                                url: uploaded.url.clone(),
                                file_id: None,
                                duration: None,
                                mime: Some(mime.to_owned()),
                            }
                        } else {
                            CanvasBlock::Paragraph(md.clone())
                        };
                        updated.push_block(block);
                        let op = CanvasEditOp::InsertAtEnd { markdown: md };
                        commit_block_edit(
                            &k_done,
                            updated,
                            op,
                            server_md_done.clone(),
                            edit_done.as_ref(),
                            window,
                            cx,
                        );
                    },
                );
                upload_cb(on_done, window, cx);
            }),
    )
}

fn render_comments_toggle_btn(doc_ctx: &CanvasDocCtx<'_>) -> impl IntoElement {
    let key = doc_ctx.key;
    let ui = doc_ctx.ui;
    let is_fixture = doc_ctx.is_fixture;
    let key_comments = key.to_owned();
    let on_load_comments = doc_ctx.actions.on_load_comments.clone();
    let comment_count = doc_ctx
        .actions
        .comment_threads
        .as_ref()
        .map(Vec::len)
        .unwrap_or_else(|| {
            if is_fixture && !ui.comments_seeded {
                sample_comment_threads().len()
            } else {
                ui.comments.len()
            }
        });
    let comments_label = if comment_count == 0 {
        "Comments".to_owned()
    } else {
        format!("Comments ({comment_count})")
    };

    Button::new(SharedString::from(format!("canvas-comments-{key}")))
        .debug_selector(|| format!("canvas-comments-{key}"))
        .when(ui.comments_open, |b| b.primary())
        .when(!ui.comments_open, |b| b.outline())
        .with_size(Size::XSmall)
        .icon(IconName::MessageSquare)
        .label(comments_label)
        .tooltip("Toggle threaded canvas comments drawer")
        .on_click(move |_, window, cx| {
            let opening = !ui_state(&key_comments, cx).comments_open;
            let input = cx.new(|cx| {
                TextareaState::new(window, cx)
                    .placeholder("Start a comment thread…")
                    .auto_grow(1, 4)
            });
            mutate_ui(
                &key_comments,
                |s| {
                    s.comments_open = opening;
                    if s.comments_open {
                        s.share_open = false;
                        if s.comment_input.is_none() {
                            s.comment_input = Some(input);
                        }
                        if is_fixture && !s.comments_seeded {
                            s.comments = sample_comment_threads();
                            s.comments_seeded = true;
                        }
                    }
                },
                window,
                cx,
            );
            if opening && let Some(load_cb) = &on_load_comments {
                load_cb(window, cx);
            }
        })
}

/// Header overflow menu (`...`): Download PDF (macOS), Print canvas, Export Markdown, Delete
/// canvas (`F-COLLAB-158`, `F-COLLAB-182..184`).
fn render_overflow_menu_btn(doc_ctx: &CanvasDocCtx<'_>) -> impl IntoElement {
    let key = doc_ctx.key;
    let print_allowed = canvas_print_allowed(doc_ctx.actions.meta.as_ref());
    let doc_print = doc_ctx.canvas.clone();
    let on_print = doc_ctx.actions.on_print_canvas.clone();
    let k_del = key.to_owned();
    let can_delete = doc_ctx.is_fixture || doc_ctx.actions.on_delete_canvas.is_some();

    Button::new(SharedString::from(format!("canvas-more-menu-{key}")))
        .debug_selector(|| format!("canvas-more-menu-{key}"))
        .outline()
        .with_size(Size::XSmall)
        .icon(IconName::Ellipsis)
        .tooltip(if print_allowed {
            "Canvas actions (Print / Save as PDF, Delete)"
        } else {
            "Canvas actions (Printing disabled by workspace admin)"
        })
        .dropdown_menu_with_anchor(Anchor::TopRight, move |mut menu, _, _| {
            // The workspace's print policy covers the PDF too (`F-COLLAB-184`).
            let policy = if print_allowed {
                ""
            } else {
                " (disabled by workspace admin)"
            };
            if slackless_platform::pdf::is_supported() {
                let d_pdf = doc_print.clone();
                menu = menu.item(
                    PopupMenuItem::new(format!("Download PDF{policy}"))
                        .icon(IconName::Download)
                        .disabled(!print_allowed)
                        .on_click(move |_, window, cx| download_canvas_pdf(&d_pdf, window, cx)),
                );
            }
            let d_print = doc_print.clone();
            let print_cb = on_print.clone();
            menu = menu.item(
                PopupMenuItem::new(format!("Print canvas{policy}"))
                    .icon(IconName::Printer)
                    .disabled(!print_allowed)
                    .on_click(move |_, window, cx| {
                        if let Some(cb) = &print_cb {
                            cb(d_print.clone(), window, cx);
                        } else {
                            match trigger_canvas_print(&d_print) {
                                Ok(_) => crate::actions::notify(
                                    "Print canvas",
                                    "Opened printable canvas preview.",
                                    window,
                                    cx,
                                ),
                                Err(err) => {
                                    crate::actions::notify("Print unavailable", err, window, cx)
                                }
                            }
                        }
                    }),
            );

            let doc_export = doc_print.clone();
            menu = menu.item(
                PopupMenuItem::new("Export Markdown")
                    .icon(IconName::Copy)
                    .on_click(move |_, window, cx| {
                        let md = doc_export.to_markdown();
                        cx.write_to_clipboard(ClipboardItem::new_string(md));
                        crate::actions::notify(
                            "Exported Markdown",
                            "Copied full canvas markdown to clipboard.",
                            window,
                            cx,
                        );
                    }),
            );

            if can_delete {
                let k_d = k_del.clone();
                menu = menu.separator().item(
                    PopupMenuItem::new("Delete canvas")
                        .icon(IconName::Trash)
                        .on_click(move |_, window, cx| {
                            mutate_ui(&k_d, |s| s.confirm_delete = true, window, cx);
                        }),
                );
            }
            menu
        })
}

/// Inline two-step Delete confirmation bar (`F-COLLAB-158`).
fn render_delete_confirm_bar(doc_ctx: &CanvasDocCtx<'_>, cx: &App) -> Option<Div> {
    if !doc_ctx.ui.confirm_delete {
        return None;
    }
    let theme = cx.theme();
    let key = doc_ctx.key;
    let k_yes = key.to_owned();
    let k_no = key.to_owned();
    let on_del = doc_ctx.actions.on_delete_canvas.clone();
    let is_fixture = doc_ctx.is_fixture;

    Some(
        h_flex()
            .items_center()
            .justify_between()
            .gap_2()
            .px_3()
            .py_2()
            .rounded_md()
            .border_1()
            .border_color(theme.danger.opacity(0.5))
            .bg(theme.danger.opacity(0.1))
            .child(
                h_flex()
                    .items_center()
                    .gap_1p5()
                    .text_xs()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.foreground)
                    .child(
                        Icon::new(IconName::TriangleAlert)
                            .size(px(14.))
                            .text_color(theme.danger),
                    )
                    .child("Delete this canvas permanently? This cannot be undone."),
            )
            .child(
                h_flex()
                    .gap_1p5()
                    .child(
                        Button::new(SharedString::from(format!("canvas-del-confirm-{key}")))
                            .debug_selector(|| format!("canvas-del-confirm-{key}"))
                            .primary()
                            .with_size(Size::XSmall)
                            .icon(IconName::Trash)
                            .label("Delete permanently")
                            .on_click(move |_, window, cx| {
                                if let Some(cb) = &on_del {
                                    cb(window, cx);
                                }
                                mutate_ui(
                                    &k_yes,
                                    |s| {
                                        s.confirm_delete = false;
                                        if is_fixture {
                                            s.deleted = true;
                                        }
                                    },
                                    window,
                                    cx,
                                );
                            }),
                    )
                    .child(
                        Button::new(SharedString::from(format!("canvas-del-cancel-{key}")))
                            .outline()
                            .with_size(Size::XSmall)
                            .label("Cancel")
                            .on_click(move |_, window, cx| {
                                mutate_ui(&k_no, |s| s.confirm_delete = false, window, cx);
                            }),
                    ),
            ),
    )
}

/// Notice rendered in Preview mode when an unsaved editor draft has been preserved.
fn render_draft_banner(doc_ctx: &CanvasDocCtx<'_>, cx: &App) -> Option<Div> {
    if doc_ctx.ui.editing || !editor_is_dirty(doc_ctx.ui, cx) {
        return None;
    }
    let theme = cx.theme();
    let key = doc_ctx.key;
    let k_resume = key.to_owned();
    let k_discard = key.to_owned();
    let server_md_resume = doc_ctx.server_md.to_owned();
    let is_fixture = doc_ctx.is_fixture;
    Some(
        h_flex()
            .items_center()
            .justify_between()
            .gap_2()
            .px_3()
            .py_1p5()
            .rounded_md()
            .border_1()
            .border_color(theme.warning.opacity(0.45))
            .bg(theme.warning.opacity(0.12))
            .text_xs()
            .child(
                h_flex()
                    .items_center()
                    .gap_1p5()
                    .child(
                        Icon::new(IconName::Pencil)
                            .size(px(14.))
                            .text_color(theme.warning),
                    )
                    .child("Unsaved draft preserved."),
            )
            .child(
                h_flex()
                    .gap_1()
                    .child(
                        Button::new(SharedString::from(format!("canvas-draft-resume-{key}")))
                            .debug_selector(|| format!("canvas-draft-resume-{key}"))
                            .outline()
                            .with_size(Size::XSmall)
                            .label("Resume editing")
                            .on_click(move |_, window, cx| {
                                let latest_server = server_md_resume.clone();
                                mutate_ui(
                                    &k_resume,
                                    |s| {
                                        s.editing = true;
                                        s.confirm_discard = false;
                                        if !is_fixture
                                            && s.base_revision_md
                                                .as_deref()
                                                .is_some_and(|b| b != latest_server.as_str())
                                        {
                                            s.remote_changed_while_editing = true;
                                        }
                                    },
                                    window,
                                    cx,
                                );
                            }),
                    )
                    .child(
                        Button::new(SharedString::from(format!("canvas-draft-discard-{key}")))
                            .debug_selector(|| format!("canvas-draft-discard-{key}"))
                            .ghost()
                            .with_size(Size::XSmall)
                            .label("Discard draft")
                            .on_click(move |_, window, cx| {
                                mutate_ui(
                                    &k_discard,
                                    |s| {
                                        s.editor = None;
                                        s.base_revision_md = None;
                                        s.editor_initial_md = None;
                                        s.remote_changed_while_editing = false;
                                        s.confirm_discard = false;
                                        s.undo_stack.clear();
                                        s.redo_stack.clear();
                                        s.last_editor_text = None;
                                        s.last_edit_at = None;
                                    },
                                    window,
                                    cx,
                                );
                            }),
                    ),
            ),
    )
}

/// Unobtrusive "Canvas updated" live banner (`F-COLLAB-185`).
fn render_updated_banner(doc_ctx: &CanvasDocCtx<'_>, cx: &App) -> Option<Div> {
    let note = doc_ctx.actions.updated_note.clone()?;
    let theme = cx.theme();
    let key = doc_ctx.key;
    let on_refresh = doc_ctx.actions.on_refresh_canvas.clone();
    let on_dismiss = doc_ctx.actions.on_dismiss_updated.clone();
    Some(
        h_flex()
            .items_center()
            .justify_between()
            .gap_2()
            .px_3()
            .py_1p5()
            .rounded_md()
            .border_1()
            .border_color(theme.link.opacity(0.4))
            .bg(theme.link.opacity(0.1))
            .text_xs()
            .child(
                h_flex()
                    .items_center()
                    .gap_1p5()
                    .child(
                        Icon::new(IconName::Info)
                            .size(px(14.))
                            .text_color(theme.link),
                    )
                    .child(note),
            )
            .child(
                h_flex()
                    .gap_1()
                    .when_some(on_refresh, |row, refresh_cb| {
                        let k_refresh = key.to_owned();
                        let is_fixture = doc_ctx.is_fixture;
                        row.child(
                            Button::new(SharedString::from(format!("canvas-upd-refresh-{key}")))
                                .debug_selector(|| format!("canvas-upd-refresh-{key}"))
                                .outline()
                                .with_size(Size::XSmall)
                                .icon(IconName::RefreshCw)
                                .label("Refresh")
                                .on_click(move |_, window, cx| {
                                    if !is_fixture {
                                        mutate_ui(
                                            &k_refresh,
                                            |s| {
                                                s.local_doc = None;
                                                s.optimistic_base_md = None;
                                                s.optimistic_intermediates.clear();
                                            },
                                            window,
                                            cx,
                                        );
                                    }
                                    refresh_cb(window, cx);
                                }),
                        )
                    })
                    .when_some(on_dismiss, |row, dismiss_cb| {
                        row.child(
                            Button::new(SharedString::from(format!("canvas-upd-dismiss-{key}")))
                                .debug_selector(|| format!("canvas-upd-dismiss-{key}"))
                                .ghost()
                                .with_size(Size::XSmall)
                                .icon(IconName::X)
                                .on_click(move |_, window, cx| dismiss_cb(window, cx)),
                        )
                    }),
            ),
    )
}

/// Surface canvas errors, already user-facing, inline when neither drawer is open
/// (`F-COLLAB-120`, `F-COLLAB-171..174`, `F-COLLAB-204`).
fn render_status_banner(doc_ctx: &CanvasDocCtx<'_>, cx: &App) -> Option<Div> {
    if doc_ctx.ui.share_open || doc_ctx.ui.comments_open {
        return None;
    }
    let (is_err, msg) = doc_ctx.actions.status_banner.as_ref()?;
    let theme = cx.theme();
    let fg = if *is_err { theme.danger } else { theme.success };
    let icon = if *is_err {
        IconName::TriangleAlert
    } else {
        IconName::Check
    };
    Some(
        h_flex()
            .items_center()
            .gap_1p5()
            .px_3()
            .py_1p5()
            .rounded_md()
            .border_1()
            .border_color(fg.opacity(0.45))
            .bg(fg.opacity(0.1))
            .text_xs()
            .child(Icon::new(icon).size(px(14.)).text_color(fg))
            .child(msg.clone()),
    )
}

fn render_find_bar(
    needle: &str,
    match_note: Option<String>,
    search: Option<&Entity<TextareaState>>,
    cx: &App,
) -> Option<Div> {
    let input = search?;
    let theme = cx.theme();
    let m = crate::preferences::control_metrics(cx);
    Some(
        h_flex()
            .h(m.height)
            .pl_2p5()
            .pr_1()
            .gap_0p5()
            .items_center()
            .rounded_md()
            .border_1()
            .border_color(theme.input)
            .child(
                Icon::new(IconName::Search)
                    .flex_none()
                    .size(px(14.))
                    .text_color(theme.muted_foreground),
            )
            .child(
                div().flex_1().min_w_0().child(
                    Textarea::new(input)
                        .with_size(m.input_size)
                        .appearance(false)
                        .bordered(false),
                ),
            )
            .children(match_note.map(|note| {
                div()
                    .flex_none()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(note)
            }))
            .when(!needle.is_empty(), |row| {
                let clear_input = input.clone();
                row.child(
                    Button::new("canvas-find-clear")
                        .debug_selector(|| "canvas-find-clear".to_owned())
                        .ghost()
                        .with_size(Size::XSmall)
                        .icon(IconName::X)
                        .on_click(move |_, window, cx| {
                            clear_input.update(cx, |state, cx| {
                                state.set_value(String::new(), window, cx);
                                cx.emit(InputEvent::Change);
                            });
                        }),
                )
            }),
    )
}

fn render_outline_bar(
    key: &str,
    headings: &[(usize, u8, String)],
    visible_indices: &[usize],
    block_start_ix: usize,
    outline_focused: bool,
    search: Option<&Entity<TextareaState>>,
    cx: &App,
) -> Div {
    let theme = cx.theme();
    let search_handle = search.cloned();
    h_flex()
        .flex_wrap()
        .items_center()
        .gap_1p5()
        .px_2p5()
        .py_1p5()
        .rounded_md()
        .bg(theme.secondary.opacity(0.35))
        .border_1()
        .border_color(if outline_focused {
            theme.ring
        } else {
            theme.border
        })
        .text_xs()
        .child(
            div()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.muted_foreground)
                .child("Outline:"),
        )
        .children(
            headings
                .iter()
                .enumerate()
                .map(|(ix, (heading_block_ix, level, text))| {
                    let level = *level;
                    let label = resolve_canvas_emoji(text);
                    let jump_text = text.clone();
                    let search_h = search_handle.clone();
                    let target_list_ix = visible_indices
                        .iter()
                        .position(|&b_ix| b_ix == *heading_block_ix)
                        .map(|vis_pos| block_start_ix + vis_pos);
                    let clickable = search_h.is_some() || target_list_ix.is_some();
                    let key_jump = key.to_owned();
                    let fg = theme.foreground;
                    let hover = theme.accent;
                    let muted = theme.muted_foreground;
                    let prefix = if level >= 3 { "· " } else { "" };
                    div()
                        .id(("canvas-outline", ix))
                        .debug_selector(move || format!("canvas-outline-{ix}"))
                        .px_1p5()
                        .py_0p5()
                        .rounded_sm()
                        .text_color(if level == 1 { fg } else { muted })
                        .when(level == 1, |d| d.font_weight(FontWeight::SEMIBOLD))
                        .when(clickable, |d| {
                            d.cursor_pointer()
                                .hover(move |el| el.bg(hover).text_color(fg))
                                .on_click(move |_, window, cx| {
                                    if let Some(input) = &search_h {
                                        input.update(cx, |state, cx| {
                                            state.set_value(jump_text.clone(), window, cx);
                                            cx.emit(InputEvent::Change);
                                        });
                                    }
                                    if let Some(item_ix) = target_list_ix {
                                        mutate_ui(
                                            &key_jump,
                                            |s| {
                                                if item_ix < s.main_scroll.item_count() {
                                                    s.main_scroll.scroll_to(ListOffset {
                                                        item_ix,
                                                        offset_in_item: px(0.),
                                                    });
                                                }
                                                s.pending_scroll =
                                                    Some(CanvasPendingScroll::Top(item_ix));
                                            },
                                            window,
                                            cx,
                                        );
                                    }
                                })
                        })
                        .child(format!("{prefix}{label}"))
                }),
        )
}

/// Collapsible "Files in this canvas" strip (`F-COLLAB-126`).
fn render_files_strip(
    doc_ctx: &CanvasDocCtx<'_>,
    visible_indices: &[usize],
    block_start_ix: usize,
    cx: &App,
) -> Option<Div> {
    let embedded_files = doc_ctx.canvas.embedded_files();
    if embedded_files.is_empty() {
        return None;
    }
    let theme = cx.theme();
    let key = doc_ctx.key;
    let k_toggle = key.to_owned();
    let file_count = embedded_files.len();
    let mut strip = v_flex()
        .rounded_md()
        .border_1()
        .border_color(theme.border)
        .bg(theme.secondary.opacity(0.22))
        .px_2p5()
        .py_1p5()
        .gap_1p5()
        .child(
            h_flex()
                .id(SharedString::from(format!("canvas-files-toggle-{key}")))
                .debug_selector(|| format!("canvas-files-toggle-{key}"))
                .items_center()
                .justify_between()
                .cursor_pointer()
                .text_xs()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.muted_foreground)
                .on_click(move |_, window, cx| {
                    mutate_ui(
                        &k_toggle,
                        |s| s.files_strip_open = !s.files_strip_open,
                        window,
                        cx,
                    );
                })
                .child(
                    h_flex()
                        .items_center()
                        .gap_1p5()
                        .child(
                            Icon::new(if doc_ctx.ui.files_strip_open {
                                IconName::ChevronDown
                            } else {
                                IconName::ChevronRight
                            })
                            .size(px(12.)),
                        )
                        .child(Icon::new(IconName::Files).size(px(12.)))
                        .child(format!("Files in this canvas ({file_count})")),
                ),
        );

    if doc_ctx.ui.files_strip_open {
        let mut items_row = h_flex().flex_wrap().gap_1p5();
        for (ix, item) in embedded_files.into_iter().enumerate() {
            let k_jump = key.to_owned();
            let on_media = doc_ctx.actions.on_open_media.clone();
            let on_embed = doc_ctx.actions.on_open_embed.clone();
            let block_ix = item.block_ix;
            let visible_jump = visible_indices.to_vec();
            let url = item.url.clone();
            let file_id = item.file_id.clone();
            let embed_kind = item.embed_kind;
            let media_kind = item.media_kind;
            let hover_bg = theme.accent.opacity(0.45);
            items_row = items_row.child(
                h_flex()
                    .id(SharedString::from(format!("canvas-file-chip-{key}-{ix}")))
                    .debug_selector(|| format!("canvas-file-chip-{key}-{ix}"))
                    .items_center()
                    .gap_1()
                    .px_2()
                    .py_1()
                    .rounded_sm()
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.background)
                    .cursor_pointer()
                    .hover(move |s| s.bg(hover_bg))
                    .text_xs()
                    .on_click(move |_, window, cx| {
                        let fh = ensure_focus_handle(&k_jump, cx);
                        mutate_ui(
                            &k_jump,
                            |s| {
                                s.keyboard.region = CanvasFocusRegion::Document;
                                s.keyboard.focused_block = Some(block_ix);
                                scroll_focused_visible_into_view(s, &visible_jump, block_start_ix);
                            },
                            window,
                            cx,
                        );
                        fh.focus(window, cx);
                        if let (Some(kind), Some(cb)) = (media_kind, &on_media) {
                            cb(url.clone(), kind, window, cx);
                        } else if let (Some(kind), Some(cb)) = (embed_kind, &on_embed) {
                            cb(
                                kind,
                                file_id.clone().unwrap_or_default(),
                                url.clone(),
                                window,
                                cx,
                            );
                        }
                    })
                    .child(
                        div()
                            .px_1()
                            .rounded_sm()
                            .bg(theme.secondary.opacity(0.7))
                            .text_color(theme.muted_foreground)
                            .child(item.kind_label),
                    )
                    .child(div().text_color(theme.foreground).child(item.title)),
            );
        }
        strip = strip.child(items_row);
    }

    Some(strip)
}

fn wrap_list_chrome(max_w: Pixels, el: AnyElement) -> AnyElement {
    div()
        .w_full()
        .child(
            div()
                .w_full()
                .max_w(max_w)
                .mx_auto()
                .px_8()
                .pb_4()
                .child(el),
        )
        .into_any_element()
}

fn wrap_list_centered(max_w: Pixels, el: AnyElement) -> AnyElement {
    div()
        .w_full()
        .child(div().w_full().max_w(max_w).mx_auto().px_8().child(el))
        .into_any_element()
}

fn render_list_slot(data: &CanvasListRenderData, ix: usize, cx: &App) -> AnyElement {
    let Some(&slot) = data.slots.get(ix) else {
        return div().into_any_element();
    };
    let doc_ctx = CanvasDocCtx {
        key: &data.key,
        canvas: &data.canvas,
        server_md: &data.server_md,
        ui: &data.ui,
        actions: &data.actions,
        can_edit: data.can_edit,
        is_fixture: data.is_fixture,
    };

    match slot {
        CanvasListSlot::Header => wrap_list_chrome(
            data.max_w,
            render_canvas_header(&doc_ctx, cx).into_any_element(),
        ),
        CanvasListSlot::DeleteConfirm => render_delete_confirm_bar(&doc_ctx, cx)
            .map(|bar| wrap_list_chrome(data.max_w, bar.into_any_element()))
            .unwrap_or_else(|| div().into_any_element()),
        CanvasListSlot::DraftBanner => render_draft_banner(&doc_ctx, cx)
            .map(|bar| wrap_list_chrome(data.max_w, bar.into_any_element()))
            .unwrap_or_else(|| div().into_any_element()),
        CanvasListSlot::UpdatedBanner => render_updated_banner(&doc_ctx, cx)
            .map(|bar| wrap_list_chrome(data.max_w, bar.into_any_element()))
            .unwrap_or_else(|| div().into_any_element()),
        CanvasListSlot::StatusBanner => render_status_banner(&doc_ctx, cx)
            .map(|bar| wrap_list_chrome(data.max_w, bar.into_any_element()))
            .unwrap_or_else(|| div().into_any_element()),
        CanvasListSlot::FindBar => render_find_bar(
            &data.needle,
            data.match_note.clone(),
            data.search.as_ref(),
            cx,
        )
        .map(|bar| wrap_list_chrome(data.max_w, bar.into_any_element()))
        .unwrap_or_else(|| div().into_any_element()),
        CanvasListSlot::OutlineBar => wrap_list_chrome(
            data.max_w,
            render_outline_bar(
                &data.key,
                &data.outline_headings,
                &data.visible_indices,
                data.block_start_ix,
                data.ui.keyboard.region == CanvasFocusRegion::Outline,
                data.search.as_ref(),
                cx,
            )
            .into_any_element(),
        ),
        CanvasListSlot::FilesStrip => {
            render_files_strip(&doc_ctx, &data.visible_indices, data.block_start_ix, cx)
                .map(|strip| wrap_list_chrome(data.max_w, strip.into_any_element()))
                .unwrap_or_else(|| div().into_any_element())
        }
        CanvasListSlot::Editor => {
            let editor_el = if let Some(editor) = doc_ctx.ui.editor.clone() {
                render_canvas_editor(
                    CanvasEditorCtx {
                        key: doc_ctx.key,
                        canvas: doc_ctx.canvas,
                        server_md: doc_ctx.server_md.to_owned(),
                        ui: doc_ctx.ui,
                        editor,
                        on_edit: doc_ctx.actions.on_edit.clone(),
                        on_upload_file: doc_ctx.actions.on_upload_file.clone(),
                        is_fixture: doc_ctx.is_fixture,
                    },
                    cx,
                )
            } else {
                v_flex()
            };
            wrap_list_centered(data.max_w, editor_el.into_any_element())
        }
        CanvasListSlot::EmptyState => wrap_list_centered(
            data.max_w,
            v_flex()
                .py_8()
                .items_center()
                .child(
                    div()
                        .text_sm()
                        .text_color(cx.theme().muted_foreground)
                        .child(if data.needle.is_empty() {
                            "This canvas is empty."
                        } else {
                            "No matching sections in this canvas."
                        }),
                )
                .into_any_element(),
        ),
        CanvasListSlot::Block(block_ix) => {
            let Some(block) = doc_ctx.canvas.blocks.get(block_ix) else {
                return div().into_any_element();
            };
            let section_id = doc_ctx
                .canvas
                .section_ids
                .get(block_ix)
                .and_then(|s| s.clone());
            let block_ctx = CanvasBlockRenderCtx {
                key: doc_ctx.key,
                canvas: doc_ctx.canvas,
                server_md: doc_ctx.server_md,
                ui: doc_ctx.ui,
                actions: doc_ctx.actions,
                block_ix,
                section_id,
                can_edit: doc_ctx.can_edit,
                is_fixture: doc_ctx.is_fixture,
            };
            div()
                .w_full()
                .child(
                    div()
                        .w_full()
                        .max_w(data.max_w)
                        .mx_auto()
                        .px_8()
                        .pb_3()
                        .child(render_block_row(&block_ctx, block, cx)),
                )
                .into_any_element()
        }
    }
}

fn render_block_row(
    ctx: &CanvasBlockRenderCtx<'_>,
    block: &CanvasBlock,
    cx: &App,
) -> impl IntoElement {
    let theme = cx.theme();
    let key = ctx.key;
    let block_ix = ctx.block_ix;
    let block_count = ctx.canvas.blocks.len();
    let can_drag = ctx.can_edit && block_count > 1;
    let block_md = ctx.canvas.block_plain_text(block_ix).unwrap_or_default();

    let cbs = build_block_callbacks(ctx);
    let section_menu_btn = render_section_actions_button(ctx, block_md.clone());
    let block_focused = ctx.ui.keyboard.region == CanvasFocusRegion::Document
        && ctx.ui.keyboard.focused_block == Some(block_ix);
    let inline_actions_bar = (ctx.ui.keyboard.section_menu_block == Some(block_ix))
        .then(|| render_inline_section_actions_bar(ctx, block_md.clone(), cx));

    let canvas_ctx = ctx.canvas.clone();
    let server_md_ctx = ctx.server_md.to_owned();
    let key_ctx = key.to_owned();
    let on_edit_ctx = ctx.actions.on_edit.clone();
    let on_pin_ctx = ctx.actions.on_pin_tab.clone();
    let already_pinned = ctx.ui.pinned_tab;
    let sid_ctx = ctx.section_id.clone();
    let can_edit = ctx.can_edit;
    let is_fixture = ctx.is_fixture;

    let drag_key_over = key.to_owned();
    let drag_key_drop = key.to_owned();
    let canvas_drop = ctx.canvas.clone();
    let server_md_drop = (!is_fixture).then(|| ctx.server_md.to_owned());
    let on_edit_drop = ctx.actions.on_edit.clone();
    let k_focus = key.to_owned();

    let row = h_flex()
        .id(SharedString::from(format!("canvas-blk-{key}-{block_ix}")))
        .debug_selector(|| format!("canvas-blk-{key}-{block_ix}"))
        .items_start()
        .gap_1()
        .rounded_sm()
        .when(block_focused, |r| {
            r.p_1()
                .border_1()
                .border_color(theme.ring)
                .bg(theme.accent.opacity(0.14))
        })
        .when(can_drag, |row| {
            row.child(render_drag_handle(key, block_ix, block, cx))
                .drag_over::<CanvasBlockDrag>(move |style, drag, _, cx| {
                    if drag.key == drag_key_over && drag.from_ix != block_ix {
                        let themed = style
                            .bg(cx.theme().accent.opacity(0.24))
                            .border_color(cx.theme().link);
                        if drag.from_ix > block_ix {
                            themed.border_t_2()
                        } else {
                            themed.border_b_2()
                        }
                    } else {
                        style
                    }
                })
                .on_drop(move |drag: &CanvasBlockDrag, window, cx| {
                    if drag.key != drag_key_drop || drag.from_ix == block_ix {
                        return;
                    }
                    let mut updated = current_canvas_doc(&drag_key_drop, &canvas_drop, cx);
                    if let Some(op) = updated.reorder_block_op(drag.from_ix, block_ix) {
                        commit_block_edit(
                            &drag_key_drop,
                            updated,
                            op,
                            server_md_drop.clone(),
                            on_edit_drop.as_ref(),
                            window,
                            cx,
                        );
                    }
                })
        })
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .child(
                    div()
                        .w_full()
                        .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                            let state = ui_state(&k_focus, cx);
                            if state.editing
                                || state.adding_checklist_block == Some(block_ix)
                                || state.editing_image_block == Some(block_ix)
                                || any_canvas_input_focused(&state, None, window, cx)
                            {
                                return;
                            }
                            let fh = ensure_focus_handle(&k_focus, cx);
                            mutate_ui(
                                &k_focus,
                                |s| {
                                    s.keyboard.region = CanvasFocusRegion::Document;
                                    s.keyboard.focused_block = Some(block_ix);
                                },
                                window,
                                cx,
                            );
                            fh.focus(window, cx);
                        })
                        .child(render_block(ctx, block, &cbs, cx)),
                )
                .children(inline_actions_bar),
        )
        .child(section_menu_btn);

    row.context_menu(move |mut menu, _, _| {
        let copy_text = block_md.clone();
        menu = menu.item(
            PopupMenuItem::new("Copy markdown").on_click(move |_, window, cx| {
                cx.write_to_clipboard(ClipboardItem::new_string(copy_text.clone()));
                crate::actions::notify(
                    "Copied section",
                    "Copied canvas section markdown to clipboard.",
                    window,
                    cx,
                );
            }),
        );
        if can_edit {
            let edit_ctx = SectionEditCtx {
                key: &key_ctx,
                block_ix,
                block_count,
                is_fixture,
                canvas: &canvas_ctx,
                server_md: &server_md_ctx,
                section_id: sid_ctx.as_deref(),
                on_edit: on_edit_ctx.as_ref(),
            };
            menu = append_section_edit_menu_items(menu, &edit_ctx);
        }
        let export_doc = canvas_ctx.clone();
        menu = menu
            .separator()
            .item(
                PopupMenuItem::new("Export Markdown").on_click(move |_, window, cx| {
                    let md = export_doc.to_markdown();
                    cx.write_to_clipboard(ClipboardItem::new_string(md));
                    crate::actions::notify(
                        "Exported Markdown",
                        "Copied full canvas markdown to clipboard.",
                        window,
                        cx,
                    );
                }),
            );
        if let Some(pin_cb) = on_pin_ctx.clone() {
            let k_pin = key_ctx.clone();
            menu = menu.item(
                PopupMenuItem::new("Pin to channel tabs")
                    .disabled(already_pinned)
                    .on_click(move |_, window, cx| {
                        mutate_ui(&k_pin, |s| s.pinned_tab = true, window, cx);
                        pin_cb(window, cx);
                    }),
            );
        }
        menu
    })
}

fn render_side_drawer(doc_ctx: &CanvasDocCtx<'_>, cx: &App) -> Option<Stateful<Div>> {
    if doc_ctx.ui.share_open {
        Some(render_share_panel(
            doc_ctx.key,
            doc_ctx.actions.meta.as_ref(),
            doc_ctx.actions.canvas_url.as_deref(),
            doc_ctx.ui,
            doc_ctx.actions,
            doc_ctx.is_fixture,
            cx,
        ))
    } else if doc_ctx.ui.comments_open {
        Some(render_comments_drawer(
            doc_ctx.key,
            doc_ctx.ui,
            doc_ctx.actions,
            doc_ctx.is_fixture,
            cx,
        ))
    } else {
        None
    }
}

fn any_canvas_input_focused(
    state: &CanvasUiState,
    search_focus: Option<&FocusHandle>,
    window: &Window,
    cx: &App,
) -> bool {
    search_focus.is_some_and(|fh| fh.is_focused(window))
        || state
            .checklist_add_input
            .as_ref()
            .is_some_and(|inp| inp.read(cx).focus_handle(cx).is_focused(window))
        || [
            state.editor.as_ref(),
            state.comment_input.as_ref(),
            state.reply_input.as_ref(),
            state.share_target_input.as_ref(),
            state.image_alt_input.as_ref(),
        ]
        .into_iter()
        .flatten()
        .any(|ed| ed.read(cx).focus_handle(cx).is_focused(window))
}

fn scroll_focused_visible_into_view(
    state: &mut CanvasUiState,
    visible_indices: &[usize],
    block_start_ix: usize,
) {
    if let Some(focused) = state.keyboard.focused_block
        && let Some(vis_pos) = visible_indices.iter().position(|&ix| ix == focused)
    {
        let item_ix = block_start_ix + vis_pos;
        reveal_canvas_list_item(&state.main_scroll, item_ix);
        state.pending_scroll = Some(CanvasPendingScroll::Reveal(item_ix));
    }
}

/// Keyboard handler for focus regions (`F6`/`Shift+F6`), block navigation (`Up`/`Down`),
/// embedded item activation (`Enter`/`Space`), and Section Actions shortcut (`Cmd+Shift+.`/`.`)
/// (`F-COLLAB-194`, `F-COLLAB-195`, `F-COLLAB-196`).
fn build_canvas_key_handler(
    doc_ctx: &CanvasDocCtx<'_>,
    has_outline: bool,
    search_focus: Option<FocusHandle>,
    visible_indices: Vec<usize>,
    block_start_ix: usize,
) -> impl Fn(&KeyDownEvent, &mut Window, &mut App) + 'static {
    let key_kb = doc_ctx.key.to_owned();
    let doc_kb = doc_ctx.canvas.clone();
    let server_md_kb = (!doc_ctx.is_fixture).then(|| doc_ctx.server_md.to_owned());
    let can_edit = doc_ctx.can_edit;
    let on_edit_kb = doc_ctx.actions.on_edit.clone();
    let on_media_kb = doc_ctx.actions.on_open_media.clone();
    let on_embed_kb = doc_ctx.actions.on_open_embed.clone();
    let on_profile_kb = doc_ctx.actions.on_open_profile.clone();

    move |event: &KeyDownEvent, window: &mut Window, cx: &mut App| {
        let state = ui_state(&key_kb, cx);
        if state.editing || any_canvas_input_focused(&state, search_focus.as_ref(), window, cx) {
            return;
        }
        let ks = &event.keystroke;
        let k = ks.key.as_str();
        if k.eq_ignore_ascii_case("f6") {
            let forward = !ks.modifiers.shift;
            mutate_ui(
                &key_kb,
                |s| {
                    s.keyboard.region = cycle_region(
                        s.keyboard.region,
                        forward,
                        has_outline && !s.reader_mode,
                        s.comments_open,
                    );
                    if s.keyboard.region == CanvasFocusRegion::Document {
                        s.keyboard.focused_block =
                            clamp_visible_block(s.keyboard.focused_block, &visible_indices);
                        scroll_focused_visible_into_view(s, &visible_indices, block_start_ix);
                    }
                },
                window,
                cx,
            );
            cx.stop_propagation();
            return;
        }
        if k == "escape" {
            if state.keyboard.section_menu_block.is_some() || state.confirm_delete {
                mutate_ui(
                    &key_kb,
                    |s| {
                        s.keyboard.section_menu_block = None;
                        s.confirm_delete = false;
                    },
                    window,
                    cx,
                );
                cx.stop_propagation();
            }
            return;
        }
        if (k == "." && !ks.modifiers.control && !ks.modifiers.alt && !ks.modifiers.platform)
            || (k == "." && ks.modifiers.secondary(cx) && ks.modifiers.shift)
        {
            mutate_ui(
                &key_kb,
                |s| {
                    let _ = toggle_section_actions_visible(&mut s.keyboard, &visible_indices);
                    scroll_focused_visible_into_view(s, &visible_indices, block_start_ix);
                },
                window,
                cx,
            );
            cx.stop_propagation();
            return;
        }
        if state.keyboard.region == CanvasFocusRegion::Document {
            if k == "up" || k == "down" {
                let delta = if k == "up" { -1 } else { 1 };
                mutate_ui(
                    &key_kb,
                    |s| {
                        s.keyboard.focused_block =
                            step_visible_block(s.keyboard.focused_block, delta, &visible_indices);
                        scroll_focused_visible_into_view(s, &visible_indices, block_start_ix);
                    },
                    window,
                    cx,
                );
                cx.stop_propagation();
                return;
            }
            if k == "enter" || k == "space" {
                let visible_focus = state
                    .keyboard
                    .focused_block
                    .filter(|ix| visible_indices.contains(ix));
                let Some(act) = activate_focused_block(&doc_kb, visible_focus) else {
                    return;
                };
                match act {
                    CanvasActivation::ToggleChecklist { block_ix, item_ix } => {
                        if can_edit {
                            let mut updated = current_canvas_doc(&key_kb, &doc_kb, cx);
                            let sid = updated.section_ids.get(block_ix).and_then(|s| s.clone());
                            if let Some(section_md) =
                                updated.toggle_checklist_item(block_ix, item_ix)
                            {
                                let full_md = updated.to_markdown();
                                let op = section_replace_op(sid, section_md, full_md);
                                commit_block_edit(
                                    &key_kb,
                                    updated,
                                    op,
                                    server_md_kb.clone(),
                                    on_edit_kb.as_ref(),
                                    window,
                                    cx,
                                );
                            }
                        }
                    }
                    CanvasActivation::OpenMedia { kind, url, .. } => {
                        if let Some(cb) = &on_media_kb {
                            cb(url, kind, window, cx);
                        }
                    }
                    CanvasActivation::OpenDocEmbed {
                        kind, file_id, url, ..
                    } => {
                        if let Some(cb) = &on_embed_kb {
                            cb(kind, file_id, url, window, cx);
                        }
                    }
                    CanvasActivation::OpenProfile { user_id, .. } => {
                        if let Some(cb) = &on_profile_kb {
                            cb(UserId::from(user_id.as_str()), window, cx);
                        }
                    }
                }
                cx.stop_propagation();
            }
        }
    }
}

#[cfg(test)]
mod render_regression_tests {
    use std::cell::RefCell;

    use gpui_kit::VisualTestContext;
    use gpui_kit::base::Root;
    use gpui_kit::gpui::{self, Context, Modifiers, Render};

    use super::*;
    use crate::canvas::{clear_ui_store, cycle_canvas_focus_region};

    #[gpui::test]
    fn live_canvas_optimistic_block_edits_compose_rapid_clicks_and_clear_on_server_sync(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
            clear_ui_store(cx);
        });

        struct OptimisticHost {
            doc: CanvasDoc,
            edits: Rc<RefCell<Vec<CanvasEditOp>>>,
        }
        impl Render for OptimisticHost {
            fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                let edits = self.edits.clone();
                let loaded = Ok(self.doc.clone());
                div().size_full().child(live_canvas_view(
                    "F0OPT",
                    Some(&loaded),
                    "",
                    None,
                    CanvasActions {
                        on_edit: Some(Rc::new(move |op, _, _| edits.borrow_mut().push(op))),
                        ..Default::default()
                    },
                    cx,
                ))
            }
        }

        let initial_md = "- [ ] Task A\n- [ ] Task B\n\n| H1 |\n| --- |\n| V1 |";
        let doc = CanvasDoc::from_markdown("Optimistic".into(), "Live".into(), initial_md);
        let edits: Rc<RefCell<Vec<CanvasEditOp>>> = Rc::new(RefCell::new(Vec::new()));
        let edits_in = edits.clone();
        let host_slot: Rc<RefCell<Option<Entity<OptimisticHost>>>> = Rc::new(RefCell::new(None));
        let host_in = host_slot.clone();
        let win = cx.open_window(
            gpui::size(gpui::px(900.), gpui::px(900.)),
            move |window, cx| {
                let host = cx.new(|_| OptimisticHost {
                    doc,
                    edits: edits_in,
                });
                *host_in.borrow_mut() = Some(host.clone());
                Root::new(host, window, cx)
            },
        );
        let host = host_slot.borrow_mut().take().expect("OptimisticHost");
        let mut vcx = VisualTestContext::from_window(win.into(), cx);
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });

        // Rapidly toggle both checklist items and add a table row + column before any server reply.
        for sel in [
            "canvas-chk-F0OPT-0-0",
            "canvas-chk-F0OPT-0-1",
            "canvas-tbl-add-row-F0OPT-1",
            "canvas-tbl-add-col-F0OPT-1",
        ] {
            let pt = vcx.debug_bounds(sel).expect(sel).center();
            vcx.simulate_click(pt, Modifiers::default());
            vcx.run_until_parked();
            vcx.update(|window, cx| {
                let _ = window.draw(cx);
            });
        }

        let composed_doc = vcx.read(|cx| {
            ui_state("F0OPT", cx)
                .local_doc
                .expect("live optimistic local_doc must be active")
        });
        let composed_md = composed_doc.to_markdown();
        assert!(
            composed_md.contains("- [x] Task A") && composed_md.contains("- [x] Task B"),
            "rapid checklist toggles must compose instead of overwriting each other: {composed_md}"
        );
        assert!(
            composed_md.contains("| H1 | Column 2 |"),
            "rapid table +Row/+Col clicks must compose on top of optimistic doc: {composed_md}"
        );
        assert_eq!(edits.borrow().len(), 4);

        // Once the server CanvasDoc catches up, optimistic local_doc clears cleanly.
        vcx.update(|window, cx| {
            host.update(cx, |h, cx| {
                h.doc = composed_doc;
                cx.notify();
            });
            let _ = window.draw(cx);
            assert!(
                ui_state("F0OPT", cx).local_doc.is_none(),
                "optimistic local_doc must clear once incoming server doc matches"
            );
        });
        vcx.update(|_, cx| clear_ui_store(cx));
    }

    #[gpui::test]
    fn manual_refresh_clears_pending_optimistic_live_doc(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
            clear_ui_store(cx);
        });

        struct RefreshHost {
            doc: CanvasDoc,
            refreshed: Rc<RefCell<usize>>,
        }
        impl Render for RefreshHost {
            fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                let refreshed = self.refreshed.clone();
                let loaded = Ok(self.doc.clone());
                div().size_full().child(live_canvas_view(
                    "F0REF",
                    Some(&loaded),
                    "",
                    None,
                    CanvasActions {
                        on_edit: Some(Rc::new(|_, _, _| {})),
                        updated_note: Some("Canvas updated".to_owned()),
                        on_refresh_canvas: Some(Rc::new(move |_, _| {
                            *refreshed.borrow_mut() += 1;
                        })),
                        ..Default::default()
                    },
                    cx,
                ))
            }
        }

        let refreshed = Rc::new(RefCell::new(0usize));
        let refreshed_in = refreshed.clone();
        let doc = CanvasDoc::from_markdown("Ref".into(), "Live".into(), "- [ ] Task A");
        let win = cx.open_window(
            gpui::size(gpui::px(900.), gpui::px(700.)),
            move |window, cx| {
                let host = cx.new(|_| RefreshHost {
                    doc,
                    refreshed: refreshed_in,
                });
                Root::new(host, window, cx)
            },
        );
        let mut vcx = VisualTestContext::from_window(win.into(), cx);
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });

        // Create a pending optimistic block edit.
        let chk_pt = vcx
            .debug_bounds("canvas-chk-F0REF-0-0")
            .expect("checklist item")
            .center();
        vcx.simulate_click(chk_pt, Modifiers::default());
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            assert!(ui_state("F0REF", cx).local_doc.is_some());
        });

        // Clicking explicit Refresh must clear optimistic state and invoke the refresh callback.
        let refresh_pt = vcx
            .debug_bounds("canvas-upd-refresh-F0REF")
            .expect("refresh button")
            .center();
        vcx.simulate_click(refresh_pt, Modifiers::default());
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            let st = ui_state("F0REF", cx);
            assert!(st.local_doc.is_none());
            assert!(st.optimistic_base_md.is_none());
            assert!(st.optimistic_intermediates.is_empty());
        });
        assert_eq!(*refreshed.borrow(), 1);
        vcx.update(|_, cx| clear_ui_store(cx));
    }

    #[gpui::test]
    fn filtered_keyboard_navigation_steps_only_visible_blocks_and_scrolls_into_view(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
            clear_ui_store(cx);
        });

        struct NavHost {
            doc: CanvasDoc,
            query: String,
            edits: Rc<RefCell<Vec<CanvasEditOp>>>,
        }
        impl Render for NavHost {
            fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                let edits = self.edits.clone();
                let loaded = Ok(self.doc.clone());
                div().size_full().child(live_canvas_view(
                    "F0NAV",
                    Some(&loaded),
                    &self.query,
                    None,
                    CanvasActions {
                        on_edit: Some(Rc::new(move |op, _, _| edits.borrow_mut().push(op))),
                        ..Default::default()
                    },
                    cx,
                ))
            }
        }

        let mut blocks = vec![
            CanvasBlock::Checklist(vec![(false, "Hidden task".into())]),
            CanvasBlock::Paragraph("Target alpha block".into()),
            CanvasBlock::Paragraph("Hidden filler 1".into()),
            CanvasBlock::Paragraph("Hidden filler 2".into()),
            CanvasBlock::Paragraph("Target beta block".into()),
        ];
        for i in 0..10 {
            blocks.push(CanvasBlock::Paragraph(format!(
                "Long scrolling section {i} with enough copy to fill the short viewport."
            )));
        }
        let doc = CanvasDoc {
            title: "Nav".into(),
            meta: "Live".into(),
            section_ids: vec![None; blocks.len()],
            blocks,
        };
        let edits: Rc<RefCell<Vec<CanvasEditOp>>> = Rc::new(RefCell::new(Vec::new()));
        let edits_in = edits.clone();
        let host_slot: Rc<RefCell<Option<Entity<NavHost>>>> = Rc::new(RefCell::new(None));
        let host_in = host_slot.clone();
        let win = cx.open_window(
            gpui::size(gpui::px(700.), gpui::px(240.)),
            move |window, cx| {
                let host = cx.new(|_| NavHost {
                    doc,
                    query: "target".into(),
                    edits: edits_in,
                });
                *host_in.borrow_mut() = Some(host.clone());
                Root::new(host, window, cx)
            },
        );
        let host = host_slot.borrow_mut().take().expect("NavHost");
        let mut vcx = VisualTestContext::from_window(win.into(), cx);
        vcx.update(|window, cx| {
            // Pre-seed focus on hidden block 0 (the checklist) and focus the canvas root.
            let _ = cycle_canvas_focus_region("F0NAV", true, false, window, cx);
            mutate_ui(
                "F0NAV",
                |s| {
                    s.keyboard.region = CanvasFocusRegion::Document;
                    s.keyboard.focused_block = Some(0);
                },
                window,
                cx,
            );
            let _ = window.draw(cx);
        });

        // Pressing Space while focused_block points to a hidden checklist must NOT mutate it.
        vcx.simulate_keystrokes("space");
        vcx.run_until_parked();
        assert!(
            edits.borrow().is_empty(),
            "Space/Enter must never mutate a hidden filtered-out checklist block"
        );

        // Down steps strictly through visible indices [1, 4], skipping hidden blocks 0, 2, 3.
        vcx.simulate_keystrokes("down");
        vcx.run_until_parked();
        assert_eq!(
            vcx.read(|cx| ui_state("F0NAV", cx).keyboard.focused_block),
            Some(1)
        );
        vcx.simulate_keystrokes("down");
        vcx.run_until_parked();
        assert_eq!(
            vcx.read(|cx| ui_state("F0NAV", cx).keyboard.focused_block),
            Some(4)
        );
        vcx.simulate_keystrokes("down");
        vcx.run_until_parked();
        assert_eq!(
            vcx.read(|cx| ui_state("F0NAV", cx).keyboard.focused_block),
            Some(4),
            "Down must clamp at the last visible block"
        );

        // Clear filter so all 15 blocks render in the 240px viewport, then step down to the end
        // and verify canvas-scroll scrolled into view via ListState::scroll_to_reveal_item.
        vcx.update(|window, cx| {
            host.update(cx, |h, cx| {
                h.query.clear();
                cx.notify();
            });
            let _ = window.draw(cx);
        });
        for _ in 0..12 {
            vcx.simulate_keystrokes("down");
            vcx.run_until_parked();
            vcx.update(|window, cx| {
                let _ = window.draw(cx);
            });
        }
        let scroll_top = vcx.read(|cx| ui_state("F0NAV", cx).main_scroll.logical_scroll_top());
        assert!(
            scroll_top.item_ix > 0 || scroll_top.offset_in_item > px(0.),
            "keyboard navigation down a tall canvas must scroll canvas-scroll into view, got scroll_top = {scroll_top:?}"
        );
        vcx.update(|_, cx| clear_ui_store(cx));
    }

    #[gpui::test]
    fn virtualized_200_block_canvas_jumps_via_outline_and_preserves_scroll_on_edit(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
            clear_ui_store(cx);
        });

        struct VirtualCanvasHost {
            doc: CanvasDoc,
            edits: Rc<RefCell<Vec<CanvasEditOp>>>,
        }
        impl Render for VirtualCanvasHost {
            fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                let edits = self.edits.clone();
                let loaded = Ok(self.doc.clone());
                div().size_full().child(live_canvas_view(
                    "F0VIRT",
                    Some(&loaded),
                    "",
                    None,
                    CanvasActions {
                        on_edit: Some(Rc::new(move |op, _, _| edits.borrow_mut().push(op))),
                        ..Default::default()
                    },
                    cx,
                ))
            }
        }

        // Build a 200-block canvas with an outline heading near the bottom and an interactive
        // checklist right below it.
        const TARGET_HEADING_BLOCK: usize = 170;
        const TARGET_CHECKLIST_BLOCK: usize = 171;
        let mut blocks = Vec::with_capacity(200);
        blocks.push(CanvasBlock::Heading {
            level: 1,
            text: "Top Overview".into(),
        });
        for i in 1..TARGET_HEADING_BLOCK {
            blocks.push(CanvasBlock::Paragraph(format!(
                "Paragraph section {i} describing rollout metrics and verification notes."
            )));
        }
        blocks.push(CanvasBlock::Heading {
            level: 2,
            text: "Release Signoff".into(),
        });
        blocks.push(CanvasBlock::Checklist(vec![
            (false, "Confirm canary metrics".into()),
            (false, "Publish release notes".into()),
        ]));
        for i in (TARGET_CHECKLIST_BLOCK + 1)..200 {
            blocks.push(CanvasBlock::Paragraph(format!(
                "Appendix paragraph {i} with post-launch follow-up details."
            )));
        }
        assert_eq!(blocks.len(), 200);

        let doc = CanvasDoc {
            title: "200-Block Spec".into(),
            meta: "Live".into(),
            section_ids: vec![None; blocks.len()],
            blocks,
        };
        let edits: Rc<RefCell<Vec<CanvasEditOp>>> = Rc::new(RefCell::new(Vec::new()));
        let edits_in = edits.clone();
        let win = cx.open_window(
            gpui::size(gpui::px(800.), gpui::px(400.)),
            move |window, cx| {
                let host = cx.new(|_| VirtualCanvasHost {
                    doc,
                    edits: edits_in,
                });
                Root::new(host, window, cx)
            },
        );
        let mut vcx = VisualTestContext::from_window(win.into(), cx);
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });

        // 1. Virtualization: ListState tracks all chrome + 200 blocks (202 items), while far
        //    fewer than 200 blocks are actually rendered/laid out in the 400px viewport.
        let (item_count, laid_out_blocks) = vcx.read(|cx| {
            let st = ui_state("F0VIRT", cx);
            let block_start = st.main_scroll.item_count() - 200;
            let count = (0..200)
                .filter(|i| st.main_scroll.bounds_for_item(block_start + i).is_some())
                .count();
            (st.main_scroll.item_count(), count)
        });
        assert_eq!(item_count, 202, "Header + OutlineBar + 200 blocks");
        assert!(
            laid_out_blocks > 0 && laid_out_blocks < 50,
            "200-block canvas must virtualize to far fewer than 200 blocks per frame, got {laid_out_blocks}"
        );
        assert!(vcx.debug_bounds("canvas-blk-F0VIRT-0").is_some());
        assert!(
            vcx.debug_bounds("canvas-blk-F0VIRT-170").is_none(),
            "off-screen target heading block 170 must be virtualized out before scrolling"
        );
        assert!(
            vcx.debug_bounds("canvas-blk-F0VIRT-199").is_none(),
            "off-screen tail block 199 must be virtualized out before scrolling"
        );

        // 2. Clicking the outline heading near the bottom scrolls the target heading into view.
        let outline_pt = vcx
            .debug_bounds("canvas-outline-1")
            .expect("outline item 1 ('Release Signoff')")
            .center();
        vcx.simulate_click(outline_pt, Modifiers::default());
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });

        let top_after_jump = vcx.read(|cx| ui_state("F0VIRT", cx).main_scroll.logical_scroll_top());
        assert!(
            top_after_jump.item_ix >= 150,
            "outline jump must scroll near target heading item, got {top_after_jump:?}"
        );
        assert!(
            vcx.debug_bounds("canvas-blk-F0VIRT-170").is_some(),
            "target heading block 170 must be visible after outline click"
        );
        assert!(
            vcx.debug_bounds("canvas-blk-F0VIRT-171").is_some(),
            "checklist block 171 right under heading 170 must be visible"
        );
        assert!(
            vcx.debug_bounds("canvas-blk-F0VIRT-0").is_none(),
            "top block 0 must be virtualized out after jumping to bottom heading"
        );

        // 3. Toggling a checklist item preserves scroll position without jumping back to top.
        let chk_pt = vcx
            .debug_bounds("canvas-chk-F0VIRT-171-0")
            .expect("checklist item 171-0")
            .center();
        vcx.simulate_click(chk_pt, Modifiers::default());
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });

        let top_after_toggle =
            vcx.read(|cx| ui_state("F0VIRT", cx).main_scroll.logical_scroll_top());
        assert_eq!(
            top_after_toggle.item_ix, top_after_jump.item_ix,
            "toggling a checklist block must preserve scroll position via splice (no jump to top)"
        );
        assert_eq!(edits.borrow().len(), 1);
        let toggled_md = vcx.read(|cx| {
            ui_state("F0VIRT", cx)
                .local_doc
                .expect("optimistic local_doc active after toggle")
                .to_markdown()
        });
        assert!(toggled_md.contains("- [x] Confirm canary metrics"));

        // 4. Entering inline checklist edit mode on block 171 also preserves scroll position.
        let add_pt = vcx
            .debug_bounds("canvas-chk-add-F0VIRT-171")
            .expect("checklist + Add item button on block 171")
            .center();
        vcx.simulate_click(add_pt, Modifiers::default());
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });

        let (adding_block, top_after_inline_edit) = vcx.read(|cx| {
            let st = ui_state("F0VIRT", cx);
            (
                st.adding_checklist_block,
                st.main_scroll.logical_scroll_top(),
            )
        });
        assert_eq!(adding_block, Some(TARGET_CHECKLIST_BLOCK));
        assert_eq!(
            top_after_inline_edit.item_ix, top_after_jump.item_ix,
            "opening inline block edit mode must splice in place without jumping scroll to top"
        );
        vcx.update(|_, cx| clear_ui_store(cx));
    }

    #[gpui::test]
    fn in_place_checkbox_toggle_in_tall_block_preserves_offset_in_item(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
            clear_ui_store(cx);
        });

        struct TallChecklistHost {
            doc: CanvasDoc,
            edits: Rc<RefCell<Vec<CanvasEditOp>>>,
        }
        impl Render for TallChecklistHost {
            fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                let edits = self.edits.clone();
                let loaded = Ok(self.doc.clone());
                div().size_full().child(live_canvas_view(
                    "F0TALL",
                    Some(&loaded),
                    "",
                    None,
                    CanvasActions {
                        on_edit: Some(Rc::new(move |op, _, _| edits.borrow_mut().push(op))),
                        ..Default::default()
                    },
                    cx,
                ))
            }
        }

        let mut blocks = vec![
            CanvasBlock::Heading {
                level: 1,
                text: "Tall Checklist".into(),
            },
            CanvasBlock::Checklist(
                (0..25)
                    .map(|i| (false, format!("Checklist verification item {i}")))
                    .collect(),
            ),
        ];
        for i in 0..8 {
            blocks.push(CanvasBlock::Paragraph(format!(
                "Trailing paragraph {i} keeping ample scroll headroom below the checklist."
            )));
        }
        let block_count = blocks.len();
        let doc = CanvasDoc {
            title: "Tall Checklist".into(),
            meta: "Live".into(),
            section_ids: vec![None; block_count],
            blocks,
        };

        let edits: Rc<RefCell<Vec<CanvasEditOp>>> = Rc::new(RefCell::new(Vec::new()));
        let edits_in = edits.clone();
        let win = cx.open_window(
            gpui::size(gpui::px(800.), gpui::px(400.)),
            move |window, cx| {
                let host = cx.new(|_| TallChecklistHost {
                    doc,
                    edits: edits_in,
                });
                Root::new(host, window, cx)
            },
        );
        let mut vcx = VisualTestContext::from_window(win.into(), cx);
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });

        let tall_item_ix = vcx.read(|cx| {
            let st = ui_state("F0TALL", cx);
            st.main_scroll.item_count() - block_count + 1
        });
        vcx.update(|window, cx| {
            mutate_ui(
                "F0TALL",
                |s| {
                    s.main_scroll.scroll_to(ListOffset {
                        item_ix: tall_item_ix,
                        offset_in_item: px(160.),
                    });
                },
                window,
                cx,
            );
            let _ = window.draw(cx);
        });

        let top_before = vcx.read(|cx| ui_state("F0TALL", cx).main_scroll.logical_scroll_top());
        assert_eq!(top_before.item_ix, tall_item_ix);
        assert!(
            top_before.offset_in_item > px(100.),
            "expected to stay scrolled partway into the tall checklist block, got {top_before:?}"
        );

        let chk_pt = (0..25)
            .find_map(|i| {
                let bounds = vcx.debug_bounds(Box::leak(
                    format!("canvas-chk-F0TALL-1-{i}").into_boxed_str(),
                ))?;
                let center = bounds.center();
                (center.y > px(40.) && center.y < px(360.)).then_some(center)
            })
            .expect("visible checklist item inside viewport");

        vcx.simulate_click(chk_pt, Modifiers::default());
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });

        assert_eq!(edits.borrow().len(), 1);
        let top_after = vcx.read(|cx| ui_state("F0TALL", cx).main_scroll.logical_scroll_top());
        assert_eq!(
            top_after.item_ix, top_before.item_ix,
            "toggling checkbox inside tall block must stay on the same anchor item"
        );
        assert_eq!(
            top_after.offset_in_item, top_before.offset_in_item,
            "in-place checkbox toggle must preserve offset_in_item via remeasure_items (before={top_before:?}, after={top_after:?})"
        );
        assert!(top_after.offset_in_item > px(0.));
        vcx.update(|_, cx| clear_ui_store(cx));
    }

    #[gpui::test]
    fn reveal_unmeasured_offscreen_block_via_file_chip_and_f6_in_200_block_canvas(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
            clear_ui_store(cx);
        });

        struct RevealCanvasHost {
            doc: CanvasDoc,
        }
        impl Render for RevealCanvasHost {
            fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                let loaded = Ok(self.doc.clone());
                div().size_full().child(live_canvas_view(
                    "F0REV",
                    Some(&loaded),
                    "",
                    None,
                    CanvasActions::default(),
                    cx,
                ))
            }
        }

        const TARGET_FILE_BLOCK: usize = 180;
        const TARGET_F6_BLOCK: usize = 120;
        let mut blocks = Vec::with_capacity(200);
        blocks.push(CanvasBlock::Heading {
            level: 1,
            text: "Deep Reveal Canvas".into(),
        });
        for i in 1..TARGET_FILE_BLOCK {
            blocks.push(CanvasBlock::Paragraph(format!(
                "Section {i} body text describing canvas rollout milestones."
            )));
        }
        blocks.push(CanvasBlock::DocEmbed {
            kind: crate::canvas::CanvasEmbedKind::List,
            file_id: "F0LIST180".into(),
            title: "Deep Launch Tracker".into(),
            url: "https://slackless.slack.com/lists/T01/F0LIST180".into(),
        });
        for i in (TARGET_FILE_BLOCK + 1)..200 {
            blocks.push(CanvasBlock::Paragraph(format!(
                "Appendix {i} post-launch verification notes."
            )));
        }
        assert_eq!(blocks.len(), 200);

        let doc = CanvasDoc {
            title: "Deep Reveal Canvas".into(),
            meta: "Live".into(),
            section_ids: vec![None; blocks.len()],
            blocks,
        };
        let win = cx.open_window(
            gpui::size(gpui::px(800.), gpui::px(400.)),
            move |window, cx| {
                let host = cx.new(|_| RevealCanvasHost { doc });
                Root::new(host, window, cx)
            },
        );
        let mut vcx = VisualTestContext::from_window(win.into(), cx);
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });

        let (block_start, initial_bounds_180) = vcx.read(|cx| {
            let st = ui_state("F0REV", cx);
            let start = st.main_scroll.item_count() - 200;
            (
                start,
                st.main_scroll.bounds_for_item(start + TARGET_FILE_BLOCK),
            )
        });
        assert!(
            initial_bounds_180.is_none(),
            "block 180 must be unmeasured beyond overdraw before revealing"
        );
        assert!(vcx.debug_bounds("canvas-blk-F0REV-180").is_none());

        // 1. Open the "Files in this canvas" strip and click the chip for unmeasured block 180.
        let toggle_pt = vcx
            .debug_bounds("canvas-files-toggle-F0REV")
            .expect("files strip toggle")
            .center();
        vcx.simulate_click(toggle_pt, Modifiers::default());
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });

        let chip_pt = vcx
            .debug_bounds("canvas-file-chip-F0REV-0")
            .expect("embedded file chip for block 180")
            .center();
        vcx.simulate_click(chip_pt, Modifiers::default());
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });

        let top_after_chip = vcx.read(|cx| ui_state("F0REV", cx).main_scroll.logical_scroll_top());
        assert!(
            top_after_chip.item_ix >= block_start + 170,
            "clicking file chip for unmeasured block 180 must scroll it into view, got {top_after_chip:?}"
        );
        assert!(
            vcx.debug_bounds("canvas-blk-F0REV-180").is_some(),
            "unmeasured block 180 must be rendered in viewport after file chip reveal"
        );
        assert!(
            vcx.debug_bounds("canvas-blk-F0REV-0").is_none(),
            "top block 0 must be virtualized out after jumping to block 180"
        );

        // 2. Scroll back to top and press F6 to reveal another unmeasured block (block 120).
        vcx.update(|window, cx| {
            let fh = ensure_focus_handle("F0REV", cx);
            mutate_ui(
                "F0REV",
                |s| {
                    s.main_scroll.scroll_to(ListOffset {
                        item_ix: 0,
                        offset_in_item: px(0.),
                    });
                    s.keyboard.region = CanvasFocusRegion::Header;
                    s.keyboard.focused_block = Some(TARGET_F6_BLOCK);
                },
                window,
                cx,
            );
            fh.focus(window, cx);
            let _ = window.draw(cx);
        });
        assert!(
            vcx.read(|cx| {
                ui_state("F0REV", cx)
                    .main_scroll
                    .bounds_for_item(block_start + TARGET_F6_BLOCK)
                    .is_none()
            }),
            "block 120 must be unmeasured before F6 reveal"
        );

        vcx.simulate_keystrokes("f6");
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });

        let (region_after_f6, top_after_f6) = vcx.read(|cx| {
            let st = ui_state("F0REV", cx);
            (st.keyboard.region, st.main_scroll.logical_scroll_top())
        });
        assert_eq!(region_after_f6, CanvasFocusRegion::Document);
        assert!(
            top_after_f6.item_ix >= block_start + 110,
            "F6 reveal of unmeasured block 120 must scroll it into view, got {top_after_f6:?}"
        );
        assert!(
            vcx.debug_bounds("canvas-blk-F0REV-120").is_some(),
            "block 120 must be rendered in viewport after F6 reveal"
        );
        vcx.update(|_, cx| clear_ui_store(cx));
    }
}
