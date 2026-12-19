//! Live Slack List item detail drawer: typed field editors, subtasks, and record comments.

use gpui_kit::component::input::{Enter, Escape, InputEvent, MoveDown, MoveUp};

use super::*;

const MAX_VISIBLE_ASSIGNEE_ROWS: usize = 50;

#[derive(Clone)]
struct CellEditTarget {
    list_key: String,
    row_id: String,
    col_id: String,
    kind: String,
    raw_cell: Option<SlackListCellValue>,
}

fn toggle_assignee_user(
    target: &CellEditTarget,
    uid: &UserId,
    update_cb: &UpdateListCellFn,
    window: &mut Window,
    cx: &mut App,
) {
    let current = effective_cell_value_in_store(
        &target.list_key,
        &target.row_id,
        &target.col_id,
        target.raw_cell.as_ref(),
        cx,
    );
    let mut next: Vec<UserId> = match current {
        Some(SlackListCellValue::Users(u)) => u,
        _ => Vec::new(),
    };
    if next.contains(uid) {
        next.retain(|id| id != uid);
    } else {
        next.push(uid.clone());
    }
    let next_value = if next.is_empty() {
        ListCellInputValue::Clear
    } else {
        ListCellInputValue::Users(next)
    };
    record_pending_cell_edit(
        &target.list_key,
        &target.row_id,
        &target.col_id,
        target.raw_cell.as_ref(),
        &next_value,
        window,
        cx,
    );
    update_cb(
        target.row_id.clone(),
        ListCellInput {
            column_id: target.col_id.clone(),
            value: next_value,
        },
        window,
        cx,
    );
}

fn toggle_assignee_picker(
    list_key: &str,
    row_id: &str,
    col_id: &str,
    window: &mut Window,
    cx: &mut App,
) {
    let already_open = panel_state(list_key, cx)
        .assignee_picker
        .as_ref()
        .is_some_and(|p| p.row_id == row_id && p.col_id == col_id);
    if already_open {
        mutate_panel(list_key, |s| s.assignee_picker = None, window, cx);
        focus_list_root(list_key, window, cx);
        return;
    }
    let filter = cx.new(|cx| InputState::new(window, cx).placeholder("Search people…"));
    let key_sub = list_key.to_owned();
    cx.subscribe(&filter, move |_, event: &InputEvent, cx| {
        if let InputEvent::Change = event {
            if cx.has_global::<ListUiStore>()
                && let Some(panel) = cx.global_mut::<ListUiStore>().panels.get_mut(&key_sub)
                && let Some(picker) = panel.assignee_picker.as_mut()
            {
                picker.selected_ix = None;
            }
            cx.refresh_windows();
        }
    })
    .detach();
    let focus_filter = filter.clone();
    let rid = row_id.to_owned();
    let cid = col_id.to_owned();
    mutate_panel(
        list_key,
        |s| {
            s.assignee_picker = Some(AssigneePickerState {
                row_id: rid,
                col_id: cid,
                filter,
                selected_ix: None,
            });
        },
        window,
        cx,
    );
    focus_filter.read(cx).focus_handle(cx).focus(window, cx);
}

fn commit_cell_edit(
    target: &CellEditTarget,
    input: &CellEditorInput,
    update_cb: &UpdateListCellFn,
    window: &mut Window,
    cx: &mut App,
) {
    let still_editing = panel_state(&target.list_key, cx)
        .editing_cell
        .as_ref()
        .is_some_and(|ed| ed.row_id == target.row_id && ed.col_id == target.col_id);
    if !still_editing {
        return;
    }
    let raw = input.value(cx);
    match validate_and_parse_cell_input(&target.kind, &raw) {
        Ok(cell_val) => {
            record_pending_cell_edit(
                &target.list_key,
                &target.row_id,
                &target.col_id,
                target.raw_cell.as_ref(),
                &cell_val,
                window,
                cx,
            );
            mutate_panel(&target.list_key, |s| s.editing_cell = None, window, cx);
            focus_list_root(&target.list_key, window, cx);
            update_cb(
                target.row_id.clone(),
                ListCellInput {
                    column_id: target.col_id.clone(),
                    value: cell_val,
                },
                window,
                cx,
            );
        }
        Err(err_msg) => {
            mutate_panel(
                &target.list_key,
                |s| {
                    if let Some(ed) = s.editing_cell.as_mut()
                        && ed.row_id == target.row_id
                        && ed.col_id == target.col_id
                    {
                        ed.error = Some(err_msg);
                    }
                },
                window,
                cx,
            );
        }
    }
}

fn cancel_cell_edit(list_key: &str, window: &mut Window, cx: &mut App) {
    mutate_panel(list_key, |s| s.editing_cell = None, window, cx);
    focus_list_root(list_key, window, cx);
}

fn cell_editor_initial_value(kind: &str, val: Option<&SlackListCellValue>) -> String {
    match val {
        Some(SlackListCellValue::Text(s)) if kind == "rating" => parse_rating_stars(s)
            .map(|count| count.to_string())
            .unwrap_or_else(|| s.clone()),
        Some(SlackListCellValue::Text(s))
        | Some(SlackListCellValue::Date(s))
        | Some(SlackListCellValue::Number(s)) => s.clone(),
        Some(SlackListCellValue::Link { url, .. }) => url.clone(),
        _ => String::new(),
    }
}

pub(super) fn render_live_detail_drawer(
    ctx: &ListRenderCtx<'_>,
    cx: &App,
) -> Option<Stateful<Div>> {
    let ListRenderCtx {
        data,
        raw_data,
        fixtures,
        list_key,
        primary_ix,
        state,
        actions,
    } = *ctx;
    let theme = cx.theme();
    let list_key = list_key.to_owned();
    state
        .selected_record_id
        .as_deref()
        .and_then(|record_id| data.rows.iter().find(|r| r.id == record_id))
        .map(|rec| {
            let raw_rec = raw_data.rows.iter().find(|r| r.id == rec.id);
            let item_title = data
                .columns
                .get(primary_ix)
                .and_then(|col| row_cell(rec, col))
                .and_then(|v| match v {
                    SlackListCellValue::Text(s) if !s.trim().is_empty() => Some(s.trim().to_owned()),
                    _ => None,
                });
            let key_close = list_key.clone();
            let key_del = list_key.clone();
            let key_arch = list_key.clone();
            let row_id_del = rec.id.clone();
            let row_id_arch = rec.id.clone();
            let on_delete = actions.on_delete_item.clone();
            let on_archive = actions.on_archive_item.clone();
            let mut panel = v_flex()
                .id("list-live-detail")
                .debug_selector(|| "list-live-detail".to_owned())
                .w(px(340.))
                .flex_none()
                .h_full()
                .overflow_y_scroll()
                .border_l_1()
                .border_color(theme.border)
                .bg(theme.background)
                .p_4()
                .gap_3()
                .child(
                    h_flex()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .pb_2()
                        .border_b_1()
                        .border_color(theme.border)
                        .child(
                            div()
                                .text_sm()
                                .font_weight(FontWeight::BOLD)
                                .child("Item details"),
                        )
                        .child(
                            h_flex()
                                .items_center()
                                .gap_1()
                                .child({
                                    let key_share = list_key.clone();
                                    let rec_id_share = rec.id.clone();
                                    Button::new("list-live-detail-share")
                                        .debug_selector(|| "list-live-detail-share".to_owned())
                                        .ghost()
                                        .with_size(Size::XSmall)
                                        .icon(IconName::UserPlus)
                                        .tooltip("Share item (grants list access)")
                                        .on_click(move |_, window, cx| {
                                            share::open_share_panel(
                                                &key_share,
                                                share::ListShareTab::Share,
                                                Some(rec_id_share.clone()),
                                                window,
                                                cx,
                                            );
                                        })
                                })
                                .when_some(on_archive, |row, arch| {
                                    row.child(
                                        Button::new("list-live-detail-archive")
                                            .debug_selector(|| {
                                                "list-live-detail-archive".to_owned()
                                            })
                                            .ghost()
                                            .with_size(Size::XSmall)
                                            .icon(IconName::Archive)
                                            .tooltip("Archive item")
                                            .on_click(move |_, window, cx| {
                                                let rid = row_id_arch.clone();
                                                mutate_panel(
                                                    &key_arch,
                                                    |s| {
                                                        s.archived_rows.insert(rid.clone());
                                                        s.selected_record_id = None;
                                                        s.editing_cell = None;
                                                        s.comment_input = None;
                                                        s.assignee_picker = None;
                                                    },
                                                    window,
                                                    cx,
                                                );
                                                arch(row_id_arch.clone(), window, cx);
                                            }),
                                    )
                                })
                                .when_some(on_delete, |row, del| {
                                    let confirm_body = match item_title {
                                        Some(title) => format!(
                                            "Permanently delete \"{title}\"? This action cannot be undone."
                                        ),
                                        None => "Permanently delete this item? This action cannot be undone.".to_owned(),
                                    };
                                    row.child(
                                        Button::new("list-live-detail-delete")
                                            .debug_selector(|| "list-live-detail-delete".to_owned())
                                            .ghost()
                                            .with_size(Size::XSmall)
                                            .icon(IconName::Trash)
                                            .tooltip("Delete item")
                                            .on_click(move |_, window, cx| {
                                                let key_confirm = key_del.clone();
                                                let rid_confirm = row_id_del.clone();
                                                let del_confirm = del.clone();
                                                crate::ui::ConfirmDialog::new(
                                                    "Delete item?",
                                                    confirm_body.clone(),
                                                    "Delete Item",
                                                )
                                                .danger()
                                                .open(window, cx, move |window, cx| {
                                                    mutate_panel(
                                                        &key_confirm,
                                                        |s| {
                                                            s.selected_record_id = None;
                                                            s.editing_cell = None;
                                                            s.comment_input = None;
                                                            s.assignee_picker = None;
                                                        },
                                                        window,
                                                        cx,
                                                    );
                                                    del_confirm(rid_confirm.clone(), window, cx);
                                                });
                                            }),
                                    )
                                })
                                .child(
                                    Button::new("list-live-detail-close")
                                        .debug_selector(|| "list-live-detail-close".to_owned())
                                        .ghost()
                                        .with_size(Size::XSmall)
                                        .icon(IconName::X)
                                        .on_click(move |_, window, cx| {
                                            mutate_panel(
                                                &key_close,
                                                |s| {
                                                    s.selected_record_id = None;
                                                    s.editing_cell = None;
                                                    s.comment_input = None;
                                                    s.assignee_picker = None;
                                                },
                                                window,
                                                cx,
                                            );
                                        }),
                                ),
                        ),
                );
            for (col_ix, col) in data.columns.iter().enumerate() {
                let val = row_cell(rec, col);
                let raw_cell = raw_rec.and_then(|r| row_cell(r, col)).cloned();
                let cell_scope = format!("det-{}-{}", rec.id, col.id);
                let control = if let Some(update_cb) = actions.on_update_cell.clone() {
                    let row_id = rec.id.clone();
                    let col_id = col.id.clone();
                    let target = CellEditTarget {
                        list_key: list_key.clone(),
                        row_id: row_id.clone(),
                        col_id: col_id.clone(),
                        kind: col.kind.clone(),
                        raw_cell: raw_cell.clone(),
                    };
                    match col.kind.as_str() {
                        "checkbox" | "todo_completed" | "completed" => {
                            let checked = matches!(val, Some(SlackListCellValue::Checkbox(true)));
                            let key_chk = list_key.clone();
                            let raw_chk = raw_cell.clone();
                            h_flex()
                                .id(SharedString::from(format!("list-det-chk-{col_ix}")))
                                .debug_selector(move || format!("list-det-chk-{col_ix}"))
                                .items_center()
                                .gap_1p5()
                                .cursor_pointer()
                                .on_click(move |_, window, cx| {
                                    let live_val = effective_cell_value_in_store(
                                        &key_chk,
                                        &row_id,
                                        &col_id,
                                        raw_chk.as_ref(),
                                        cx,
                                    );
                                    let is_checked = matches!(
                                        live_val,
                                        Some(SlackListCellValue::Checkbox(true))
                                    );
                                    let next_value = ListCellInputValue::Checkbox(!is_checked);
                                    record_pending_cell_edit(
                                        &key_chk,
                                        &row_id,
                                        &col_id,
                                        raw_chk.as_ref(),
                                        &next_value,
                                        window,
                                        cx,
                                    );
                                    update_cb(
                                        row_id.clone(),
                                        ListCellInput {
                                            column_id: col_id.clone(),
                                            value: next_value,
                                        },
                                        window,
                                        cx,
                                    );
                                })
                                .child(live_cell(val, col, &cell_scope, fixtures, cx))
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(theme.muted_foreground)
                                        .child(if checked { "Checked" } else { "Unchecked" }),
                                )
                                .into_any_element()
                        }
                        "select" | "multi_select" if !col.choices.is_empty() => {
                            let is_multi = col.kind == "multi_select";
                            let current = match val {
                                Some(SlackListCellValue::Select(opts)) => opts.clone(),
                                _ => Vec::new(),
                            };
                            let current_label = if current.is_empty() {
                                "Select…".to_owned()
                            } else {
                                current
                                    .iter()
                                    .map(|v| {
                                        col.choices
                                            .iter()
                                            .find(|c| c.value == *v)
                                            .map(|c| c.label.as_str())
                                            .unwrap_or(v.as_str())
                                    })
                                    .collect::<Vec<_>>()
                                    .join(", ")
                            };
                            let choices = col.choices.clone();
                            let key_sel = list_key.clone();
                            let raw_sel = raw_cell.clone();
                            Button::new(SharedString::from(format!("list-det-sel-{col_ix}")))
                                .debug_selector(move || format!("list-det-sel-{col_ix}"))
                                .outline()
                                .with_size(Size::XSmall)
                                .label(current_label)
                                .dropdown_menu(move |mut menu, _, cx| {
                                    let live_current = match effective_cell_value_in_store(
                                        &key_sel,
                                        &row_id,
                                        &col_id,
                                        raw_sel.as_ref(),
                                        cx,
                                    ) {
                                        Some(SlackListCellValue::Select(opts)) => opts,
                                        _ => Vec::new(),
                                    };
                                    for ch in &choices {
                                        let cb = update_cb.clone();
                                        let key_item = key_sel.clone();
                                        let rid = row_id.clone();
                                        let cid = col_id.clone();
                                        let raw_item = raw_sel.clone();
                                        let opt_val = ch.value.clone();
                                        let checked = live_current.contains(&opt_val);
                                        menu = menu.item(
                                            PopupMenuItem::new(ch.label.clone())
                                                .checked(checked)
                                                .on_click(move |_, window, cx| {
                                                    let cur_opts =
                                                        match effective_cell_value_in_store(
                                                            &key_item,
                                                            &rid,
                                                            &cid,
                                                            raw_item.as_ref(),
                                                            cx,
                                                        ) {
                                                            Some(SlackListCellValue::Select(
                                                                opts,
                                                            )) => opts,
                                                            _ => Vec::new(),
                                                        };
                                                    let currently_checked =
                                                        cur_opts.contains(&opt_val);
                                                    let next_value = if is_multi {
                                                        let mut next = cur_opts;
                                                        if currently_checked {
                                                            next.retain(|v| v != &opt_val);
                                                        } else {
                                                            next.push(opt_val.clone());
                                                        }
                                                        if next.is_empty() {
                                                            ListCellInputValue::Clear
                                                        } else {
                                                            ListCellInputValue::Select(next)
                                                        }
                                                    } else if currently_checked {
                                                        ListCellInputValue::Clear
                                                    } else {
                                                        ListCellInputValue::Select(vec![
                                                            opt_val.clone(),
                                                        ])
                                                    };
                                                    record_pending_cell_edit(
                                                        &key_item,
                                                        &rid,
                                                        &cid,
                                                        raw_item.as_ref(),
                                                        &next_value,
                                                        window,
                                                        cx,
                                                    );
                                                    cb(
                                                        rid.clone(),
                                                        ListCellInput {
                                                            column_id: cid.clone(),
                                                            value: next_value,
                                                        },
                                                        window,
                                                        cx,
                                                    );
                                                }),
                                        );
                                    }
                                    menu
                                })
                                .into_any_element()
                        }
                        "user" | "todo_assignee" | "assignee" => {
                            let current: Vec<UserId> = match val {
                                Some(SlackListCellValue::Users(u)) => u.clone(),
                                _ => Vec::new(),
                            };
                            let label = if current.is_empty() {
                                "Assign…".to_owned()
                            } else {
                                current
                                    .iter()
                                    .map(|id| fixtures.user_name(id))
                                    .collect::<Vec<_>>()
                                    .join(", ")
                            };
                            let picker_open = state
                                .assignee_picker
                                .as_ref()
                                .filter(|p| p.row_id == row_id && p.col_id == col_id)
                                .cloned();
                            let key_btn = list_key.clone();
                            let rid_btn = row_id.clone();
                            let cid_btn = col_id.clone();
                            let trigger =
                                Button::new(SharedString::from(format!("list-det-usr-{col_ix}")))
                                    .debug_selector(move || format!("list-det-usr-{col_ix}"))
                                    .outline()
                                    .with_size(Size::XSmall)
                                    .icon(IconName::User)
                                    .label(label)
                                    .on_click(move |_, window, cx| {
                                        toggle_assignee_picker(
                                            &key_btn, &rid_btn, &cid_btn, window, cx,
                                        );
                                    });
                            if let Some(picker) = picker_open {
                                let query = picker.filter.read(cx).value().to_string();
                                let all_matches = filter_assignable_users(fixtures, &query);
                                let total_matches = all_matches.len();
                                let visible_matches: Vec<(UserId, String, String)> = all_matches
                                    .into_iter()
                                    .take(MAX_VISIBLE_ASSIGNEE_ROWS)
                                    .collect();
                                let visible_len = visible_matches.len();
                                let selected_ix = picker.selected_ix;
                                let key_down = list_key.clone();
                                let key_up = list_key.clone();
                                let key_esc = list_key.clone();
                                let target_enter = target.clone();
                                let cb_enter = update_cb.clone();
                                let visible_ids_enter: Vec<UserId> = visible_matches
                                    .iter()
                                    .map(|(uid, _, _)| uid.clone())
                                    .collect();
                                let hover = theme.accent;
                                let mut list_box = v_flex()
                                    .id(SharedString::from(format!(
                                        "list-det-usr-list-{col_ix}"
                                    )))
                                    .max_h(px(200.))
                                    .overflow_y_scroll()
                                    .gap_0p5();
                                if visible_matches.is_empty() {
                                    list_box = list_box.child(
                                        div()
                                            .px_2()
                                            .py_1p5()
                                            .text_xs()
                                            .text_color(theme.muted_foreground)
                                            .child("No matching people."),
                                    );
                                } else {
                                    for (ix, (uid, name, handle)) in
                                        visible_matches.into_iter().enumerate()
                                    {
                                        let is_checked = current.contains(&uid);
                                        let is_highlighted = selected_ix == Some(ix);
                                        let target_row = target.clone();
                                        let cb_row = update_cb.clone();
                                        let uid_click = uid.clone();
                                        list_box = list_box.child(
                                            h_flex()
                                                .id(SharedString::from(format!(
                                                    "list-det-usr-opt-{col_ix}-{ix}"
                                                )))
                                                .debug_selector(move || {
                                                    format!("list-det-usr-opt-{col_ix}-{ix}")
                                                })
                                                .items_center()
                                                .gap_1p5()
                                                .px_2()
                                                .py_1()
                                                .rounded_sm()
                                                .cursor_pointer()
                                                .text_xs()
                                                .when(is_highlighted, |el| el.bg(hover))
                                                .hover(move |el| el.bg(hover))
                                                .child(
                                                    div()
                                                        .w(px(14.))
                                                        .flex_none()
                                                        .flex()
                                                        .items_center()
                                                        .justify_center()
                                                        .when(is_checked, |c| {
                                                            c.child(
                                                                Icon::new(IconName::Check)
                                                                    .size(px(12.))
                                                                    .text_color(theme.primary),
                                                            )
                                                        }),
                                                )
                                                .child(crate::avatars::user_chip(
                                                    fixtures, &uid, 18.,
                                                ))
                                                .child(
                                                    div()
                                                        .flex_1()
                                                        .min_w_0()
                                                        .truncate()
                                                        .font_weight(FontWeight::MEDIUM)
                                                        .child(name),
                                                )
                                                .when(!handle.is_empty(), |r| {
                                                    r.child(
                                                        div()
                                                            .flex_none()
                                                            .text_color(theme.muted_foreground)
                                                            .child(format!("@{handle}")),
                                                    )
                                                })
                                                .on_click(move |_, window, cx| {
                                                    toggle_assignee_user(
                                                        &target_row,
                                                        &uid_click,
                                                        &cb_row,
                                                        window,
                                                        cx,
                                                    );
                                                }),
                                        );
                                    }
                                    if total_matches > MAX_VISIBLE_ASSIGNEE_ROWS {
                                        list_box = list_box.child(
                                            div()
                                                .px_2()
                                                .py_1()
                                                .text_xs()
                                                .text_color(theme.muted_foreground)
                                                .child(format!(
                                                    "Showing {MAX_VISIBLE_ASSIGNEE_ROWS} of {total_matches} — type to filter"
                                                )),
                                        );
                                    }
                                }
                                v_flex()
                                    .w_full()
                                    .gap_1p5()
                                    .child(trigger)
                                    .child(
                                        v_flex()
                                            .id(SharedString::from(format!(
                                                "list-det-usr-picker-{col_ix}"
                                            )))
                                            .debug_selector(move || {
                                                format!("list-det-usr-picker-{col_ix}")
                                            })
                                            .w_full()
                                            .gap_1()
                                            .p_1p5()
                                            .rounded_md()
                                            .border_1()
                                            .border_color(theme.border)
                                            .bg(theme.popover)
                                            .capture_action(move |_: &MoveDown, window, cx| {
                                                if visible_len > 0 {
                                                    mutate_panel(
                                                        &key_down,
                                                        |s| {
                                                            if let Some(p) =
                                                                s.assignee_picker.as_mut()
                                                            {
                                                                p.selected_ix =
                                                                    Some(match p.selected_ix {
                                                                        None => 0,
                                                                        Some(i) => (i + 1)
                                                                            .min(visible_len - 1),
                                                                    });
                                                            }
                                                        },
                                                        window,
                                                        cx,
                                                    );
                                                }
                                                cx.stop_propagation();
                                            })
                                            .capture_action(move |_: &MoveUp, window, cx| {
                                                if visible_len > 0 {
                                                    mutate_panel(
                                                        &key_up,
                                                        |s| {
                                                            if let Some(p) =
                                                                s.assignee_picker.as_mut()
                                                            {
                                                                p.selected_ix =
                                                                    Some(match p.selected_ix {
                                                                        None | Some(0) => 0,
                                                                        Some(i) => i - 1,
                                                                    });
                                                            }
                                                        },
                                                        window,
                                                        cx,
                                                    );
                                                }
                                                cx.stop_propagation();
                                            })
                                            .capture_action(
                                                move |action: &Enter, window, cx| {
                                                    if !action.secondary
                                                        && !action.shift
                                                        && let Some(uid) = visible_ids_enter.get(
                                                            panel_state(&target_enter.list_key, cx)
                                                                .assignee_picker
                                                                .as_ref()
                                                                .and_then(|p| p.selected_ix)
                                                                .unwrap_or(0),
                                                        )
                                                    {
                                                        toggle_assignee_user(
                                                            &target_enter,
                                                            uid,
                                                            &cb_enter,
                                                            window,
                                                            cx,
                                                        );
                                                    }
                                                    cx.stop_propagation();
                                                },
                                            )
                                            .capture_action(move |_: &Escape, window, cx| {
                                                mutate_panel(
                                                    &key_esc,
                                                    |s| s.assignee_picker = None,
                                                    window,
                                                    cx,
                                                );
                                                focus_list_root(&key_esc, window, cx);
                                                cx.stop_propagation();
                                            })
                                            .child(
                                                crate::ui::forms::single_line_search_box(
                                                    &picker.filter,
                                                    cx,
                                                )
                                                .debug_selector(move || {
                                                    format!("list-det-usr-search-{col_ix}")
                                                })
                                                .bg(theme.background),
                                            )
                                            .child(list_box),
                                    )
                                    .into_any_element()
                            } else {
                                trigger.into_any_element()
                            }
                        }
                        kind if !matches!(
                            kind,
                            "created_by"
                                | "last_edited_by"
                                | "created_time"
                                | "last_edited_time"
                                | "vote"
                        ) =>
                        {
                            let editing_this = state
                                .editing_cell
                                .as_ref()
                                .filter(|ed| ed.row_id == row_id && ed.col_id == col_id)
                                .cloned();
                            if let Some(editing) = editing_this {
                                let input_save = editing.input.clone();
                                let input_enter = editing.input.clone();
                                let target_save = target.clone();
                                let target_enter = target.clone();
                                let cb_enter = update_cb.clone();
                                let key_cancel = list_key.clone();
                                let key_esc = list_key.clone();
                                let is_single_line =
                                    matches!(editing.input, CellEditorInput::SingleLine(_));
                                let has_error = editing.error.is_some();
                                let mut input_box = match &editing.input {
                                    CellEditorInput::SingleLine(inp) => {
                                        crate::ui::forms::single_line_input_box(inp, cx)
                                    }
                                    CellEditorInput::MultiLine(ta) => {
                                        crate::preferences::text_input_box(ta, true, cx)
                                    }
                                };
                                if has_error {
                                    input_box = input_box.border_color(theme.danger);
                                }
                                v_flex()
                                    .w_full()
                                    .gap_1p5()
                                    .capture_action(move |_: &Escape, window, cx| {
                                        cancel_cell_edit(&key_esc, window, cx);
                                        cx.stop_propagation();
                                    })
                                    .when(is_single_line, |el| {
                                        el.capture_action(move |action: &Enter, window, cx| {
                                            if !action.secondary && !action.shift {
                                                commit_cell_edit(
                                                    &target_enter,
                                                    &input_enter,
                                                    &cb_enter,
                                                    window,
                                                    cx,
                                                );
                                            }
                                            cx.stop_propagation();
                                        })
                                    })
                                    .child(input_box)
                                    .when_some(editing.error, |col_el, err_msg| {
                                        col_el.child(
                                            h_flex()
                                                .debug_selector(move || {
                                                    format!("list-det-err-{col_ix}")
                                                })
                                                .items_center()
                                                .gap_1()
                                                .text_xs()
                                                .text_color(theme.danger)
                                                .child(
                                                    Icon::new(IconName::TriangleAlert)
                                                        .flex_none()
                                                        .size(px(12.))
                                                        .text_color(theme.danger),
                                                )
                                                .child(div().flex_1().min_w_0().child(err_msg)),
                                        )
                                    })
                                    .child(
                                        h_flex()
                                            .justify_end()
                                            .gap_1()
                                            .child(
                                                Button::new(SharedString::from(format!(
                                                    "list-det-cancel-{col_ix}"
                                                )))
                                                .debug_selector(move || {
                                                    format!("list-det-cancel-{col_ix}")
                                                })
                                                .ghost()
                                                .with_size(Size::XSmall)
                                                .label("Cancel")
                                                .on_click(move |_, window, cx| {
                                                    cancel_cell_edit(&key_cancel, window, cx);
                                                }),
                                            )
                                            .child(
                                                Button::new(SharedString::from(format!(
                                                    "list-det-save-{col_ix}"
                                                )))
                                                .debug_selector(move || {
                                                    format!("list-det-save-{col_ix}")
                                                })
                                                .primary()
                                                .with_size(Size::XSmall)
                                                .label("Save")
                                                .on_click(move |_, window, cx| {
                                                    commit_cell_edit(
                                                        &target_save,
                                                        &input_save,
                                                        &update_cb,
                                                        window,
                                                        cx,
                                                    );
                                                }),
                                            ),
                                    )
                                    .into_any_element()
                            } else {
                                let initial = cell_editor_initial_value(&col.kind, val);
                                let key_ed = list_key.clone();
                                let target_ed = target.clone();
                                let cb_ed = update_cb.clone();
                                let hover = theme.secondary.opacity(0.4);
                                h_flex()
                                    .id(SharedString::from(format!("list-det-edit-{col_ix}")))
                                    .debug_selector(move || format!("list-det-edit-{col_ix}"))
                                    .w_full()
                                    .items_center()
                                    .justify_between()
                                    .gap_2()
                                    .px_1p5()
                                    .py_1()
                                    .rounded_sm()
                                    .cursor_pointer()
                                    .hover(move |el| el.bg(hover))
                                    .on_click(move |_, window, cx| {
                                        let editor_input =
                                            if is_single_line_cell_kind(&target_ed.kind) {
                                                let placeholder =
                                                    cell_input_placeholder(&target_ed.kind);
                                                let inp = cx.new(|cx| {
                                                    let mut st = InputState::new(window, cx)
                                                        .placeholder(placeholder);
                                                    if !initial.is_empty() {
                                                        st.set_value(initial.clone(), window, cx);
                                                    }
                                                    st
                                                });
                                                let win = window.window_handle();
                                                let key_sub = key_ed.clone();
                                                let target_sub = target_ed.clone();
                                                let cb_sub = cb_ed.clone();
                                                cx.subscribe(
                                                    &inp,
                                                    move |inp_ent, event: &InputEvent, cx| match event
                                                    {
                                                        InputEvent::Change => {
                                                            if cx.has_global::<ListUiStore>()
                                                                && let Some(panel) = cx
                                                                    .global_mut::<ListUiStore>()
                                                                    .panels
                                                                    .get_mut(&key_sub)
                                                                && let Some(ed) =
                                                                    panel.editing_cell.as_mut()
                                                                && ed.error.is_some()
                                                            {
                                                                ed.error = None;
                                                                cx.refresh_windows();
                                                            }
                                                        }
                                                        InputEvent::PressEnter {
                                                            secondary: false,
                                                            ..
                                                        } => {
                                                            let inp_copy =
                                                                CellEditorInput::SingleLine(
                                                                    inp_ent.clone(),
                                                                );
                                                            let target_copy = target_sub.clone();
                                                            let cb_copy = cb_sub.clone();
                                                            cx.defer(move |cx| {
                                                                let _ = win.update(
                                                                    cx,
                                                                    |_, window, cx| {
                                                                        commit_cell_edit(
                                                                            &target_copy,
                                                                            &inp_copy,
                                                                            &cb_copy,
                                                                            window,
                                                                            cx,
                                                                        );
                                                                    },
                                                                );
                                                            });
                                                        }
                                                        _ => {}
                                                    },
                                                )
                                                .detach();
                                                CellEditorInput::SingleLine(inp)
                                            } else {
                                                let ta = cx.new(|cx| {
                                                    TextareaState::new(window, cx)
                                                        .default_value(initial.clone())
                                                });
                                                let key_sub = key_ed.clone();
                                                cx.subscribe(
                                                    &ta,
                                                    move |_, event: &InputEvent, cx| {
                                                        if let InputEvent::Change = event
                                                            && cx.has_global::<ListUiStore>()
                                                            && let Some(panel) = cx
                                                                .global_mut::<ListUiStore>()
                                                                .panels
                                                                .get_mut(&key_sub)
                                                            && let Some(ed) =
                                                                panel.editing_cell.as_mut()
                                                            && ed.error.is_some()
                                                        {
                                                            ed.error = None;
                                                            cx.refresh_windows();
                                                        }
                                                    },
                                                )
                                                .detach();
                                                CellEditorInput::MultiLine(ta)
                                            };
                                        let focus_input = editor_input.clone();
                                        let rid_ed = target_ed.row_id.clone();
                                        let cid_ed = target_ed.col_id.clone();
                                        mutate_panel(
                                            &key_ed,
                                            |s| {
                                                s.editing_cell = Some(EditingCell {
                                                    row_id: rid_ed,
                                                    col_id: cid_ed,
                                                    input: editor_input,
                                                    error: None,
                                                });
                                            },
                                            window,
                                            cx,
                                        );
                                        focus_input.focus(window, cx);
                                    })
                                    .child(live_cell(val, col, &cell_scope, fixtures, cx))
                                    .child(
                                        Icon::new(IconName::Pencil)
                                            .size(px(12.))
                                            .text_color(theme.muted_foreground),
                                    )
                                    .into_any_element()
                            }
                        }
                        _ => h_flex()
                            .items_center()
                            .text_sm()
                            .child(live_cell(val, col, &cell_scope, fixtures, cx))
                            .into_any_element(),
                    }
                } else {
                    h_flex()
                        .items_center()
                        .text_sm()
                        .child(live_cell(val, col, &cell_scope, fixtures, cx))
                        .into_any_element()
                };
                panel = panel.child(
                    v_flex()
                        .gap_1()
                        .child(
                            h_flex()
                                .items_center()
                                .gap_1p5()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child(
                                    Icon::new(live_column_icon(&col.kind))
                                        .size(px(12.))
                                        .text_color(theme.muted_foreground),
                                )
                                .child(col.name.clone()),
                        )
                        .child(h_flex().w_full().items_center().text_sm().child(control)),
                );
            }
            let child_subtasks =
                subtask_rows_for_parent(data, &rec.id, &state.archived_rows, state.show_archived);
            if !child_subtasks.is_empty() {
                let mut sub_section = v_flex()
                    .gap_1p5()
                    .pt_2()
                    .border_t_1()
                    .border_color(theme.border)
                    .child(
                        div()
                            .text_xs()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.muted_foreground)
                            .child(format!("Subtasks ({})", child_subtasks.len())),
                    );
                let primary_col = data.columns.get(primary_ix);
                for sub_ix in child_subtasks {
                    let sub_row = &data.rows[sub_ix];
                    let sub_id = sub_row.id.clone();
                    let sub_archived = is_row_archived(sub_row, &state.archived_rows);
                    let key_sub = list_key.clone();
                    let on_arch = actions.on_archive_item.clone();
                    let sub_label = match primary_col {
                        Some(col) => {
                            let sub_scope = format!("sub-{}-{}", sub_row.id, col.id);
                            live_cell(row_cell(sub_row, col), col, &sub_scope, fixtures, cx)
                        }
                        None => div().child(sub_row.id.clone()),
                    };
                    sub_section = sub_section.child(
                        h_flex()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .px_2()
                            .py_1()
                            .rounded_sm()
                            .bg(theme.secondary.opacity(0.35))
                            .when(sub_archived, |r| r.opacity(0.55))
                            .child(div().flex_1().min_w_0().text_xs().child(sub_label))
                            .when(!sub_archived && actions.on_archive_item.is_some(), |r| {
                                r.child(
                                    Button::new(SharedString::from(format!(
                                        "list-det-subtask-arch-{sub_ix}"
                                    )))
                                    .debug_selector(move || {
                                        format!("list-det-subtask-arch-{sub_ix}")
                                    })
                                    .ghost()
                                    .with_size(Size::XSmall)
                                    .icon(IconName::Archive)
                                    .tooltip("Archive subtask")
                                    .on_click(
                                        move |_, window, cx| {
                                            let rid = sub_id.clone();
                                            mutate_panel(
                                                &key_sub,
                                                |s| {
                                                    s.archived_rows.insert(rid.clone());
                                                },
                                                window,
                                                cx,
                                            );
                                            if let Some(cb) = &on_arch {
                                                cb(sub_id.clone(), window, cx);
                                            }
                                        },
                                    ),
                                )
                            }),
                    );
                }
                panel = panel.child(sub_section);
            }
            panel = panel.child(render_record_comments_section(
                &list_key,
                &rec.id,
                state,
                fixtures,
                actions.on_open_in_threads.as_ref(),
                actions.on_post_comment.as_ref(),
                actions.on_update_cell.is_none(),
                cx,
            ));
            panel
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::VisualTestContext;
    use gpui_kit::component::WindowExt as _;
    use gpui_kit::gpui::{self, Context, IntoElement, Modifiers, Render};
    use slackless_core::api::SlackListChoice;
    use slackless_core::types::{Profile, User};
    use std::cell::RefCell;

    struct DetailTestHost {
        data: SlackListData,
        fixtures: std::sync::Arc<Fixtures>,
        updates: Rc<RefCell<Vec<(String, ListCellInput)>>>,
        deleted: Rc<RefCell<Vec<String>>>,
    }

    impl Render for DetailTestHost {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let updates = self.updates.clone();
            let deleted = self.deleted.clone();
            let loaded = Ok(self.data.clone());
            live_list_view(
                Some(&loaded),
                &self.fixtures,
                "",
                None,
                None,
                ListActions {
                    on_update_cell: Some(Rc::new(move |rid, input, _, _| {
                        updates.borrow_mut().push((rid, input));
                    })),
                    on_delete_item: Some(Rc::new(move |rid, _, _| {
                        deleted.borrow_mut().push(rid);
                    })),
                    ..Default::default()
                },
                cx,
            )
        }
    }

    #[gpui::test]
    fn invalid_typed_cell_values_keep_editor_open_with_inline_error(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
            clear_ui_store(cx);
        });

        let data = SlackListData {
            file_id: "F0VAL".into(),
            title: "Validation List".into(),
            description: String::new(),
            columns: vec![
                SlackListColumn {
                    id: "C_TITLE".into(),
                    key: "title".into(),
                    name: "Item".into(),
                    kind: "text".into(),
                    is_primary: true,
                    choices: Vec::new(),
                },
                SlackListColumn {
                    id: "C_NUM".into(),
                    key: "points".into(),
                    name: "Points".into(),
                    kind: "number".into(),
                    is_primary: false,
                    choices: Vec::new(),
                },
                SlackListColumn {
                    id: "C_DUE".into(),
                    key: "due".into(),
                    name: "Due".into(),
                    kind: "date".into(),
                    is_primary: false,
                    choices: Vec::new(),
                },
                SlackListColumn {
                    id: "C_LINK".into(),
                    key: "spec".into(),
                    name: "Spec".into(),
                    kind: "link".into(),
                    is_primary: false,
                    choices: Vec::new(),
                },
            ],
            rows: vec![SlackListRow {
                id: "R1".into(),
                cells: HashMap::from([(
                    "C_TITLE".into(),
                    SlackListCellValue::Text("Validate me".into()),
                )]),
            }],
        };

        let updates: Rc<RefCell<Vec<(String, ListCellInput)>>> = Rc::new(RefCell::new(Vec::new()));
        let deleted: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
        let updates_in = updates.clone();
        let deleted_in = deleted.clone();
        let data_in = data.clone();
        let fixtures = std::sync::Arc::new(crate::fixtures::load());

        let win = cx.open_window(
            gpui::size(gpui::px(1200.), gpui::px(900.)),
            move |window, cx| {
                let host = cx.new(|_| DetailTestHost {
                    data: data_in,
                    fixtures,
                    updates: updates_in,
                    deleted: deleted_in,
                });
                gpui_kit::base::Root::new(host, window, cx)
            },
        );
        let mut vcx = VisualTestContext::from_window(win.into(), cx);
        vcx.update(|window, cx| {
            window.activate_window();
            select_list_record("F0VAL", "R1", &data, cx);
            let _ = window.draw(cx);
        });

        // Invalid number "abc", invalid date "not-a-date", invalid link "javascript:alert(1)"
        // must each keep the editor open, render an inline error, and emit 0 updates.
        for (col_ix, bad_val) in [
            (1usize, "abc"),
            (2usize, "not-a-date"),
            (3usize, "javascript:alert(1)"),
        ] {
            let edit_sel: &'static str =
                Box::leak(format!("list-det-edit-{col_ix}").into_boxed_str());
            let edit_pt = vcx
                .debug_bounds(edit_sel)
                .expect("editable cell trigger")
                .center();
            vcx.simulate_click(edit_pt, Modifiers::default());
            vcx.run_until_parked();
            vcx.update(|window, cx| {
                let _ = window.draw(cx);
                let ed = panel_state("F0VAL", cx)
                    .editing_cell
                    .expect("cell editor must be open");
                assert!(
                    ed.input.is_focused(window, cx),
                    "single-line cell editor {col_ix} must focus immediately on open"
                );
            });
            vcx.simulate_input(bad_val);
            vcx.simulate_keystrokes("enter");
            vcx.run_until_parked();
            vcx.update(|window, cx| {
                let _ = window.draw(cx);
                let ed = panel_state("F0VAL", cx)
                    .editing_cell
                    .expect("invalid input must keep editor open");
                assert!(
                    ed.error.is_some(),
                    "invalid input {bad_val:?} must display inline validation error"
                );
            });
            let err_sel: &'static str =
                Box::leak(format!("list-det-err-{col_ix}").into_boxed_str());
            assert!(
                vcx.debug_bounds(err_sel).is_some(),
                "inline error banner must render for col {col_ix}"
            );
            assert!(
                updates.borrow().is_empty(),
                "invalid input {bad_val:?} must NOT emit on_update_cell"
            );
            // Escape cancels the editor so we can test the next column.
            vcx.simulate_keystrokes("escape");
            vcx.run_until_parked();
            vcx.update(|window, cx| {
                let _ = window.draw(cx);
                assert!(panel_state("F0VAL", cx).editing_cell.is_none());
            });
        }

        // Valid number submits cleanly via Enter without newlines.
        let edit_num = vcx
            .debug_bounds("list-det-edit-1")
            .expect("list-det-edit-1")
            .center();
        vcx.simulate_click(edit_num, Modifiers::default());
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        vcx.simulate_input("42.5");
        vcx.simulate_keystrokes("enter");
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            assert!(panel_state("F0VAL", cx).editing_cell.is_none());
            clear_ui_store(cx);
        });
        assert_eq!(updates.borrow().len(), 1);
        assert!(matches!(
            &updates.borrow()[0].1.value,
            ListCellInputValue::Number(n) if n == &[42.5]
        ));
    }

    #[gpui::test]
    fn rapid_multi_select_and_assignee_toggles_compose_via_optimistic_overlay(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
            clear_ui_store(cx);
        });

        let fixtures = std::sync::Arc::new(crate::fixtures::load());
        let mut people = fixtures
            .people()
            .filter(|u| !u.deleted && !u.is_bot)
            .map(|u| u.id.clone());
        let u0 = people.next().expect("user 0");
        let u1 = people.next().expect("user 1");
        drop(people);

        let data = SlackListData {
            file_id: "F0OPT".into(),
            title: "Optimistic List".into(),
            description: String::new(),
            columns: vec![
                SlackListColumn {
                    id: "C_TITLE".into(),
                    key: "title".into(),
                    name: "Item".into(),
                    kind: "text".into(),
                    is_primary: true,
                    choices: Vec::new(),
                },
                SlackListColumn {
                    id: "C_TAGS".into(),
                    key: "tags".into(),
                    name: "Tags".into(),
                    kind: "multi_select".into(),
                    is_primary: false,
                    choices: vec![
                        SlackListChoice {
                            value: "backend".into(),
                            label: "Backend".into(),
                            color: "blue".into(),
                        },
                        SlackListChoice {
                            value: "urgent".into(),
                            label: "Urgent".into(),
                            color: "red".into(),
                        },
                    ],
                },
                SlackListColumn {
                    id: "C_OWNERS".into(),
                    key: "assignee".into(),
                    name: "Owners".into(),
                    kind: "assignee".into(),
                    is_primary: false,
                    choices: Vec::new(),
                },
            ],
            rows: vec![SlackListRow {
                id: "R1".into(),
                cells: HashMap::from([(
                    "C_TITLE".into(),
                    SlackListCellValue::Text("Rapid edits".into()),
                )]),
            }],
        };

        let updates: Rc<RefCell<Vec<(String, ListCellInput)>>> = Rc::new(RefCell::new(Vec::new()));
        let deleted: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
        let updates_in = updates.clone();
        let deleted_in = deleted.clone();
        let data_in = data.clone();

        let win = cx.open_window(
            gpui::size(gpui::px(1200.), gpui::px(900.)),
            move |window, cx| {
                let host = cx.new(|_| DetailTestHost {
                    data: data_in,
                    fixtures,
                    updates: updates_in,
                    deleted: deleted_in,
                });
                gpui_kit::base::Root::new(host, window, cx)
            },
        );
        let mut vcx = VisualTestContext::from_window(win.into(), cx);
        vcx.update(|window, cx| {
            window.activate_window();
            select_list_record("F0OPT", "R1", &data, cx);
            let _ = window.draw(cx);
        });

        // 1. Rapid 2-option multi_select toggles WITHOUT server reload updating `host.data`.
        let sel_pt = vcx
            .debug_bounds("list-det-sel-1")
            .expect("multi_select dropdown")
            .center();
        vcx.simulate_click(sel_pt, Modifiers::default());
        vcx.simulate_keystrokes("down enter");
        vcx.run_until_parked();
        vcx.simulate_keystrokes("escape");
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        let sel_pt2 = vcx
            .debug_bounds("list-det-sel-1")
            .expect("multi_select dropdown 2nd open")
            .center();
        vcx.simulate_click(sel_pt2, Modifiers::default());
        vcx.simulate_keystrokes("down down enter");
        vcx.run_until_parked();
        vcx.simulate_keystrokes("escape");
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        {
            let log = updates.borrow();
            assert_eq!(log.len(), 2);
            assert!(matches!(
                &log[0].1.value,
                ListCellInputValue::Select(opts) if opts == &["backend"]
            ));
            assert!(
                matches!(
                    &log[1].1.value,
                    ListCellInputValue::Select(opts) if opts == &["backend", "urgent"]
                ),
                "second rapid multi_select toggle must compose with first via optimistic overlay; got {:?}",
                log[1].1.value
            );
        }

        // 2. Rapid 2-user assignee toggles WITHOUT server reload updating `host.data`.
        let usr_btn = vcx
            .debug_bounds("list-det-usr-2")
            .expect("assignee picker button")
            .center();
        vcx.simulate_click(usr_btn, Modifiers::default());
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        let opt0 = vcx
            .debug_bounds("list-det-usr-opt-2-0")
            .expect("first assignee option")
            .center();
        let opt1 = vcx
            .debug_bounds("list-det-usr-opt-2-1")
            .expect("second assignee option")
            .center();
        vcx.simulate_click(opt0, Modifiers::default());
        vcx.simulate_click(opt1, Modifiers::default());
        vcx.run_until_parked();
        {
            let log = updates.borrow();
            assert_eq!(log.len(), 4);
            assert!(matches!(
                &log[2].1.value,
                ListCellInputValue::Users(ids) if ids == std::slice::from_ref(&u0)
            ));
            assert!(
                matches!(
                    &log[3].1.value,
                    ListCellInputValue::Users(ids) if ids == &[u0.clone(), u1.clone()]
                ),
                "second rapid assignee toggle must compose both users via optimistic overlay; got {:?}",
                log[3].1.value
            );
        }

        // 3. Reconciling with server data matching the optimistic state clears pending entries.
        let mut reloaded = data;
        reloaded.rows[0].cells.insert(
            "C_TAGS".into(),
            SlackListCellValue::Select(vec!["backend".into(), "urgent".into()]),
        );
        reloaded.rows[0]
            .cells
            .insert("C_OWNERS".into(), SlackListCellValue::Users(vec![u0, u1]));
        vcx.update(|_, cx| {
            reconcile_list_loaded("F0OPT", &reloaded, cx);
            assert!(
                cx.global::<ListUiStore>().pending_cells.is_empty(),
                "confirmed pending cell overlays must be cleared on server reload"
            );
            clear_ui_store(cx);
        });
    }

    #[gpui::test]
    fn delete_item_opens_confirmation_dialog_instead_of_deleting_immediately(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
            clear_ui_store(cx);
        });

        let data = SlackListData {
            file_id: "F0DEL".into(),
            title: "Delete Guard".into(),
            description: String::new(),
            columns: vec![SlackListColumn {
                id: "C_TITLE".into(),
                key: "title".into(),
                name: "Item".into(),
                kind: "text".into(),
                is_primary: true,
                choices: Vec::new(),
            }],
            rows: vec![SlackListRow {
                id: "Rec01".into(),
                cells: HashMap::from([(
                    "C_TITLE".into(),
                    SlackListCellValue::Text("Important record".into()),
                )]),
            }],
        };

        let updates: Rc<RefCell<Vec<(String, ListCellInput)>>> = Rc::new(RefCell::new(Vec::new()));
        let deleted: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
        let deleted_in = deleted.clone();
        let data_in = data.clone();
        let fixtures = std::sync::Arc::new(crate::fixtures::load());

        let win = cx.open_window(
            gpui::size(gpui::px(1200.), gpui::px(900.)),
            move |window, cx| {
                let host = cx.new(|_| DetailTestHost {
                    data: data_in,
                    fixtures,
                    updates,
                    deleted: deleted_in,
                });
                gpui_kit::base::Root::new(host, window, cx)
            },
        );
        let mut vcx = VisualTestContext::from_window(win.into(), cx);
        vcx.update(|window, cx| {
            window.activate_window();
            select_list_record("F0DEL", "Rec01", &data, cx);
            let _ = window.draw(cx);
        });

        // 1. Clicking Delete opens confirmation dialog and does NOT delete yet.
        let del_pt = vcx
            .debug_bounds("list-live-detail-delete")
            .expect("list-live-detail-delete")
            .center();
        vcx.simulate_click(del_pt, Modifiers::default());
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            assert!(
                window.has_active_dialog(cx),
                "clicking Delete must open a confirmation dialog"
            );
            assert_eq!(
                panel_state("F0DEL", cx).selected_record_id.as_deref(),
                Some("Rec01"),
                "detail drawer must remain open while confirmation dialog is shown"
            );
        });
        assert!(
            deleted.borrow().is_empty(),
            "single click on Delete must not permanently delete immediately"
        );

        // 2. Escape dismisses confirmation without deleting.
        vcx.simulate_keystrokes("escape");
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            assert!(!window.has_active_dialog(cx));
        });
        assert!(deleted.borrow().is_empty());

        // 3. Re-clicking Delete and confirming via Enter deletes the item and closes drawer.
        let del_pt2 = vcx
            .debug_bounds("list-live-detail-delete")
            .expect("list-live-detail-delete")
            .center();
        vcx.simulate_click(del_pt2, Modifiers::default());
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            assert!(window.has_active_dialog(cx));
        });
        vcx.simulate_keystrokes("enter");
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            assert!(!window.has_active_dialog(cx));
            assert!(panel_state("F0DEL", cx).selected_record_id.is_none());
            clear_ui_store(cx);
        });
        assert_eq!(deleted.borrow().as_slice(), ["Rec01"]);
    }

    #[gpui::test]
    fn assignee_search_finds_and_assigns_user_past_index_40(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
            clear_ui_store(cx);
        });

        let mut fixtures = crate::fixtures::load();
        let users: Vec<User> = (0..55)
            .map(|i| User {
                id: UserId::from(format!("U{i:03}")),
                name: format!("colleague_{i:02}"),
                real_name: Some(format!("Colleague {i:02}")),
                profile: Profile {
                    display_name: Some(format!("Zara {i:02}")),
                    real_name: Some(format!("Colleague {i:02}")),
                    ..Default::default()
                },
                ..Default::default()
            })
            .collect();
        fixtures.replace_users(users);
        let fixtures = std::sync::Arc::new(fixtures);

        let data = SlackListData {
            file_id: "F0BIG".into(),
            title: "Big Team".into(),
            description: String::new(),
            columns: vec![
                SlackListColumn {
                    id: "C_TITLE".into(),
                    key: "title".into(),
                    name: "Item".into(),
                    kind: "text".into(),
                    is_primary: true,
                    choices: Vec::new(),
                },
                SlackListColumn {
                    id: "C_OWNER".into(),
                    key: "assignee".into(),
                    name: "Owner".into(),
                    kind: "user".into(),
                    is_primary: false,
                    choices: Vec::new(),
                },
            ],
            rows: vec![SlackListRow {
                id: "R1".into(),
                cells: HashMap::from([(
                    "C_TITLE".into(),
                    SlackListCellValue::Text("Find teammate #47".into()),
                )]),
            }],
        };

        let updates: Rc<RefCell<Vec<(String, ListCellInput)>>> = Rc::new(RefCell::new(Vec::new()));
        let deleted: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
        let updates_in = updates.clone();
        let data_in = data.clone();

        let win = cx.open_window(
            gpui::size(gpui::px(1200.), gpui::px(900.)),
            move |window, cx| {
                let host = cx.new(|_| DetailTestHost {
                    data: data_in,
                    fixtures,
                    updates: updates_in,
                    deleted,
                });
                gpui_kit::base::Root::new(host, window, cx)
            },
        );
        let mut vcx = VisualTestContext::from_window(win.into(), cx);
        vcx.update(|window, cx| {
            window.activate_window();
            select_list_record("F0BIG", "R1", &data, cx);
            let _ = window.draw(cx);
        });

        let usr_pt = vcx
            .debug_bounds("list-det-usr-1")
            .expect("list-det-usr-1")
            .center();
        vcx.simulate_click(usr_pt, Modifiers::default());
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            let picker = panel_state("F0BIG", cx)
                .assignee_picker
                .expect("assignee picker must open");
            assert!(
                picker.filter.read(cx).focus_handle(cx).is_focused(window),
                "assignee picker search input must be focused immediately on open"
            );
        });

        // Search for colleague #47 (past index 40) and press Enter to assign.
        vcx.simulate_input("Zara 47");
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        assert!(
            vcx.debug_bounds("list-det-usr-opt-1-0").is_some(),
            "matching user past index 40 must appear in filtered picker"
        );
        vcx.simulate_keystrokes("enter");
        vcx.run_until_parked();
        vcx.update(|_, cx| clear_ui_store(cx));

        let log = updates.borrow();
        assert_eq!(log.len(), 1);
        assert!(
            matches!(
                &log[0].1.value,
                ListCellInputValue::Users(ids) if ids == &[UserId::from("U047")]
            ),
            "assignee search must find and assign user U047 beyond index 40; got {:?}",
            log[0].1.value
        );
    }

    #[test]
    fn rating_cell_editor_prefills_star_string_as_numeric_count() {
        assert_eq!(
            cell_editor_initial_value("rating", Some(&SlackListCellValue::Text("★★★".into()))),
            "3"
        );
        assert_eq!(
            cell_editor_initial_value("rating", Some(&SlackListCellValue::Text("★".into()))),
            "1"
        );
        assert_eq!(
            cell_editor_initial_value("rating", Some(&SlackListCellValue::Text(String::new()))),
            ""
        );
        assert_eq!(
            cell_editor_initial_value("rating", Some(&SlackListCellValue::Number("4".into()))),
            "4"
        );
        assert_eq!(
            cell_editor_initial_value("text", Some(&SlackListCellValue::Text("★★★".into()))),
            "★★★"
        );
    }

    #[gpui::test]
    fn rating_star_cell_opens_prefilled_numeric_and_saves_cleanly(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
            clear_ui_store(cx);
        });

        let data = SlackListData {
            file_id: "F0RATE".into(),
            title: "Ratings".into(),
            description: String::new(),
            columns: vec![
                SlackListColumn {
                    id: "C_TITLE".into(),
                    key: "title".into(),
                    name: "Item".into(),
                    kind: "text".into(),
                    is_primary: true,
                    choices: Vec::new(),
                },
                SlackListColumn {
                    id: "C_RATE".into(),
                    key: "rating".into(),
                    name: "Rating".into(),
                    kind: "rating".into(),
                    is_primary: false,
                    choices: Vec::new(),
                },
            ],
            rows: vec![SlackListRow {
                id: "R1".into(),
                cells: HashMap::from([
                    (
                        "C_TITLE".into(),
                        SlackListCellValue::Text("Score me".into()),
                    ),
                    ("C_RATE".into(), SlackListCellValue::Text("★★★".into())),
                ]),
            }],
        };

        let updates: Rc<RefCell<Vec<(String, ListCellInput)>>> = Rc::new(RefCell::new(Vec::new()));
        let deleted: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
        let updates_in = updates.clone();
        let data_in = data.clone();
        let fixtures = std::sync::Arc::new(crate::fixtures::load());

        let win = cx.open_window(
            gpui::size(gpui::px(1200.), gpui::px(900.)),
            move |window, cx| {
                let host = cx.new(|_| DetailTestHost {
                    data: data_in,
                    fixtures,
                    updates: updates_in,
                    deleted,
                });
                gpui_kit::base::Root::new(host, window, cx)
            },
        );
        let mut vcx = VisualTestContext::from_window(win.into(), cx);
        vcx.update(|window, cx| {
            window.activate_window();
            select_list_record("F0RATE", "R1", &data, cx);
            let _ = window.draw(cx);
        });

        let edit_pt = vcx
            .debug_bounds("list-det-edit-1")
            .expect("list-det-edit-1")
            .center();
        vcx.simulate_click(edit_pt, Modifiers::default());
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            let ed = panel_state("F0RATE", cx)
                .editing_cell
                .expect("rating editor must open");
            assert_eq!(
                ed.input.value(cx),
                "3",
                "rating editor must prefill star string as numeric count"
            );
        });

        vcx.simulate_keystrokes("enter");
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            assert!(
                panel_state("F0RATE", cx).editing_cell.is_none(),
                "saving prefilled rating must succeed without validation error"
            );
            clear_ui_store(cx);
        });

        let log = updates.borrow();
        assert_eq!(log.len(), 1);
        assert!(
            matches!(&log[0].1.value, ListCellInputValue::Number(nums) if nums == &[3.0]),
            "saving prefilled rating must emit Number([3.0]); got {:?}",
            log[0].1.value
        );
    }
}
