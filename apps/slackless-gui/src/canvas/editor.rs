//! Canvas markdown section editor with selection inline formatting bar (`F-COLLAB-133`),
//! block & table helpers (`F-COLLAB-134..136`), quick emoji popover (`F-COLLAB-139`), file upload
//! insertion (`F-COLLAB-140`), and `/` slash-command insert palette (`F-COLLAB-143`).

use std::ops::Range;
use std::rc::Rc;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Textarea, TextareaState};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Sizable as _, Size, h_flex, v_flex,
};
use gpui_kit::gpui::prelude::FluentBuilder as _;
use gpui_kit::gpui::{
    App, Div, Entity, FontWeight, InteractiveElement as _, ParentElement as _, SharedString,
    Stateful, StatefulInteractiveElement as _, Styled as _, Window, div, px,
};
use slackless_core::api::CanvasEditOp;

use crate::canvas::format::{
    BlockFormat, CANVAS_QUICK_EMOJIS, InlineFormat, SlashCommand, add_table_column_at,
    add_table_row_at, apply_block_format, apply_inline_format, apply_slash_command,
    canvas_file_markdown, detect_slash_query, filter_slash_commands, insert_text_at,
    move_last_line,
};
use crate::canvas::model::CanvasDoc;
use crate::canvas::{
    CanvasEditFn, CanvasUiState, CanvasUploadCompleteFn, CanvasUploadFileFn, UploadedCanvasFile,
    editor_is_dirty, mutate_ui, push_undo_snapshot, record_optimistic_doc, ui_state,
};

/// Inputs for [`render_canvas_editor`].
pub(super) struct CanvasEditorCtx<'a> {
    pub(super) key: &'a str,
    pub(super) canvas: &'a CanvasDoc,
    pub(super) server_md: String,
    pub(super) ui: &'a CanvasUiState,
    pub(super) editor: Entity<TextareaState>,
    pub(super) on_edit: Option<CanvasEditFn>,
    pub(super) on_upload_file: Option<CanvasUploadFileFn>,
    pub(super) is_fixture: bool,
}

#[inline(never)]
pub(super) fn render_canvas_editor(ctx: CanvasEditorCtx<'_>, cx: &App) -> Div {
    let CanvasEditorCtx {
        key,
        canvas,
        server_md,
        ui,
        editor,
        on_edit,
        on_upload_file,
        is_fixture,
    } = ctx;
    let theme = cx.theme();
    let current_text = editor.read(cx).value().to_string();
    let current_sel = editor.read(cx).selected_range();
    let slash_match = detect_slash_query(&current_text, current_sel.end);
    let slash_start = slash_match.as_ref().map(|(r, _)| r.start);
    let slash_dismissed = slash_start.is_some() && ui.slash_dismissed_at == slash_start;
    let show_slash = ui.slash_menu_open || (slash_match.is_some() && !slash_dismissed);

    let conflict_banner = ui.remote_changed_while_editing.then(|| {
        render_conflict_banner(
            key,
            canvas,
            &editor,
            server_md.clone(),
            on_edit.clone(),
            is_fixture,
            cx,
        )
    });
    let discard_banner = ui
        .confirm_discard
        .then(|| render_discard_confirm_bar(key, cx));
    let inline_bar = render_inline_toolbar(
        key,
        ui,
        &editor,
        on_upload_file.clone(),
        show_slash,
        slash_start,
        cx,
    );
    let block_bar = render_block_toolbar(key, &editor, cx);
    let emoji_popover = ui
        .emoji_popover_open
        .then(|| render_emoji_popover(key, &editor, cx));
    let slash_palette = show_slash
        .then(|| render_slash_palette(key, &editor, slash_match, current_sel, on_upload_file, cx));
    let footer = render_editor_footer(key, canvas, ui, &editor, server_md, on_edit, is_fixture);

    v_flex()
        .gap_2()
        .children(conflict_banner)
        .children(discard_banner)
        .child(inline_bar)
        .child(block_bar)
        .children(emoji_popover)
        .children(slash_palette)
        .child(
            div()
                .rounded_md()
                .border_1()
                .border_color(theme.border)
                .bg(theme.background)
                .p_2()
                .child(Textarea::new(&editor).appearance(false).bordered(false)),
        )
        .child(footer)
}

fn make_upload_callback(
    key: &str,
    editor: &Entity<TextareaState>,
    replace_range: Option<Range<usize>>,
) -> CanvasUploadCompleteFn {
    let ed = editor.clone();
    let k = key.to_owned();
    Rc::new(
        move |uploaded: UploadedCanvasFile, window: &mut Window, cx: &mut App| {
            let (current, sel) = {
                let st = ed.read(cx);
                (st.value().to_string(), st.selected_range())
            };
            // Re-validate the captured `/file` slash range at callback time because the user may
            // have edited the buffer while the native file picker was open.
            let target = replace_range
                .as_ref()
                .filter(|r| {
                    r.start <= r.end
                        && r.end <= current.len()
                        && current.is_char_boundary(r.start)
                        && current.is_char_boundary(r.end)
                        && current[(*r).clone()].starts_with('/')
                })
                .cloned()
                .unwrap_or(sel);
            let md = canvas_file_markdown(&uploaded.filename, &uploaded.url);
            let snippet = if current.trim().is_empty() || !target.is_empty() {
                md
            } else {
                format!("\n\n{md}")
            };
            let (next, new_sel) = insert_text_at(&current, target, &snippet);
            push_undo_and_set(&k, &ed, current, next, Some(new_sel), window, cx);
            mutate_ui(
                &k,
                |s| {
                    s.slash_menu_open = false;
                    s.slash_dismissed_at = None;
                    s.emoji_popover_open = false;
                },
                window,
                cx,
            );
        },
    )
}

#[inline(never)]
fn render_inline_toolbar(
    key: &str,
    ui: &CanvasUiState,
    editor: &Entity<TextareaState>,
    on_upload_file: Option<CanvasUploadFileFn>,
    show_slash: bool,
    slash_start: Option<usize>,
    cx: &App,
) -> Div {
    let theme = cx.theme();
    let inline_btn =
        |id_suffix: &'static str, icon: IconName, tooltip: &'static str, fmt: InlineFormat| {
            let ed = editor.clone();
            let k = key.to_owned();
            Button::new(SharedString::from(format!("canvas-inl-{k}-{id_suffix}")))
                .debug_selector(|| format!("canvas-inl-{key}-{id_suffix}"))
                .ghost()
                .with_size(Size::XSmall)
                .icon(icon)
                .tooltip(tooltip)
                .on_click(move |_, window, cx| {
                    let (current, sel) = {
                        let st = ed.read(cx);
                        (st.value().to_string(), st.selected_range())
                    };
                    let (next, new_sel) = apply_inline_format(&current, sel, fmt);
                    push_undo_and_set(&k, &ed, current, next, Some(new_sel), window, cx);
                })
        };

    let current_text = editor.read(cx).value();
    let matches_undo_top = ui
        .undo_stack
        .last()
        .is_some_and(|top| top.as_str() == current_text.as_ref());
    let can_undo = ui.undo_stack.len() > 1 || (ui.undo_stack.last().is_some() && !matches_undo_top);
    let can_redo = !ui.redo_stack.is_empty() && matches_undo_top;
    let ed_undo = editor.clone();
    let k_undo = key.to_owned();
    let ed_redo = editor.clone();
    let k_redo = key.to_owned();
    let k_emoji = key.to_owned();
    let k_slash = key.to_owned();

    h_flex()
        .flex_wrap()
        .items_center()
        .gap_1()
        .px_2()
        .py_1p5()
        .rounded_md()
        .border_1()
        .border_color(theme.border)
        .bg(theme.secondary.opacity(0.42))
        .child(inline_btn(
            "bold",
            IconName::Bold,
            "Bold (**text**)",
            InlineFormat::Bold,
        ))
        .child(inline_btn(
            "italic",
            IconName::Italic,
            "Italic (*text*)",
            InlineFormat::Italic,
        ))
        .child(inline_btn(
            "strike",
            IconName::Strikethrough,
            "Strikethrough (~~text~~)",
            InlineFormat::Strike,
        ))
        .child(inline_btn(
            "code",
            IconName::CodeXml,
            "Inline code (`code`)",
            InlineFormat::Code,
        ))
        .child(inline_btn(
            "link",
            IconName::Link,
            "Link ([label](url))",
            InlineFormat::Link,
        ))
        .child(div().w(px(1.)).h(px(16.)).bg(theme.border).mx_1())
        .child(
            Button::new(SharedString::from(format!("canvas-emoji-btn-{key}")))
                .debug_selector(|| format!("canvas-emoji-btn-{key}"))
                .when(ui.emoji_popover_open, |b| b.primary())
                .when(!ui.emoji_popover_open, |b| b.ghost())
                .with_size(Size::XSmall)
                .icon(IconName::FaceGrinning)
                .tooltip("Insert emoji")
                .on_click(move |_, window, cx| {
                    mutate_ui(
                        &k_emoji,
                        |s| {
                            s.emoji_popover_open = !s.emoji_popover_open;
                            if s.emoji_popover_open {
                                s.slash_menu_open = false;
                                s.slash_dismissed_at = slash_start;
                            }
                        },
                        window,
                        cx,
                    );
                }),
        )
        .when_some(on_upload_file, |bar, upload_cb| {
            let on_done = make_upload_callback(key, editor, None);
            bar.child(
                Button::new(SharedString::from(format!("canvas-upload-btn-{key}")))
                    .ghost()
                    .with_size(Size::XSmall)
                    .icon(IconName::Plus)
                    .label("File")
                    .tooltip("Upload a file or image into this canvas")
                    .on_click(move |_, window, cx| {
                        upload_cb(on_done.clone(), window, cx);
                    }),
            )
        })
        .child(
            Button::new(SharedString::from(format!("canvas-slash-btn-{key}")))
                .debug_selector(|| format!("canvas-slash-btn-{key}"))
                .when(show_slash, |b| b.primary())
                .when(!show_slash, |b| b.outline())
                .with_size(Size::XSmall)
                .icon(IconName::SquareSlash)
                .label("Insert")
                .tooltip("Open slash insert menu (or type / at start of line)")
                .on_click(move |_, window, cx| {
                    mutate_ui(
                        &k_slash,
                        |s| {
                            if show_slash {
                                s.slash_menu_open = false;
                                s.slash_dismissed_at = slash_start;
                            } else {
                                s.slash_menu_open = true;
                                s.slash_dismissed_at = None;
                                s.emoji_popover_open = false;
                            }
                        },
                        window,
                        cx,
                    );
                }),
        )
        .child(div().flex_1())
        .child(
            Button::new(SharedString::from(format!("canvas-undo-{key}")))
                .debug_selector(|| format!("canvas-undo-{key}"))
                .ghost()
                .with_size(Size::XSmall)
                .icon(IconName::Undo)
                .tooltip("Undo canvas edit")
                .disabled(!can_undo)
                .on_click(move |_, window, cx| {
                    let current = ed_undo.read(cx).value().to_string();
                    let mut target = None;
                    mutate_ui(
                        &k_undo,
                        |s| {
                            if s.undo_stack.last().map(String::as_str) == Some(current.as_str()) {
                                if s.undo_stack.len() > 1 {
                                    s.redo_stack.push(current);
                                    let _ = s.undo_stack.pop();
                                    target = s.undo_stack.last().cloned();
                                }
                            } else if let Some(prev) = s.undo_stack.last().cloned() {
                                s.redo_stack.push(current);
                                target = Some(prev);
                            }
                            if target.is_some() {
                                s.slash_dismissed_at = None;
                                s.last_editor_text = target.clone();
                                s.last_edit_at = None;
                                s.confirm_discard = false;
                            }
                        },
                        window,
                        cx,
                    );
                    if let Some(prev) = target {
                        ed_undo.update(cx, |st, cx| st.set_value(prev, window, cx));
                    }
                }),
        )
        .child(
            Button::new(SharedString::from(format!("canvas-redo-{key}")))
                .debug_selector(|| format!("canvas-redo-{key}"))
                .ghost()
                .with_size(Size::XSmall)
                .icon(IconName::Redo)
                .tooltip("Redo canvas edit")
                .disabled(!can_redo)
                .on_click(move |_, window, cx| {
                    let current = ed_redo.read(cx).value().to_string();
                    let mut target = None;
                    mutate_ui(
                        &k_redo,
                        |s| {
                            if s.undo_stack.last().map(String::as_str) != Some(current.as_str()) {
                                s.redo_stack.clear();
                                return;
                            }
                            if let Some(next) = s.redo_stack.pop() {
                                if s.undo_stack.last().map(String::as_str) != Some(next.as_str()) {
                                    s.undo_stack.push(next.clone());
                                }
                                s.slash_dismissed_at = None;
                                s.last_editor_text = Some(next.clone());
                                s.last_edit_at = None;
                                s.confirm_discard = false;
                                target = Some(next);
                            }
                        },
                        window,
                        cx,
                    );
                    if let Some(next) = target {
                        ed_redo.update(cx, |st, cx| st.set_value(next, window, cx));
                    }
                }),
        )
}

#[inline(never)]
fn render_block_toolbar(key: &str, editor: &Entity<TextareaState>, cx: &App) -> Div {
    let theme = cx.theme();
    let block_btn =
        |id_suffix: &'static str, label: &'static str, tooltip: &'static str, fmt: BlockFormat| {
            let ed = editor.clone();
            let k = key.to_owned();
            Button::new(SharedString::from(format!("canvas-blk-{k}-{id_suffix}")))
                .debug_selector(|| format!("canvas-blk-{key}-{id_suffix}"))
                .outline()
                .with_size(Size::XSmall)
                .label(label)
                .tooltip(tooltip)
                .on_click(move |_, window, cx| {
                    let (current, sel) = {
                        let st = ed.read(cx);
                        (st.value().to_string(), st.selected_range())
                    };
                    let (next, new_sel) = apply_block_format(&current, sel, fmt);
                    push_undo_and_set(&k, &ed, current, next, Some(new_sel), window, cx);
                })
        };

    let ed_add_row = editor.clone();
    let k_add_row = key.to_owned();
    let ed_add_col = editor.clone();
    let k_add_col = key.to_owned();
    let ed_up = editor.clone();
    let k_up = key.to_owned();
    let ed_down = editor.clone();
    let k_down = key.to_owned();

    h_flex()
        .flex_wrap()
        .items_center()
        .gap_1()
        .px_2()
        .py_1p5()
        .rounded_md()
        .border_1()
        .border_color(theme.border)
        .bg(theme.secondary.opacity(0.22))
        .child(block_btn(
            "heading",
            "H",
            "Cycle heading level (plain / H1 / H2 / H3)",
            BlockFormat::CycleHeading,
        ))
        .child(block_btn(
            "quote",
            "Quote",
            "Toggle blockquote (> )",
            BlockFormat::Quote,
        ))
        .child(block_btn(
            "bullet",
            "Bullets",
            "Toggle bulleted list (- )",
            BlockFormat::Bullet,
        ))
        .child(block_btn(
            "numbered",
            "1. List",
            "Toggle numbered list (1. )",
            BlockFormat::Numbered,
        ))
        .child(block_btn(
            "checklist",
            "Checklist",
            "Toggle checklist (- [ ] )",
            BlockFormat::Checklist,
        ))
        .child(block_btn(
            "codeblock",
            "Code block",
            "Wrap selection or insert fenced code block",
            BlockFormat::CodeBlock,
        ))
        .child(block_btn(
            "table",
            "Table",
            "Insert 3-column markdown table",
            BlockFormat::Table,
        ))
        .child(
            Button::new(SharedString::from(format!("canvas-tbl-row-{key}")))
                .debug_selector(|| format!("canvas-tbl-row-{key}"))
                .outline()
                .with_size(Size::XSmall)
                .label("+ Row")
                .tooltip("Add row to active markdown table")
                .on_click(move |_, window, cx| {
                    let (current, sel) = {
                        let st = ed_add_row.read(cx);
                        (st.value().to_string(), st.selected_range())
                    };
                    let (next, new_sel) = add_table_row_at(&current, sel.end);
                    push_undo_and_set(
                        &k_add_row,
                        &ed_add_row,
                        current,
                        next,
                        Some(new_sel),
                        window,
                        cx,
                    );
                }),
        )
        .child(
            Button::new(SharedString::from(format!("canvas-tbl-col-{key}")))
                .debug_selector(|| format!("canvas-tbl-col-{key}"))
                .outline()
                .with_size(Size::XSmall)
                .label("+ Col")
                .tooltip("Add column to active markdown table")
                .on_click(move |_, window, cx| {
                    let (current, sel) = {
                        let st = ed_add_col.read(cx);
                        (st.value().to_string(), st.selected_range())
                    };
                    let (next, new_sel) = add_table_column_at(&current, sel.end);
                    push_undo_and_set(
                        &k_add_col,
                        &ed_add_col,
                        current,
                        next,
                        Some(new_sel),
                        window,
                        cx,
                    );
                }),
        )
        .child(block_btn(
            "divider",
            "Divider",
            "Insert horizontal divider (---)",
            BlockFormat::Divider,
        ))
        .child(div().flex_1())
        .child(
            Button::new(SharedString::from(format!("canvas-line-up-{key}")))
                .debug_selector(|| format!("canvas-line-up-{key}"))
                .ghost()
                .with_size(Size::XSmall)
                .icon(IconName::ArrowUp)
                .tooltip("Move last line up")
                .on_click(move |_, window, cx| {
                    let current = ed_up.read(cx).value().to_string();
                    let next = move_last_line(&current, -1);
                    push_undo_and_set(&k_up, &ed_up, current, next, None, window, cx);
                }),
        )
        .child(
            Button::new(SharedString::from(format!("canvas-line-down-{key}")))
                .debug_selector(|| format!("canvas-line-down-{key}"))
                .ghost()
                .with_size(Size::XSmall)
                .icon(IconName::ArrowDown)
                .tooltip("Move last line down")
                .on_click(move |_, window, cx| {
                    let current = ed_down.read(cx).value().to_string();
                    let next = move_last_line(&current, 1);
                    push_undo_and_set(&k_down, &ed_down, current, next, None, window, cx);
                }),
        )
}

#[inline(never)]
fn render_emoji_popover(key: &str, editor: &Entity<TextareaState>, cx: &App) -> Div {
    let theme = cx.theme();
    let mut grid = h_flex().flex_wrap().gap_1();
    for &code in CANVAS_QUICK_EMOJIS {
        let glyph = crate::emoji::display_glyph(code).unwrap_or_else(|| format!(":{code}:"));
        let ed = editor.clone();
        let k = key.to_owned();
        let insert_glyph = glyph.clone();
        grid = grid.child(
            Button::new(SharedString::from(format!(
                "canvas-pick-emoji-{key}-{code}"
            )))
            .debug_selector(|| format!("canvas-pick-emoji-{key}-{code}"))
            .ghost()
            .with_size(Size::XSmall)
            .label(glyph)
            .tooltip(format!(":{code}:"))
            .on_click(move |_, window, cx| {
                let (current, sel) = {
                    let st = ed.read(cx);
                    (st.value().to_string(), st.selected_range())
                };
                let (next, new_sel) = insert_text_at(&current, sel, &insert_glyph);
                push_undo_and_set(&k, &ed, current, next, Some(new_sel), window, cx);
                mutate_ui(&k, |s| s.emoji_popover_open = false, window, cx);
            }),
        );
    }
    let k_close = key.to_owned();
    v_flex()
        .gap_1p5()
        .p_2()
        .rounded_md()
        .border_1()
        .border_color(theme.border)
        .bg(theme.background)
        .child(
            h_flex()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .text_xs()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.muted_foreground)
                        .child("Quick emoji"),
                )
                .child(
                    Button::new(SharedString::from(format!("canvas-emoji-close-{key}")))
                        .debug_selector(|| format!("canvas-emoji-close-{key}"))
                        .ghost()
                        .with_size(Size::XSmall)
                        .icon(IconName::X)
                        .on_click(move |_, window, cx| {
                            mutate_ui(&k_close, |s| s.emoji_popover_open = false, window, cx);
                        }),
                ),
        )
        .child(grid)
}

#[inline(never)]
fn render_slash_palette(
    key: &str,
    editor: &Entity<TextareaState>,
    slash_match: Option<(Range<usize>, String)>,
    current_sel: Range<usize>,
    on_upload_file: Option<CanvasUploadFileFn>,
    cx: &App,
) -> Div {
    let theme = cx.theme();
    let has_slash_match = slash_match.is_some();
    let slash_start = slash_match.as_ref().map(|(r, _)| r.start);
    let (replace_range, query) = slash_match.unwrap_or_else(|| (current_sel, String::new()));
    let matches = filter_slash_commands(&query);
    let k_close = key.to_owned();
    let hover_bg = theme.accent;
    let muted = theme.muted_foreground;
    let fg = theme.foreground;

    let mut list = v_flex().gap_0p5();
    if matches.is_empty() {
        list = list.child(
            div()
                .px_2()
                .py_1()
                .text_xs()
                .text_color(muted)
                .child("No matching insert commands."),
        );
    } else {
        for spec in matches {
            let ed = editor.clone();
            let k = key.to_owned();
            let range = replace_range.clone();
            let upload = on_upload_file.clone();
            let on_done = make_upload_callback(key, editor, Some(replace_range.clone()));
            let cmd = spec.cmd;
            list = list.child(
                h_flex()
                    .id(SharedString::from(format!(
                        "canvas-slash-item-{key}-{}",
                        spec.trigger
                    )))
                    .debug_selector(|| format!("canvas-slash-item-{key}-{}", spec.trigger))
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .px_2()
                    .py_1()
                    .rounded_sm()
                    .cursor_pointer()
                    .hover(move |el| el.bg(hover_bg))
                    .on_click(move |_, window, cx| {
                        if cmd == SlashCommand::Emoji {
                            if has_slash_match && !range.is_empty() {
                                let current = ed.read(cx).value().to_string();
                                let (next, new_sel) = insert_text_at(&current, range.clone(), "");
                                push_undo_and_set(
                                    &k,
                                    &ed,
                                    current,
                                    next,
                                    Some(new_sel),
                                    window,
                                    cx,
                                );
                            }
                            mutate_ui(
                                &k,
                                |s| {
                                    s.slash_menu_open = false;
                                    s.slash_dismissed_at = None;
                                    s.emoji_popover_open = true;
                                },
                                window,
                                cx,
                            );
                            return;
                        }
                        if cmd == SlashCommand::File {
                            if let Some(cb) = &upload {
                                cb(on_done.clone(), window, cx);
                            } else {
                                mutate_ui(
                                    &k,
                                    |s| {
                                        s.slash_menu_open = false;
                                        s.slash_dismissed_at = slash_start;
                                    },
                                    window,
                                    cx,
                                );
                            }
                            return;
                        }
                        let current = ed.read(cx).value().to_string();
                        let (next, new_sel) = apply_slash_command(&current, range.clone(), cmd);
                        push_undo_and_set(&k, &ed, current, next, Some(new_sel), window, cx);
                        mutate_ui(
                            &k,
                            |s| {
                                s.slash_menu_open = false;
                                s.slash_dismissed_at = None;
                            },
                            window,
                            cx,
                        );
                    })
                    .child(
                        h_flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(fg)
                                    .child(spec.label),
                            )
                            .child(div().text_xs().text_color(muted).child(spec.description)),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(muted)
                            .child(format!("/{}", spec.trigger)),
                    ),
            );
        }
    }

    v_flex()
        .gap_1()
        .p_2()
        .rounded_md()
        .border_1()
        .border_color(theme.border)
        .bg(theme.background)
        .child(
            h_flex()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .text_xs()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(muted)
                        .child(if query.is_empty() {
                            "Insert block (slash commands)".to_owned()
                        } else {
                            format!("Insert matching /{query}")
                        }),
                )
                .child(
                    Button::new(SharedString::from(format!("canvas-slash-close-{key}")))
                        .debug_selector(|| format!("canvas-slash-close-{key}"))
                        .ghost()
                        .with_size(Size::XSmall)
                        .icon(IconName::X)
                        .on_click(move |_, window, cx| {
                            mutate_ui(
                                &k_close,
                                |s| {
                                    s.slash_menu_open = false;
                                    s.slash_dismissed_at = slash_start;
                                },
                                window,
                                cx,
                            );
                        }),
                ),
        )
        .child(list)
}

struct EditorSaveSpec {
    key: String,
    title: String,
    meta: String,
    markdown: String,
    live_base_md: Option<String>,
}

fn commit_editor_save(
    spec: EditorSaveSpec,
    on_edit: Option<&CanvasEditFn>,
    window: &mut Window,
    cx: &mut App,
) {
    let EditorSaveSpec {
        key,
        title,
        meta,
        markdown,
        live_base_md,
    } = spec;
    let updated = CanvasDoc::from_markdown(title, meta, &markdown);
    mutate_ui(
        &key,
        |s| {
            s.editing = false;
            s.editor = None;
            s.base_revision_md = None;
            s.editor_initial_md = None;
            s.remote_changed_while_editing = false;
            s.confirm_discard = false;
            s.emoji_popover_open = false;
            s.slash_menu_open = false;
            s.slash_dismissed_at = None;
            s.last_editor_text = None;
            s.last_edit_at = None;
            record_optimistic_doc(s, updated, live_base_md);
        },
        window,
        cx,
    );
    if let Some(cb) = on_edit {
        cb(
            CanvasEditOp::Replace {
                section_id: None,
                markdown,
            },
            window,
            cx,
        );
    }
}

#[inline(never)]
fn render_conflict_banner(
    key: &str,
    canvas: &CanvasDoc,
    editor: &Entity<TextareaState>,
    server_md: String,
    on_edit: Option<CanvasEditFn>,
    is_fixture: bool,
    cx: &App,
) -> Stateful<Div> {
    let theme = cx.theme();
    let k_reload = key.to_owned();
    let ed_reload = editor.clone();
    let md_reload = server_md.clone();

    let k_overwrite = key.to_owned();
    let ed_overwrite = editor.clone();
    let title_overwrite = canvas.title.clone();
    let meta_overwrite = canvas.meta.clone();

    h_flex()
        .id(SharedString::from(format!("canvas-conflict-banner-{key}")))
        .debug_selector(|| format!("canvas-conflict-banner-{key}"))
        .flex_wrap()
        .items_center()
        .justify_between()
        .gap_2()
        .px_3()
        .py_2()
        .rounded_md()
        .border_1()
        .border_color(theme.warning.opacity(0.6))
        .bg(theme.warning.opacity(0.14))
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
                        .text_color(theme.warning),
                )
                .child("This canvas changed remotely while you were editing."),
        )
        .child(
            h_flex()
                .gap_1p5()
                .child(
                    Button::new(SharedString::from(format!("canvas-conflict-reload-{key}")))
                        .debug_selector(|| format!("canvas-conflict-reload-{key}"))
                        .outline()
                        .with_size(Size::XSmall)
                        .icon(IconName::RefreshCw)
                        .label("Reload remote")
                        .on_click(move |_, window, cx| {
                            let latest = md_reload.clone();
                            ed_reload.update(cx, |st, cx| {
                                st.set_value(latest.clone(), window, cx);
                            });
                            mutate_ui(
                                &k_reload,
                                |s| {
                                    s.base_revision_md = Some(latest.clone());
                                    s.editor_initial_md = Some(latest.clone());
                                    s.remote_changed_while_editing = false;
                                    s.confirm_discard = false;
                                    s.undo_stack = vec![latest.clone()];
                                    s.redo_stack.clear();
                                    s.last_editor_text = Some(latest);
                                    s.last_edit_at = None;
                                    s.local_doc = None;
                                    s.optimistic_base_md = None;
                                    s.optimistic_intermediates.clear();
                                },
                                window,
                                cx,
                            );
                        }),
                )
                .child(
                    Button::new(SharedString::from(format!(
                        "canvas-conflict-overwrite-{key}"
                    )))
                    .debug_selector(|| format!("canvas-conflict-overwrite-{key}"))
                    .primary()
                    .with_size(Size::XSmall)
                    .label("Overwrite anyway")
                    .on_click(move |_, window, cx| {
                        let markdown = ed_overwrite.read(cx).value().to_string();
                        commit_editor_save(
                            EditorSaveSpec {
                                key: k_overwrite.clone(),
                                title: title_overwrite.clone(),
                                meta: meta_overwrite.clone(),
                                markdown,
                                live_base_md: (!is_fixture).then(|| server_md.clone()),
                            },
                            on_edit.as_ref(),
                            window,
                            cx,
                        );
                    }),
                ),
        )
}

#[inline(never)]
fn render_discard_confirm_bar(key: &str, cx: &App) -> Stateful<Div> {
    let theme = cx.theme();
    let k_yes = key.to_owned();
    let k_no = key.to_owned();

    h_flex()
        .id(SharedString::from(format!("canvas-discard-banner-{key}")))
        .debug_selector(|| format!("canvas-discard-banner-{key}"))
        .flex_wrap()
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
                .child("Discard unsaved changes?"),
        )
        .child(
            h_flex()
                .gap_1p5()
                .child(
                    Button::new(SharedString::from(format!("canvas-discard-confirm-{key}")))
                        .debug_selector(|| format!("canvas-discard-confirm-{key}"))
                        .primary()
                        .with_size(Size::XSmall)
                        .label("Discard changes")
                        .on_click(move |_, window, cx| {
                            mutate_ui(
                                &k_yes,
                                |s| {
                                    s.editing = false;
                                    s.editor = None;
                                    s.base_revision_md = None;
                                    s.editor_initial_md = None;
                                    s.remote_changed_while_editing = false;
                                    s.confirm_discard = false;
                                    s.emoji_popover_open = false;
                                    s.slash_menu_open = false;
                                    s.slash_dismissed_at = None;
                                    s.undo_stack.clear();
                                    s.redo_stack.clear();
                                    s.last_editor_text = None;
                                    s.last_edit_at = None;
                                },
                                window,
                                cx,
                            );
                        }),
                )
                .child(
                    Button::new(SharedString::from(format!("canvas-discard-cancel-{key}")))
                        .debug_selector(|| format!("canvas-discard-cancel-{key}"))
                        .outline()
                        .with_size(Size::XSmall)
                        .label("Keep editing")
                        .on_click(move |_, window, cx| {
                            mutate_ui(&k_no, |s| s.confirm_discard = false, window, cx);
                        }),
                ),
        )
}

#[inline(never)]
fn render_editor_footer(
    key: &str,
    canvas: &CanvasDoc,
    ui: &CanvasUiState,
    editor: &Entity<TextareaState>,
    server_md: String,
    on_edit: Option<CanvasEditFn>,
    is_fixture: bool,
) -> Div {
    let k_cancel = key.to_owned();
    let k_save = key.to_owned();
    let ed_save = editor.clone();
    let title_save = canvas.title.clone();
    let meta_save = canvas.meta.clone();
    let has_conflict = ui.remote_changed_while_editing;

    h_flex()
        .justify_end()
        .gap_2()
        .child(
            Button::new(SharedString::from(format!("canvas-cancel-{key}")))
                .debug_selector(|| format!("canvas-cancel-{key}"))
                .outline()
                .with_size(Size::Small)
                .label("Cancel")
                .on_click(move |_, window, cx| {
                    let is_dirty = editor_is_dirty(&ui_state(&k_cancel, cx), cx);
                    mutate_ui(
                        &k_cancel,
                        |s| {
                            if is_dirty {
                                s.confirm_discard = true;
                            } else {
                                s.editing = false;
                                s.editor = None;
                                s.base_revision_md = None;
                                s.editor_initial_md = None;
                                s.remote_changed_while_editing = false;
                                s.confirm_discard = false;
                                s.emoji_popover_open = false;
                                s.slash_menu_open = false;
                                s.slash_dismissed_at = None;
                                s.undo_stack.clear();
                                s.redo_stack.clear();
                                s.last_editor_text = None;
                                s.last_edit_at = None;
                            }
                        },
                        window,
                        cx,
                    );
                }),
        )
        .child(
            Button::new(SharedString::from(format!("canvas-save-{key}")))
                .debug_selector(|| "canvas-save-btn".to_owned())
                .primary()
                .with_size(Size::Small)
                .icon(IconName::Check)
                .label("Save changes")
                .disabled(has_conflict)
                .when(has_conflict, |b| {
                    b.tooltip("Resolve remote conflict before saving")
                })
                .on_click(move |_, window, cx| {
                    let state = ui_state(&k_save, cx);
                    let conflicted = !is_fixture
                        && (state.remote_changed_while_editing
                            || state
                                .base_revision_md
                                .as_deref()
                                .is_some_and(|base| base != server_md.as_str()));
                    if conflicted {
                        mutate_ui(
                            &k_save,
                            |s| s.remote_changed_while_editing = true,
                            window,
                            cx,
                        );
                        return;
                    }
                    let markdown = ed_save.read(cx).value().to_string();
                    commit_editor_save(
                        EditorSaveSpec {
                            key: k_save.clone(),
                            title: title_save.clone(),
                            meta: meta_save.clone(),
                            markdown,
                            live_base_md: (!is_fixture).then(|| server_md.clone()),
                        },
                        on_edit.as_ref(),
                        window,
                        cx,
                    );
                }),
        )
}

pub(super) fn push_undo_and_set(
    key: &str,
    editor: &Entity<TextareaState>,
    current: String,
    next: String,
    new_selection: Option<Range<usize>>,
    window: &mut Window,
    cx: &mut App,
) {
    if current == next {
        return;
    }
    mutate_ui(
        key,
        |s| {
            push_undo_snapshot(&mut s.undo_stack, current);
            push_undo_snapshot(&mut s.undo_stack, next.clone());
            s.redo_stack.clear();
            s.slash_dismissed_at = None;
            s.last_editor_text = Some(next.clone());
            s.last_edit_at = None;
            s.confirm_discard = false;
        },
        window,
        cx,
    );
    editor.update(cx, |state, cx| {
        state.set_value(next, window, cx);
        if let Some(sel) = new_selection {
            state.set_selected_range(sel, cx);
        }
    });
}

#[cfg(test)]
mod editor_regression_tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    use gpui_kit::VisualTestContext;
    use gpui_kit::base::Root;
    use gpui_kit::gpui::{
        self, AppContext as _, Context, Focusable as _, IntoElement, Modifiers, ParentElement as _,
        Render, Styled as _, Window,
    };
    use slackless_core::api::CanvasEditOp;

    use crate::canvas::{CanvasActions, CanvasDoc, clear_ui_store, live_canvas_view, ui_state};

    #[gpui::test]
    fn live_canvas_conflict_banner_gates_save_and_supports_reload_and_overwrite(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
            clear_ui_store(cx);
        });

        struct ConflictHost {
            doc: CanvasDoc,
            edits: Rc<RefCell<Vec<CanvasEditOp>>>,
        }
        impl Render for ConflictHost {
            fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                let edits = self.edits.clone();
                let loaded = Ok(self.doc.clone());
                gpui::div().size_full().child(live_canvas_view(
                    "F0CONF",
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

        let edits: Rc<RefCell<Vec<CanvasEditOp>>> = Rc::new(RefCell::new(Vec::new()));
        let edits_in = edits.clone();
        let host_slot: Rc<RefCell<Option<gpui::Entity<ConflictHost>>>> =
            Rc::new(RefCell::new(None));
        let host_in = host_slot.clone();
        let initial = CanvasDoc::from_markdown("Spec".into(), "Live".into(), "# Spec\n\nInitial");
        let win = cx.open_window(
            gpui::size(gpui::px(980.), gpui::px(900.)),
            move |window, cx| {
                let host = cx.new(|_| ConflictHost {
                    doc: initial,
                    edits: edits_in,
                });
                *host_in.borrow_mut() = Some(host.clone());
                Root::new(host, window, cx)
            },
        );
        let host = host_slot.borrow_mut().take().expect("ConflictHost mounted");
        let mut vcx = VisualTestContext::from_window(win.into(), cx);
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });

        // Enter edit mode and make a local draft edit.
        let edit_pt = vcx
            .debug_bounds("canvas-edit-toggle-F0CONF")
            .expect("edit toggle")
            .center();
        vcx.simulate_click(edit_pt, Modifiers::default());
        vcx.run_until_parked();
        let editor = vcx.update(|window, cx| {
            let _ = window.draw(cx);
            let st = ui_state("F0CONF", cx);
            assert_eq!(st.base_revision_md.as_deref(), Some("# Spec\n\nInitial"));
            let ed = st.editor.expect("editor initialized");
            ed.update(cx, |ta, cx| {
                ta.set_value("# Spec\n\nLocal draft".to_owned(), window, cx);
            });
            ed
        });

        // Simulate a concurrent remote edit arriving while editing.
        vcx.update(|window, cx| {
            host.update(cx, |h, cx| {
                h.doc =
                    CanvasDoc::from_markdown("Spec".into(), "Live".into(), "# Spec\n\nTeammate");
                cx.notify();
            });
            let _ = window.draw(cx);
        });

        assert!(
            vcx.read(|cx| ui_state("F0CONF", cx).remote_changed_while_editing),
            "remote change while editing must set remote_changed_while_editing"
        );
        assert!(
            vcx.debug_bounds("canvas-conflict-banner-F0CONF").is_some(),
            "conflict banner must render"
        );

        // Normal Save changes is gated and must NOT silently overwrite teammate edits.
        let save_pt = vcx
            .debug_bounds("canvas-save-btn")
            .expect("save button")
            .center();
        vcx.simulate_click(save_pt, Modifiers::default());
        vcx.run_until_parked();
        assert!(
            edits.borrow().is_empty(),
            "Save changes must be gated while remote conflict is unresolved"
        );

        // Reload remote replaces editor buffer with latest server revision and clears conflict.
        let reload_pt = vcx
            .debug_bounds("canvas-conflict-reload-F0CONF")
            .expect("reload remote button")
            .center();
        vcx.simulate_click(reload_pt, Modifiers::default());
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            assert_eq!(editor.read(cx).value(), "# Spec\n\nTeammate");
            assert!(!ui_state("F0CONF", cx).remote_changed_while_editing);
        });
        assert!(
            vcx.debug_bounds("canvas-conflict-banner-F0CONF").is_none(),
            "conflict banner must clear after Reload remote"
        );

        // Trigger a second remote conflict and verify Overwrite anyway explicitly saves local draft.
        vcx.update(|window, cx| {
            editor.update(cx, |ta, cx| {
                ta.set_value("# Spec\n\nLocal override".to_owned(), window, cx);
            });
            host.update(cx, |h, cx| {
                h.doc =
                    CanvasDoc::from_markdown("Spec".into(), "Live".into(), "# Spec\n\nTeammate v2");
                cx.notify();
            });
            let _ = window.draw(cx);
        });
        let overwrite_pt = vcx
            .debug_bounds("canvas-conflict-overwrite-F0CONF")
            .expect("overwrite anyway button")
            .center();
        vcx.simulate_click(overwrite_pt, Modifiers::default());
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            assert!(!ui_state("F0CONF", cx).editing);
        });
        assert!(
            edits.borrow().iter().any(|op| matches!(
                op,
                CanvasEditOp::Replace { markdown, .. } if markdown.contains("Local override")
            )),
            "Overwrite anyway must emit Replace with local draft"
        );
        vcx.update(|_, cx| clear_ui_store(cx));
    }

    #[gpui::test]
    fn dirty_preview_preserves_draft_and_cancel_requires_discard_confirmation(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
            clear_ui_store(cx);
        });

        struct DraftHost(CanvasDoc);
        impl Render for DraftHost {
            fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                let loaded = Ok(self.0.clone());
                gpui::div().size_full().child(live_canvas_view(
                    "F0DRFT",
                    Some(&loaded),
                    "",
                    None,
                    CanvasActions {
                        on_edit: Some(Rc::new(|_, _, _| {})),
                        ..Default::default()
                    },
                    cx,
                ))
            }
        }

        let doc = CanvasDoc::from_markdown("Draft".into(), "Live".into(), "Original body");
        let win = cx.open_window(
            gpui::size(gpui::px(980.), gpui::px(900.)),
            move |window, cx| {
                let host = cx.new(|_| DraftHost(doc));
                Root::new(host, window, cx)
            },
        );
        let mut vcx = VisualTestContext::from_window(win.into(), cx);
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });

        // Open Edit and modify buffer.
        let edit_pt = vcx
            .debug_bounds("canvas-edit-toggle-F0DRFT")
            .expect("edit toggle")
            .center();
        vcx.simulate_click(edit_pt, Modifiers::default());
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            let ed = ui_state("F0DRFT", cx).editor.expect("editor");
            ed.update(cx, |ta, cx| {
                ta.set_value("Original body + unsaved draft".to_owned(), window, cx);
            });
            let _ = window.draw(cx);
        });

        // Toggle Preview -> must preserve draft; switching back to Edit must NOT wipe it!
        let preview_pt = vcx
            .debug_bounds("canvas-edit-toggle-F0DRFT")
            .expect("preview toggle")
            .center();
        vcx.simulate_click(preview_pt, Modifiers::default());
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            assert!(!ui_state("F0DRFT", cx).editing);
        });
        assert!(
            vcx.debug_bounds("canvas-draft-resume-F0DRFT").is_some(),
            "Preview mode with dirty draft must render preserved draft banner"
        );

        let resume_pt = vcx
            .debug_bounds("canvas-edit-toggle-F0DRFT")
            .expect("edit toggle to resume")
            .center();
        vcx.simulate_click(resume_pt, Modifiers::default());
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            let ed = ui_state("F0DRFT", cx).editor.expect("preserved editor");
            assert_eq!(ed.read(cx).value(), "Original body + unsaved draft");
        });

        // Clicking Cancel while dirty asks for confirmation instead of silently dropping edits.
        let cancel_pt = vcx
            .debug_bounds("canvas-cancel-F0DRFT")
            .expect("cancel button")
            .center();
        vcx.simulate_click(cancel_pt, Modifiers::default());
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            assert!(ui_state("F0DRFT", cx).editing);
            assert!(ui_state("F0DRFT", cx).confirm_discard);
        });
        assert!(
            vcx.debug_bounds("canvas-discard-banner-F0DRFT").is_some(),
            "dirty Cancel must show Discard unsaved changes confirmation"
        );

        // Clicking Keep editing preserves the draft and closes confirmation.
        let keep_pt = vcx
            .debug_bounds("canvas-discard-cancel-F0DRFT")
            .expect("keep editing button")
            .center();
        vcx.simulate_click(keep_pt, Modifiers::default());
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            assert!(ui_state("F0DRFT", cx).editing);
            assert!(!ui_state("F0DRFT", cx).confirm_discard);
        });

        // Confirming discard exits edit mode and clears the draft.
        let cancel_pt2 = vcx
            .debug_bounds("canvas-cancel-F0DRFT")
            .expect("cancel button 2")
            .center();
        vcx.simulate_click(cancel_pt2, Modifiers::default());
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        let confirm_pt = vcx
            .debug_bounds("canvas-discard-confirm-F0DRFT")
            .expect("confirm discard button")
            .center();
        vcx.simulate_click(confirm_pt, Modifiers::default());
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            let st = ui_state("F0DRFT", cx);
            assert!(!st.editing);
            assert!(st.editor.is_none());
        });
        vcx.update(|_, cx| clear_ui_store(cx));
    }

    #[gpui::test]
    fn editor_typing_checkpoints_undo_only_latest_edit_instead_of_whole_session(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
            clear_ui_store(cx);
        });

        struct TypingUndoHost(CanvasDoc);
        impl Render for TypingUndoHost {
            fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                let loaded = Ok(self.0.clone());
                gpui::div().size_full().child(live_canvas_view(
                    "F0TYPU",
                    Some(&loaded),
                    "",
                    None,
                    CanvasActions {
                        on_edit: Some(Rc::new(|_, _, _| {})),
                        ..Default::default()
                    },
                    cx,
                ))
            }
        }

        let doc = CanvasDoc::from_markdown("Undo".into(), "Live".into(), "Start");
        let win = cx.open_window(
            gpui::size(gpui::px(980.), gpui::px(900.)),
            move |window, cx| {
                let host = cx.new(|_| TypingUndoHost(doc));
                Root::new(host, window, cx)
            },
        );
        let mut vcx = VisualTestContext::from_window(win.into(), cx);
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });

        let edit_pt = vcx
            .debug_bounds("canvas-edit-toggle-F0TYPU")
            .expect("edit toggle")
            .center();
        vcx.simulate_click(edit_pt, Modifiers::default());
        vcx.run_until_parked();
        let editor = vcx.update(|window, cx| {
            let _ = window.draw(cx);
            let ed = ui_state("F0TYPU", cx).editor.expect("editor");
            ed.update(cx, |ta, cx| ta.set_selected_range(5..5, cx));
            ed.read(cx).focus_handle(cx).focus(window, cx);
            ed
        });

        // Type two separate words with a word boundary between them.
        vcx.simulate_input(" first ");
        vcx.run_until_parked();
        vcx.simulate_input("second");
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            assert_eq!(editor.read(cx).value(), "Start first second");
        });

        // First Undo reverts only "second", preserving "Start first ".
        let undo_pt = vcx
            .debug_bounds("canvas-undo-F0TYPU")
            .expect("undo button")
            .center();
        vcx.simulate_click(undo_pt, Modifiers::default());
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            assert_eq!(
                editor.read(cx).value(),
                "Start first ",
                "First Undo must revert only the latest typed word, not the entire session"
            );
        });

        // Second Undo reverts back to initial snapshot "Start".
        let undo_pt2 = vcx
            .debug_bounds("canvas-undo-F0TYPU")
            .expect("undo button 2")
            .center();
        vcx.simulate_click(undo_pt2, Modifiers::default());
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            assert_eq!(editor.read(cx).value(), "Start");
        });

        // Redo restores each typing checkpoint in order.
        let redo_pt = vcx
            .debug_bounds("canvas-redo-F0TYPU")
            .expect("redo button")
            .center();
        vcx.simulate_click(redo_pt, Modifiers::default());
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            assert_eq!(editor.read(cx).value(), "Start first ");
        });
        vcx.update(|_, cx| clear_ui_store(cx));
    }
}
