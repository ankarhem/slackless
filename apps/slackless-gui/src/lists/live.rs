//! Live Slack List view: loading/error states, Table and Board layouts, and row grouping.

use gpui_kit::gpui::{AnyElement, canvas, list};

use super::*;

/// Native live editable Slack Lists view (`F-COLLAB-226..229`, `F-COLLAB-234..239`, `F-COLLAB-248`).
pub fn live_list_view(
    loaded: Option<&Result<SlackListData, String>>,
    fixtures: &Fixtures,
    query: &str,
    search: Option<&Entity<TextareaState>>,
    sort: Option<(usize, bool)>,
    actions: ListActions,
    cx: &App,
) -> Stateful<Div> {
    let theme = cx.theme();
    let open_browser = actions.open_browser.clone();
    match loaded {
        None => v_flex()
            .id("list-loading")
            .size_full()
            .items_center()
            .justify_center()
            .gap_3()
            .text_sm()
            .text_color(theme.muted_foreground)
            .child("Loading list…")
            .when_some(open_browser, |col, open| {
                col.child(
                    Button::new("list-loading-browser")
                        .outline()
                        .with_size(Size::Small)
                        .icon(IconName::ExternalLink)
                        .label("Open in browser")
                        .on_click(move |_, window, cx| open(window, cx)),
                )
            }),
        Some(Err(err)) => v_flex()
            .id("list-error")
            .size_full()
            .items_center()
            .justify_center()
            .gap_3()
            .px_8()
            .text_sm()
            .child(
                div()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child("Could not load list"),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(err.clone()),
            )
            .when_some(open_browser, |col, open| {
                col.child(
                    Button::new("list-err-browser")
                        .outline()
                        .with_size(Size::Small)
                        .icon(IconName::ExternalLink)
                        .label("Open in browser")
                        .on_click(move |_, window, cx| open(window, cx)),
                )
            }),
        Some(Ok(data)) => render_live_list(data, fixtures, query, search, sort, actions, cx),
    }
}

/// Group live list row indices into named lanes by the first `select` / `multi_select` column
/// (or a single `"All items"` lane when no select column exists) for Board layout (`F-COLLAB-235`, `F-COLLAB-237`).
pub(crate) fn group_live_rows(
    data: &SlackListData,
    visible_indices: &[usize],
) -> Vec<(String, String, Vec<usize>)> {
    let Some(group_col) = data
        .columns
        .iter()
        .find(|c| matches!(c.kind.as_str(), "select" | "multi_select"))
    else {
        return vec![(
            "All items".to_owned(),
            "gray".to_owned(),
            visible_indices.to_vec(),
        )];
    };
    let mut lanes: Vec<(String, String, String, Vec<usize>)> = group_col
        .choices
        .iter()
        .map(|c| {
            (
                c.value.clone(),
                c.label.clone(),
                c.color.clone(),
                Vec::new(),
            )
        })
        .collect();
    let mut uncategorized = Vec::new();
    for &row_ix in visible_indices {
        let Some(row) = data.rows.get(row_ix) else {
            continue;
        };
        let val = row_cell(row, group_col);
        let first_opt = match val {
            Some(SlackListCellValue::Select(opts)) => opts.first().map(String::as_str),
            _ => None,
        };
        if let Some(opt) = first_opt {
            if let Some(lane) = lanes.iter_mut().find(|(v, _, _, _)| v == opt) {
                lane.3.push(row_ix);
            } else {
                lanes.push((
                    opt.to_owned(),
                    opt.to_owned(),
                    "gray".to_owned(),
                    vec![row_ix],
                ));
            }
        } else {
            uncategorized.push(row_ix);
        }
    }
    let mut out: Vec<(String, String, Vec<usize>)> = lanes
        .into_iter()
        .map(|(_, label, color, rows)| (label, color, rows))
        .collect();
    if !uncategorized.is_empty() || out.is_empty() {
        out.push(("Uncategorized".to_owned(), "gray".to_owned(), uncategorized));
    }
    out
}

fn any_list_input_focused(
    state: &ListPanelState,
    search_focus: Option<&FocusHandle>,
    window: &Window,
    cx: &App,
) -> bool {
    search_focus.is_some_and(|fh| fh.is_focused(window))
        || state
            .new_item_input
            .as_ref()
            .is_some_and(|inp| inp.read(cx).focus_handle(cx).is_focused(window))
        || state
            .editing_cell
            .as_ref()
            .is_some_and(|ed| ed.input.is_focused(window, cx))
        || state
            .comment_input
            .as_ref()
            .is_some_and(|ta| ta.read(cx).focus_handle(cx).is_focused(window))
        || state
            .assignee_picker
            .as_ref()
            .is_some_and(|p| p.filter.read(cx).focus_handle(cx).is_focused(window))
        || state
            .share_target_input
            .as_ref()
            .is_some_and(|ta| ta.read(cx).focus_handle(cx).is_focused(window))
}

struct TableRowRenderData {
    data: Rc<SlackListData>,
    raw_data: Rc<SlackListData>,
    fixtures: Rc<Fixtures>,
    visible_indices: Vec<usize>,
    visible_cols: Vec<usize>,
    primary_ix: usize,
    list_key: String,
    selected_record_id: Option<String>,
    focused_row_id: Option<String>,
    archived_rows: HashSet<String>,
    on_load_comments: Option<DeleteListItemFn>,
    on_update_cell: Option<UpdateListCellFn>,
    on_archive_item: Option<DeleteListItemFn>,
}

fn render_table_row(ix: usize, shared: &TableRowRenderData, cx: &App) -> AnyElement {
    let Some(&row_ix) = shared.visible_indices.get(ix) else {
        return div().into_any_element();
    };
    let Some(rec) = shared.data.rows.get(row_ix) else {
        return div().into_any_element();
    };
    let theme = cx.theme();
    let hover_bg = theme.secondary.opacity(0.45);
    let focused_bg = theme.accent.opacity(0.14);
    let selected_bg = theme.accent.opacity(0.28);
    let raw_rec = shared
        .raw_data
        .rows
        .get(row_ix)
        .filter(|r| r.id == rec.id)
        .or_else(|| shared.raw_data.rows.iter().find(|r| r.id == rec.id));
    let is_sel = shared.selected_record_id.as_deref() == Some(rec.id.as_str());
    let is_focused_row = shared.focused_row_id.as_deref() == Some(rec.id.as_str());
    let is_archived = is_row_archived(rec, &shared.archived_rows);
    let is_subtask = is_subtask_row(rec, &shared.data.columns);
    let key_click = shared.list_key.clone();
    let rec_id_click = rec.id.clone();
    let load_comments_row = shared.on_load_comments.clone();
    let row_el = shared.visible_cols.iter().fold(
        h_flex()
            .id(("list-live-row", row_ix))
            .debug_selector(move || format!("list-live-row-{row_ix}"))
            .w_full()
            .border_t_1()
            .border_color(theme.border)
            .text_sm()
            .cursor_pointer()
            .when(is_archived, |r| r.opacity(0.55))
            .when(is_sel, |r| r.bg(selected_bg))
            .when(!is_sel && is_focused_row, |r| r.bg(focused_bg))
            .when(!is_sel, |r| r.hover(move |h| h.bg(hover_bg)))
            .on_click(move |_, window, cx| {
                let fh = ensure_focus_handle(&key_click, cx);
                let mut opened = false;
                let rec_id = rec_id_click.clone();
                mutate_panel(
                    &key_click,
                    |s| {
                        s.focused_row_id = Some(rec_id.clone());
                        if s.selected_record_id.as_deref() == Some(rec_id.as_str()) {
                            s.selected_record_id = None;
                        } else {
                            s.selected_record_id = Some(rec_id);
                            opened = true;
                        }
                        s.editing_cell = None;
                        s.comment_input = None;
                        s.assignee_picker = None;
                    },
                    window,
                    cx,
                );
                fh.focus(window, cx);
                if opened && let Some(cb) = &load_comments_row {
                    cb(rec_id_click.clone(), window, cx);
                }
            }),
        |row, &col_ix| {
            let column = &shared.data.columns[col_ix];
            let width = live_column_width(column);
            let val = row_cell(rec, column);
            let raw_cell = raw_rec.and_then(|r| row_cell(r, column)).cloned();
            let cell_scope = format!("tbl-{}-{}", rec.id, column.id);
            let is_checkbox = matches!(
                column.kind.as_str(),
                "checkbox" | "todo_completed" | "completed"
            );
            let cell_el = if is_checkbox {
                if let Some(update_cb) = shared.on_update_cell.clone() {
                    let key_chk = shared.list_key.clone();
                    let row_id = rec.id.clone();
                    let col_id = column.id.clone();
                    div()
                        .id(SharedString::from(format!(
                            "list-live-chk-{row_ix}-{col_ix}"
                        )))
                        .debug_selector(move || format!("list-live-chk-{row_ix}-{col_ix}"))
                        .cursor_pointer()
                        .on_click(move |_, window, cx| {
                            cx.stop_propagation();
                            let live_val = effective_cell_value_in_store(
                                &key_chk,
                                &row_id,
                                &col_id,
                                raw_cell.as_ref(),
                                cx,
                            );
                            let is_checked =
                                matches!(live_val, Some(SlackListCellValue::Checkbox(true)));
                            let next_value = ListCellInputValue::Checkbox(!is_checked);
                            record_pending_cell_edit(
                                &key_chk,
                                &row_id,
                                &col_id,
                                raw_cell.as_ref(),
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
                        .child(live_cell(val, column, &cell_scope, &shared.fixtures, cx))
                        .into_any_element()
                } else {
                    live_cell(val, column, &cell_scope, &shared.fixtures, cx).into_any_element()
                }
            } else {
                live_cell(val, column, &cell_scope, &shared.fixtures, cx).into_any_element()
            };
            row.child(
                h_flex()
                    .w(px(width))
                    .flex_none()
                    .items_center()
                    .px_3()
                    .py_2()
                    .when(col_ix == shared.primary_ix && is_subtask, |c| {
                        c.pl_6().gap_1().child(
                            div()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child("\u{21B3}"),
                        )
                    })
                    .child(cell_el),
            )
        },
    );
    // Inline archive button on subtask rows (`F-COLLAB-256`), hidden on read-only lists.
    if is_subtask && !is_archived && shared.on_archive_item.is_some() {
        let key_sub = shared.list_key.clone();
        let sub_id = rec.id.clone();
        let on_arch = shared.on_archive_item.clone();
        row_el
            .child(
                div().pr_2().flex_none().child(
                    Button::new(SharedString::from(format!("list-subtask-arch-{row_ix}")))
                        .ghost()
                        .with_size(Size::XSmall)
                        .icon(IconName::Archive)
                        .tooltip("Archive subtask")
                        .on_click(move |_, window, cx| {
                            cx.stop_propagation();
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
                        }),
                ),
            )
            .into_any_element()
    } else {
        row_el.into_any_element()
    }
}

struct BoardCardRenderShared {
    data: Rc<SlackListData>,
    fixtures: Rc<Fixtures>,
    visible_cols: Vec<usize>,
    primary_ix: usize,
    group_col_ix: Option<usize>,
    list_key: String,
    selected_record_id: Option<String>,
    focused_row_id: Option<String>,
    on_load_comments: Option<DeleteListItemFn>,
}

fn render_board_card(
    ix: usize,
    lane_rows: &[usize],
    shared: &BoardCardRenderShared,
    cx: &App,
) -> AnyElement {
    let Some(&row_ix) = lane_rows.get(ix) else {
        return div().into_any_element();
    };
    let Some(rec) = shared.data.rows.get(row_ix) else {
        return div().into_any_element();
    };
    let Some(primary_col) = shared.data.columns.get(shared.primary_ix) else {
        return div().into_any_element();
    };
    let theme = cx.theme();
    let card_hover = theme.secondary.opacity(0.6);
    let ring = theme.ring;
    let is_sel = shared.selected_record_id.as_deref() == Some(rec.id.as_str());
    let is_focused = shared.focused_row_id.as_deref() == Some(rec.id.as_str());
    let key_click = shared.list_key.clone();
    let rec_id_card = rec.id.clone();
    let load_comments_card = shared.on_load_comments.clone();
    let primary_scope = format!("brd-{}-{}", rec.id, primary_col.id);
    let mut card = v_flex()
        .id(("list-live-card", row_ix))
        .debug_selector(move || format!("list-live-card-{row_ix}"))
        .w_full()
        .gap_1p5()
        .p_2p5()
        .rounded_md()
        .border_1()
        .border_color(if is_sel {
            ring
        } else if is_focused {
            ring.opacity(0.6)
        } else {
            theme.border
        })
        .bg(theme.background)
        .cursor_pointer()
        .hover(move |c| c.bg(card_hover))
        .on_click(move |_, window, cx| {
            let fh = ensure_focus_handle(&key_click, cx);
            let mut opened = false;
            let rec_id = rec_id_card.clone();
            mutate_panel(
                &key_click,
                |s| {
                    s.focused_row_id = Some(rec_id.clone());
                    if s.selected_record_id.as_deref() == Some(rec_id.as_str()) {
                        s.selected_record_id = None;
                    } else {
                        s.selected_record_id = Some(rec_id);
                        opened = true;
                    }
                    s.editing_cell = None;
                    s.comment_input = None;
                    s.assignee_picker = None;
                },
                window,
                cx,
            );
            fh.focus(window, cx);
            if opened && let Some(cb) = &load_comments_card {
                cb(rec_id_card.clone(), window, cx);
            }
        })
        .child(
            div()
                .text_sm()
                .font_weight(FontWeight::SEMIBOLD)
                .child(live_cell(
                    row_cell(rec, primary_col),
                    primary_col,
                    &primary_scope,
                    &shared.fixtures,
                    cx,
                )),
        );
    for &col_ix in &shared.visible_cols {
        if col_ix == shared.primary_ix || Some(col_ix) == shared.group_col_ix {
            continue;
        }
        let col = &shared.data.columns[col_ix];
        let val = row_cell(rec, col);
        if matches!(val, None | Some(SlackListCellValue::Empty)) {
            continue;
        }
        let cell_scope = format!("brd-{}-{}", rec.id, col.id);
        card = card.child(
            h_flex()
                .items_center()
                .justify_between()
                .gap_2()
                .text_xs()
                .child(
                    div()
                        .flex_none()
                        .text_color(theme.muted_foreground)
                        .child(col.name.clone()),
                )
                .child(live_cell(val, col, &cell_scope, &shared.fixtures, cx)),
        );
    }
    div()
        .w_full()
        .when(ix + 1 < lane_rows.len(), |d| d.pb_2())
        .child(card)
        .into_any_element()
}

pub(super) fn render_live_list(
    data: &SlackListData,
    fixtures: &Fixtures,
    query: &str,
    search: Option<&Entity<TextareaState>>,
    sort: Option<(usize, bool)>,
    actions: ListActions,
    cx: &App,
) -> Stateful<Div> {
    let theme = cx.theme();
    let raw_data = data;
    let (effective_rc, raw_rc) = match overlay_list_data(raw_data, cx) {
        Cow::Borrowed(_) => {
            let shared = Rc::new(raw_data.clone());
            (Rc::clone(&shared), shared)
        }
        Cow::Owned(overlaid) => (Rc::new(overlaid), Rc::new(raw_data.clone())),
    };
    let data: &SlackListData = &effective_rc;
    let list_key = data.file_id.clone();
    let (state, panel_stored) = panel_state_with_stored(&list_key, cx);
    let visible_indices: Vec<usize> = filter_archived_rows(
        filter_and_sort_rows(data, fixtures, query, sort),
        data,
        &state.archived_rows,
        state.show_archived,
    );
    let visible_count = visible_indices.len();
    let visible_row_ids: Vec<String> = visible_indices
        .iter()
        .map(|&ix| data.rows[ix].id.clone())
        .collect();
    let completed_to_archive = completed_row_ids(data, &state.archived_rows);
    let archived_count = data
        .rows
        .iter()
        .filter(|r| is_row_archived(r, &state.archived_rows))
        .count();
    let on_sort = actions.on_sort.clone();

    let primary_ix = data.columns.iter().position(|c| c.is_primary).unwrap_or(0);
    let visible_cols: Vec<usize> = data
        .columns
        .iter()
        .enumerate()
        .filter(|(ix, col)| *ix == primary_ix || !state.hidden_cols.contains(&col.id))
        .map(|(ix, _)| ix)
        .collect();
    let toggleable_cols: Vec<(String, String)> = data
        .columns
        .iter()
        .enumerate()
        .filter(|(ix, _)| *ix != primary_ix)
        .map(|(_, c)| (c.id.clone(), c.name.clone()))
        .collect();

    let header_row = visible_cols.iter().fold(
        h_flex()
            .flex_none()
            .w_full()
            .bg(theme.muted)
            .text_xs()
            .font_weight(FontWeight::SEMIBOLD),
        |row, &ix| {
            let column = &data.columns[ix];
            let width = live_column_width(column);
            let active_sort = sort.filter(|(c, _)| *c == ix).map(|(_, asc)| asc);
            let on_sort_cb = on_sort.clone();
            let hover = theme.accent;
            let cell = h_flex()
                .id(("list-col-hdr", ix))
                .debug_selector(move || format!("list-col-hdr-{ix}"))
                .w(px(width))
                .flex_none()
                .items_center()
                .gap_1p5()
                .px_3()
                .py_2()
                .text_color(theme.muted_foreground)
                .when(on_sort_cb.is_some(), |el| {
                    el.cursor_pointer().hover(move |h| h.bg(hover))
                })
                .when_some(on_sort_cb, |el, cb| {
                    el.on_click(move |_, window, cx| cb(ix, window, cx))
                })
                .child(
                    Icon::new(live_column_icon(&column.kind))
                        .text_color(theme.muted_foreground)
                        .size(px(14.)),
                )
                .child(div().truncate().child(column.name.clone()))
                .when_some(active_sort, |el, asc| {
                    el.child(div().text_xs().text_color(theme.foreground).child(if asc {
                        "\u{2191}"
                    } else {
                        "\u{2193}"
                    }))
                });
            row.child(cell)
        },
    );

    let has_archivable_subtask = actions.on_archive_item.is_some()
        && visible_indices.iter().any(|&row_ix| {
            let rec = &data.rows[row_ix];
            !is_row_archived(rec, &state.archived_rows) && is_subtask_row(rec, &data.columns)
        });
    let table_width: f32 = visible_cols
        .iter()
        .map(|&ix| live_column_width(&data.columns[ix]))
        .sum::<f32>()
        + if has_archivable_subtask { 36. } else { 0. };

    let mut board_row_lanes: HashMap<String, (String, usize)> = HashMap::new();
    let body: AnyElement = if data.columns.is_empty() {
        div()
            .py_8()
            .text_sm()
            .text_color(theme.muted_foreground)
            .child("This list has no columns.")
            .into_any_element()
    } else if state.layout == ListLayout::Board {
        let lanes = group_live_rows(data, &visible_indices);
        let group_col_ix = data
            .columns
            .iter()
            .position(|c| matches!(c.kind.as_str(), "select" | "multi_select"));
        let board_shared = Rc::new(BoardCardRenderShared {
            data: Rc::clone(&effective_rc),
            fixtures: Rc::new(fixtures.with_counts(HashMap::new())),
            visible_cols,
            primary_ix,
            group_col_ix,
            list_key: list_key.clone(),
            selected_record_id: state.selected_record_id.clone(),
            focused_row_id: state.focused_row_id.clone(),
            on_load_comments: actions.on_load_comments.clone(),
        });
        let mut active_lane_keys = HashSet::with_capacity(lanes.len());
        let lane_els: Vec<Div> = lanes
            .into_iter()
            .enumerate()
            .map(|(lane_ix, (lane_label, color_name, lane_rows))| {
                let lane_key = format!("{lane_ix}:{lane_label}");
                active_lane_keys.insert(lane_key.clone());
                let lane_row_ids: Vec<String> = lane_rows
                    .iter()
                    .enumerate()
                    .map(|(card_ix, &row_ix)| {
                        let id = data.rows[row_ix].id.clone();
                        board_row_lanes.insert(id.clone(), (lane_key.clone(), card_ix));
                        id
                    })
                    .collect();
                let lane_list_state = state.board_lanes.sync_lane(
                    &lane_key,
                    &lane_row_ids,
                    query,
                    sort,
                    state.show_archived,
                );
                let lane_count = lane_rows.len();
                let color = slack_choice_color(&color_name, cx);
                let lane_rows_rc = Rc::new(lane_rows);
                let card_shared = Rc::clone(&board_shared);
                v_flex()
                    .w(px(260.))
                    .flex_none()
                    .h_full()
                    .min_h_0()
                    .gap_2()
                    .p_2p5()
                    .rounded_lg()
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.muted.opacity(0.6))
                    .child(
                        h_flex()
                            .flex_none()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .px_2()
                                    .py_0p5()
                                    .rounded_md()
                                    .text_xs()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .bg(color.opacity(0.18))
                                    .text_color(color)
                                    .child(lane_label),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(lane_count.to_string()),
                            ),
                    )
                    .when(lane_count > 0, |col| {
                        col.child(
                            list(lane_list_state, move |ix, _window, cx| {
                                render_board_card(ix, &lane_rows_rc, &card_shared, cx)
                            })
                            .flex_1()
                            .min_h_0()
                            .w_full(),
                        )
                    })
            })
            .collect();
        state.board_lanes.retain_lanes(&active_lane_keys);
        if let Some(rec_id) = state.pending_reveal_record.borrow_mut().take()
            && let Some((lane_key, card_ix)) = board_row_lanes.get(&rec_id)
        {
            state.board_lanes.reveal(lane_key, *card_ix);
        }
        h_flex()
            .id(SharedString::from(format!("list-board-scroll-{list_key}")))
            .debug_selector(|| "list-board-view".to_owned())
            .flex_1()
            .min_h_0()
            .min_w_0()
            .w_full()
            .overflow_hidden()
            .overflow_x_scroll()
            .restrict_scroll_to_axis()
            .items_stretch()
            .gap_3()
            .children(lane_els)
            .into_any_element()
    } else if visible_indices.is_empty() {
        state.table_list.sync(&[], query, sort, state.show_archived);
        h_flex()
            .id(SharedString::from(format!("list-scroll-{list_key}")))
            .flex_1()
            .min_h_0()
            .w_full()
            .rounded_md()
            .border_1()
            .border_color(theme.border)
            .overflow_hidden()
            .overflow_x_scroll()
            .restrict_scroll_to_axis()
            .child(
                v_flex()
                    .min_w(px(table_width))
                    .flex_1()
                    .h_full()
                    .child(header_row)
                    .child(
                        div()
                            .px_4()
                            .py_6()
                            .text_sm()
                            .text_color(theme.muted_foreground)
                            .child(if query.trim().is_empty() {
                                "This list has no items yet."
                            } else {
                                "No matching items."
                            }),
                    ),
            )
            .into_any_element()
    } else {
        state
            .table_list
            .sync(&visible_row_ids, query, sort, state.show_archived);
        if let Some(rec_id) = state.pending_reveal_record.borrow_mut().take()
            && let Some(ix) = state.table_list.index_of(&rec_id)
        {
            reveal_list_item(&state.table_list.list_state, ix);
        }
        let table_list_state = state.table_list.list_state.clone();
        let row_render = Rc::new(TableRowRenderData {
            data: Rc::clone(&effective_rc),
            raw_data: Rc::clone(&raw_rc),
            fixtures: Rc::new(fixtures.with_counts(HashMap::new())),
            visible_indices,
            visible_cols,
            primary_ix,
            list_key: list_key.clone(),
            selected_record_id: state.selected_record_id.clone(),
            focused_row_id: state.focused_row_id.clone(),
            archived_rows: state.archived_rows.clone(),
            on_load_comments: actions.on_load_comments.clone(),
            on_update_cell: actions.on_update_cell.clone(),
            on_archive_item: actions.on_archive_item.clone(),
        });
        h_flex()
            .id(SharedString::from(format!("list-scroll-{list_key}")))
            .flex_1()
            .min_h_0()
            .w_full()
            .rounded_md()
            .border_1()
            .border_color(theme.border)
            .overflow_hidden()
            .overflow_x_scroll()
            .restrict_scroll_to_axis()
            .child(
                v_flex()
                    .min_w(px(table_width))
                    .flex_1()
                    .h_full()
                    .child(header_row)
                    .child(
                        list(table_list_state, move |ix, _window, cx| {
                            render_table_row(ix, &row_render, cx)
                        })
                        .flex_1()
                        .min_h_0()
                        .w_full(),
                    ),
            )
            .into_any_element()
    };

    let render_ctx = ListRenderCtx {
        data,
        raw_data,
        fixtures,
        list_key: &list_key,
        primary_ix,
        state: &state,
        actions: &actions,
    };
    let share_drawer = share::render_list_share_panel(
        &list_key,
        &data.title,
        data.rows.len(),
        fixtures,
        &state,
        &actions,
        cx,
    );
    let detail_drawer = if share_drawer.is_some() {
        None
    } else {
        detail::render_live_detail_drawer(&render_ctx, cx)
    };
    let add_bar = toolbar::render_live_add_bar(&render_ctx, cx);
    let find_bar = toolbar::render_live_find_bar(query, search, cx);
    let header_bar = toolbar::render_live_toolbar(
        &render_ctx,
        toolbar::ToolbarCounts {
            visible_count,
            archived_count,
            completed_to_archive: &completed_to_archive,
            toggleable_cols,
        },
        find_bar,
        cx,
    );

    let search_focus = search.map(|s| s.read(cx).focus_handle(cx));
    let key_kb = list_key.clone();
    let load_comments_kb = actions.on_load_comments.clone();
    let handle_key_down =
        move |event: &gpui_kit::gpui::KeyDownEvent, window: &mut Window, cx: &mut App| {
            if event.keystroke.modifiers.modified() {
                return;
            }
            let st = panel_state(&key_kb, cx);
            match event.keystroke.key.as_str() {
                "escape" => {
                    if st.assignee_picker.is_some() {
                        mutate_panel(&key_kb, |s| s.assignee_picker = None, window, cx);
                        focus_list_root(&key_kb, window, cx);
                        cx.stop_propagation();
                    } else if st.editing_cell.is_some() {
                        mutate_panel(&key_kb, |s| s.editing_cell = None, window, cx);
                        focus_list_root(&key_kb, window, cx);
                        cx.stop_propagation();
                    } else if st.adding {
                        mutate_panel(
                            &key_kb,
                            |s| {
                                s.adding = false;
                                s.new_item_input = None;
                            },
                            window,
                            cx,
                        );
                        focus_list_root(&key_kb, window, cx);
                        cx.stop_propagation();
                    } else if st.comment_input.is_some() {
                        mutate_panel(&key_kb, |s| s.comment_input = None, window, cx);
                        focus_list_root(&key_kb, window, cx);
                        cx.stop_propagation();
                    } else if st.share_open {
                        mutate_panel(
                            &key_kb,
                            |s| {
                                s.share_open = false;
                                s.share_item_id = None;
                            },
                            window,
                            cx,
                        );
                        focus_list_root(&key_kb, window, cx);
                        cx.stop_propagation();
                    } else if st.selected_record_id.is_some() {
                        mutate_panel(
                            &key_kb,
                            |s| {
                                s.selected_record_id = None;
                                s.editing_cell = None;
                                s.comment_input = None;
                                s.assignee_picker = None;
                            },
                            window,
                            cx,
                        );
                        cx.stop_propagation();
                    }
                }
                "down" if !any_list_input_focused(&st, search_focus.as_ref(), window, cx) => {
                    if !visible_row_ids.is_empty() {
                        let current = st
                            .focused_row_id
                            .as_deref()
                            .or(st.selected_record_id.as_deref())
                            .and_then(|id| visible_row_ids.iter().position(|r| r == id));
                        let next_ix = match current {
                            None => 0,
                            Some(i) => (i + 1).min(visible_row_ids.len() - 1),
                        };
                        let next_id = visible_row_ids[next_ix].clone();
                        let board_target = board_row_lanes.get(&next_id).cloned();
                        mutate_panel(
                            &key_kb,
                            |s| {
                                s.focused_row_id = Some(next_id);
                                match s.layout {
                                    ListLayout::Table => {
                                        reveal_list_item(&s.table_list.list_state, next_ix);
                                    }
                                    ListLayout::Board => {
                                        if let Some((lane_key, card_ix)) = &board_target {
                                            s.board_lanes.reveal(lane_key, *card_ix);
                                        }
                                    }
                                }
                            },
                            window,
                            cx,
                        );
                        cx.stop_propagation();
                    }
                }
                "up" if !any_list_input_focused(&st, search_focus.as_ref(), window, cx) => {
                    if !visible_row_ids.is_empty() {
                        let current = st
                            .focused_row_id
                            .as_deref()
                            .or(st.selected_record_id.as_deref())
                            .and_then(|id| visible_row_ids.iter().position(|r| r == id));
                        let prev_ix = match current {
                            None => visible_row_ids.len() - 1,
                            Some(i) => i.saturating_sub(1),
                        };
                        let prev_id = visible_row_ids[prev_ix].clone();
                        let board_target = board_row_lanes.get(&prev_id).cloned();
                        mutate_panel(
                            &key_kb,
                            |s| {
                                s.focused_row_id = Some(prev_id);
                                match s.layout {
                                    ListLayout::Table => {
                                        reveal_list_item(&s.table_list.list_state, prev_ix);
                                    }
                                    ListLayout::Board => {
                                        if let Some((lane_key, card_ix)) = &board_target {
                                            s.board_lanes.reveal(lane_key, *card_ix);
                                        }
                                    }
                                }
                            },
                            window,
                            cx,
                        );
                        cx.stop_propagation();
                    }
                }
                "enter" if !any_list_input_focused(&st, search_focus.as_ref(), window, cx) => {
                    let target = st
                        .focused_row_id
                        .filter(|id| visible_row_ids.contains(id))
                        .or_else(|| visible_row_ids.first().cloned());
                    if let Some(target_id) = target {
                        let tid = target_id.clone();
                        mutate_panel(
                            &key_kb,
                            |s| {
                                s.focused_row_id = Some(tid.clone());
                                s.selected_record_id = Some(tid);
                                s.editing_cell = None;
                                s.comment_input = None;
                                s.assignee_picker = None;
                            },
                            window,
                            cx,
                        );
                        if let Some(cb) = &load_comments_kb {
                            cb(target_id, window, cx);
                        }
                        cx.stop_propagation();
                    }
                }
                _ => {}
            }
        };

    let register_panel = (!panel_stored).then(|| {
        let key_reg = list_key.clone();
        let state_reg = state.clone();
        canvas(
            move |_, _, cx| {
                cx.default_global::<ListUiStore>()
                    .panels
                    .entry(key_reg)
                    .or_insert(state_reg);
            },
            |_, (), _, _| {},
        )
        .absolute()
        .size_0()
    });

    h_flex()
        .id("list-live-root")
        .debug_selector(|| "list-live-root".to_owned())
        .size_full()
        .when_some(state.focus_handle.clone(), |el, fh| el.track_focus(&fh))
        .on_key_down(handle_key_down)
        .children(register_panel)
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .h_full()
                .min_h_0()
                .px_6()
                .py_5()
                .gap_4()
                .child(header_bar.flex_none())
                .children(add_bar.map(|bar| bar.flex_none()))
                .child(body),
        )
        .children(share_drawer)
        .children(detail_drawer)
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{Context, IntoElement, Modifiers, Render};
    use gpui_kit::VisualTestContext;
    use slackless_core::api::SlackListChoice;
    use std::cell::RefCell;

    struct LiveNavHost {
        data: SlackListData,
        fixtures: Fixtures,
        updates: Rc<RefCell<Vec<(String, ListCellInput)>>>,
        loaded_comments: Rc<RefCell<Vec<String>>>,
    }

    impl Render for LiveNavHost {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let updates = self.updates.clone();
            let loaded_comments = self.loaded_comments.clone();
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
                    on_load_comments: Some(Rc::new(move |rid, _, _| {
                        loaded_comments.borrow_mut().push(rid);
                    })),
                    ..Default::default()
                },
                cx,
            )
        }
    }

    #[gpui::test]
    fn keyboard_navigation_moves_row_focus_opens_drawer_on_enter_and_closes_on_escape(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
            clear_ui_store(cx);
        });

        let data = SlackListData {
            file_id: "F0KBN".into(),
            title: "Keyboard List".into(),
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
                    id: "C_DONE".into(),
                    key: "done".into(),
                    name: "Done".into(),
                    kind: "checkbox".into(),
                    is_primary: false,
                    choices: Vec::new(),
                },
            ],
            rows: vec![
                SlackListRow {
                    id: "R1".into(),
                    cells: HashMap::from([
                        ("C_TITLE".into(), SlackListCellValue::Text("First".into())),
                        ("C_DONE".into(), SlackListCellValue::Checkbox(false)),
                    ]),
                },
                SlackListRow {
                    id: "R2".into(),
                    cells: HashMap::from([
                        ("C_TITLE".into(), SlackListCellValue::Text("Second".into())),
                        ("C_DONE".into(), SlackListCellValue::Checkbox(false)),
                    ]),
                },
            ],
        };

        let updates: Rc<RefCell<Vec<(String, ListCellInput)>>> = Rc::new(RefCell::new(Vec::new()));
        let loaded_comments: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
        let updates_in = updates.clone();
        let lc_in = loaded_comments.clone();
        let data_in = data.clone();

        let win = cx.open_window(
            gpui::size(gpui::px(1100.), gpui::px(800.)),
            move |window, cx| {
                let host = cx.new(|_| LiveNavHost {
                    data: data_in,
                    fixtures: crate::fixtures::load(),
                    updates: updates_in,
                    loaded_comments: lc_in,
                });
                gpui_kit::base::Root::new(host, window, cx)
            },
        );
        let mut vcx = VisualTestContext::from_window(win.into(), cx);
        vcx.update(|window, cx| {
            window.activate_window();
            let _ = ensure_focus_handle("F0KBN", cx);
            let _ = window.draw(cx);
            focus_list_root("F0KBN", window, cx);
        });

        // Down -> R1, Down -> R2, Up -> R1, Enter -> opens detail drawer for R1.
        vcx.simulate_keystrokes("down");
        vcx.run_until_parked();
        assert_eq!(
            vcx.read(|cx| panel_state("F0KBN", cx).focused_row_id),
            Some("R1".to_owned())
        );

        vcx.simulate_keystrokes("down");
        vcx.run_until_parked();
        assert_eq!(
            vcx.read(|cx| panel_state("F0KBN", cx).focused_row_id),
            Some("R2".to_owned())
        );

        vcx.simulate_keystrokes("up enter");
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            assert_eq!(
                panel_state("F0KBN", cx).selected_record_id.as_deref(),
                Some("R1"),
                "Enter must open the detail drawer for the focused row"
            );
        });
        assert!(
            vcx.debug_bounds("list-live-detail").is_some(),
            "detail drawer must render after pressing Enter"
        );
        assert_eq!(loaded_comments.borrow().as_slice(), ["R1"]);

        // Escape closes the detail drawer cleanly.
        vcx.simulate_keystrokes("escape");
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            assert!(
                panel_state("F0KBN", cx).selected_record_id.is_none(),
                "Escape must close the detail drawer"
            );
        });
        assert!(vcx.debug_bounds("list-live-detail").is_none());

        // Rapid table checkbox clicks compose via optimistic overlay (true -> false).
        let chk_pt = vcx
            .debug_bounds("list-live-chk-0-1")
            .expect("list-live-chk-0-1")
            .center();
        vcx.simulate_click(chk_pt, Modifiers::default());
        vcx.simulate_click(chk_pt, Modifiers::default());
        vcx.run_until_parked();
        {
            let log = updates.borrow();
            assert_eq!(log.len(), 2);
            assert!(matches!(log[0].1.value, ListCellInputValue::Checkbox(true)));
            assert!(
                matches!(log[1].1.value, ListCellInputValue::Checkbox(false)),
                "second rapid checkbox click must compose against optimistic overlay; got {:?}",
                log[1].1.value
            );
        }

        // Reconciling with a server reload where R2 is gone prunes stale archived_rows IDs.
        vcx.update(|window, cx| {
            mutate_panel(
                "F0KBN",
                |s| {
                    s.archived_rows.insert("R2".into());
                    s.archived_rows.insert("R_STALE".into());
                },
                window,
                cx,
            );
            let mut reloaded = data;
            reloaded.rows.retain(|r| r.id != "R2");
            reconcile_list_loaded("F0KBN", &reloaded, cx);
            assert!(
                panel_state("F0KBN", cx).archived_rows.is_empty(),
                "reconcile_list_loaded must prune archived_rows absent from server reload"
            );
            clear_ui_store(cx);
        });
    }

    fn make_large_list_data(file_id: &str, row_count: usize) -> SlackListData {
        let columns = vec![
            SlackListColumn {
                id: "C_TITLE".into(),
                key: "title".into(),
                name: "Item".into(),
                kind: "text".into(),
                is_primary: true,
                choices: Vec::new(),
            },
            SlackListColumn {
                id: "C_STATUS".into(),
                key: "status".into(),
                name: "Status".into(),
                kind: "select".into(),
                is_primary: false,
                choices: vec![
                    SlackListChoice {
                        value: "todo".into(),
                        label: "To do".into(),
                        color: "gray".into(),
                    },
                    SlackListChoice {
                        value: "done".into(),
                        label: "Done".into(),
                        color: "green".into(),
                    },
                ],
            },
            SlackListColumn {
                id: "C_DONE".into(),
                key: "done".into(),
                name: "Done".into(),
                kind: "checkbox".into(),
                is_primary: false,
                choices: Vec::new(),
            },
            SlackListColumn {
                id: "C_OWNER".into(),
                key: "owner".into(),
                name: "Owner".into(),
                kind: "user".into(),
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
                id: "C_NOTES".into(),
                key: "notes".into(),
                name: "Notes".into(),
                kind: "text".into(),
                is_primary: false,
                choices: Vec::new(),
            },
        ];
        let rows = (0..row_count)
            .map(|i| {
                let status = if i.is_multiple_of(2) { "todo" } else { "done" };
                SlackListRow {
                    id: format!("R{i}"),
                    cells: HashMap::from([
                        (
                            "C_TITLE".into(),
                            SlackListCellValue::Text(format!("Task item #{i}")),
                        ),
                        (
                            "C_STATUS".into(),
                            SlackListCellValue::Select(vec![status.into()]),
                        ),
                        (
                            "C_DONE".into(),
                            SlackListCellValue::Checkbox(!i.is_multiple_of(2)),
                        ),
                        (
                            "C_DUE".into(),
                            SlackListCellValue::Date("2026-12-20".into()),
                        ),
                        (
                            "C_NOTES".into(),
                            SlackListCellValue::Text(format!("Notes for row {i}")),
                        ),
                    ]),
                }
            })
            .collect();
        SlackListData {
            file_id: file_id.into(),
            title: "Large Tracker".into(),
            description: String::new(),
            columns,
            rows,
        }
    }

    #[gpui::test]
    fn table_view_virtualizes_large_list_and_keeps_columns_aligned(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
            clear_ui_store(cx);
        });

        let data = make_large_list_data("F0VIRT", 250);
        let updates: Rc<RefCell<Vec<(String, ListCellInput)>>> = Rc::new(RefCell::new(Vec::new()));
        let loaded_comments: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
        let win = cx.open_window(
            gpui::size(gpui::px(800.), gpui::px(500.)),
            move |window, cx| {
                let host = cx.new(|_| LiveNavHost {
                    data,
                    fixtures: crate::fixtures::load(),
                    updates,
                    loaded_comments,
                });
                gpui_kit::base::Root::new(host, window, cx)
            },
        );
        let mut vcx = VisualTestContext::from_window(win.into(), cx);
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });

        assert_eq!(
            vcx.read(|cx| panel_state("F0VIRT", cx).table_list.list_state.item_count()),
            250,
            "table ListState must be persisted and synced to all 250 rows"
        );
        let built_rows = (0..250)
            .filter(|i| {
                vcx.debug_bounds(Box::leak(format!("list-live-row-{i}").into_boxed_str()))
                    .is_some()
            })
            .count();
        assert!(
            built_rows > 0 && built_rows < 30,
            "250-row table must virtualize per frame; built {built_rows} rows"
        );
        assert!(vcx.debug_bounds("list-live-row-0").is_some());
        assert!(vcx.debug_bounds("list-live-row-200").is_none());

        // Sticky header aligns pixel-for-pixel with row 0 and preserves full declared column widths
        // even when total column width (1010px) exceeds the 800px window width.
        let hdr0 = vcx
            .debug_bounds("list-col-hdr-0")
            .expect("list-col-hdr-0 bounds");
        let row0 = vcx
            .debug_bounds("list-live-row-0")
            .expect("list-live-row-0 bounds");
        assert!(
            (f32::from(hdr0.left()) - f32::from(row0.left())).abs() < 1.0,
            "header col 0 left ({:?}) must align with row 0 left ({:?})",
            hdr0.left(),
            row0.left()
        );
        assert!(
            hdr0.bottom() <= row0.top() + gpui::px(1.0),
            "header bottom ({:?}) must sit above row 0 top ({:?})",
            hdr0.bottom(),
            row0.top()
        );
        assert!(
            f32::from(row0.size.width) >= 1009.0,
            "row width ({:?}) must span full 1010px column total for horizontal scroll",
            row0.size.width
        );
        let expected_widths = [260.0_f32, 150., 90., 180., 120., 210.];
        let mut expected_left = f32::from(row0.left());
        for (col_ix, expected_w) in expected_widths.into_iter().enumerate() {
            let hdr = vcx
                .debug_bounds(Box::leak(format!("list-col-hdr-{col_ix}").into_boxed_str()))
                .unwrap_or_else(|| panic!("list-col-hdr-{col_ix} bounds"));
            assert!(
                (f32::from(hdr.left()) - expected_left).abs() < 1.0,
                "header col {col_ix} left ({:?}) expected {expected_left}",
                hdr.left()
            );
            assert!(
                (f32::from(hdr.size.width) - expected_w).abs() < 1.0,
                "header col {col_ix} width ({:?}) expected {expected_w}",
                hdr.size.width
            );
            expected_left += expected_w;
        }

        vcx.update(|_, cx| clear_ui_store(cx));
    }

    #[gpui::test]
    fn keyboard_down_and_up_scrolls_focused_row_into_view_without_jumping_on_focus(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
            clear_ui_store(cx);
        });

        let data = make_large_list_data("F0SCROLL", 200);
        let updates: Rc<RefCell<Vec<(String, ListCellInput)>>> = Rc::new(RefCell::new(Vec::new()));
        let loaded_comments: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
        let win = cx.open_window(
            gpui::size(gpui::px(900.), gpui::px(450.)),
            move |window, cx| {
                let host = cx.new(|_| LiveNavHost {
                    data,
                    fixtures: crate::fixtures::load(),
                    updates,
                    loaded_comments,
                });
                gpui_kit::base::Root::new(host, window, cx)
            },
        );
        let mut vcx = VisualTestContext::from_window(win.into(), cx);
        vcx.update(|window, cx| {
            window.activate_window();
            let _ = ensure_focus_handle("F0SCROLL", cx);
            let _ = window.draw(cx);
            focus_list_root("F0SCROLL", window, cx);
        });

        let initial_hdr_top = vcx
            .debug_bounds("list-col-hdr-0")
            .expect("list-col-hdr-0")
            .top();
        assert_eq!(
            vcx.read(|cx| {
                panel_state("F0SCROLL", cx)
                    .table_list
                    .list_state
                    .logical_scroll_top()
                    .item_ix
            }),
            0
        );

        // First Down focuses R0 without jumping scroll offset.
        vcx.simulate_keystrokes("down");
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        assert_eq!(
            vcx.read(|cx| panel_state("F0SCROLL", cx).focused_row_id),
            Some("R0".to_owned())
        );
        assert_eq!(
            vcx.read(|cx| {
                panel_state("F0SCROLL", cx)
                    .table_list
                    .list_state
                    .logical_scroll_top()
                    .item_ix
            }),
            0
        );

        // Stepping Down 25 rows scrolls R25 into the visible viewport while header stays sticky.
        for _ in 0..25 {
            vcx.simulate_keystrokes("down");
            vcx.run_until_parked();
            vcx.update(|window, cx| {
                let _ = window.draw(cx);
            });
        }
        assert_eq!(
            vcx.read(|cx| panel_state("F0SCROLL", cx).focused_row_id),
            Some("R25".to_owned())
        );
        let scroll_top_after_down = vcx.read(|cx| {
            panel_state("F0SCROLL", cx)
                .table_list
                .list_state
                .logical_scroll_top()
        });
        assert!(
            scroll_top_after_down.item_ix > 0,
            "pressing Down past the viewport must advance ListState scroll offset; got {scroll_top_after_down:?}"
        );
        let row25 = vcx
            .debug_bounds("list-live-row-25")
            .expect("focused row R25 must be rendered inside viewport");
        let vp = vcx.read(|cx| {
            panel_state("F0SCROLL", cx)
                .table_list
                .list_state
                .viewport_bounds()
        });
        assert!(
            row25.top() >= vp.top() - gpui::px(1.) && row25.bottom() <= vp.bottom() + gpui::px(1.),
            "focused row R25 ({row25:?}) must sit inside table viewport ({vp:?})"
        );
        assert!(
            vcx.debug_bounds("list-live-row-0").is_none(),
            "off-screen top row R0 must be virtualized out after scrolling down"
        );
        let hdr_top_after_scroll = vcx
            .debug_bounds("list-col-hdr-0")
            .expect("sticky header must remain rendered after scrolling")
            .top();
        assert_eq!(
            hdr_top_after_scroll, initial_hdr_top,
            "header row must remain sticky while table rows scroll"
        );

        // Stepping Up 25 rows returns focus and scroll cleanly to R0.
        for _ in 0..25 {
            vcx.simulate_keystrokes("up");
            vcx.run_until_parked();
            vcx.update(|window, cx| {
                let _ = window.draw(cx);
            });
        }
        assert_eq!(
            vcx.read(|cx| panel_state("F0SCROLL", cx).focused_row_id),
            Some("R0".to_owned())
        );
        assert_eq!(
            vcx.read(|cx| {
                panel_state("F0SCROLL", cx)
                    .table_list
                    .list_state
                    .logical_scroll_top()
                    .item_ix
            }),
            0
        );
        assert!(vcx.debug_bounds("list-live-row-0").is_some());

        // Rapid batch Down beyond trailing overdraw still scrolls R40 into view.
        for _ in 0..40 {
            vcx.simulate_keystrokes("down");
        }
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        assert_eq!(
            vcx.read(|cx| panel_state("F0SCROLL", cx).focused_row_id),
            Some("R40".to_owned())
        );
        assert!(
            vcx.debug_bounds("list-live-row-40").is_some(),
            "rapid Down jump past overdraw must still reveal R40"
        );

        vcx.update(|_, cx| clear_ui_store(cx));
    }

    #[gpui::test]
    fn board_view_virtualizes_tall_lanes_and_preserves_card_click(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
            clear_ui_store(cx);
        });

        let data = make_large_list_data("F0BRD", 150);
        let updates: Rc<RefCell<Vec<(String, ListCellInput)>>> = Rc::new(RefCell::new(Vec::new()));
        let loaded_comments: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
        let win = cx.open_window(
            gpui::size(gpui::px(900.), gpui::px(500.)),
            move |window, cx| {
                let host = cx.new(|_| LiveNavHost {
                    data,
                    fixtures: crate::fixtures::load(),
                    updates,
                    loaded_comments,
                });
                gpui_kit::base::Root::new(host, window, cx)
            },
        );
        let mut vcx = VisualTestContext::from_window(win.into(), cx);
        vcx.update(|window, cx| {
            mutate_panel(
                "F0BRD",
                |s| {
                    s.layout = ListLayout::Board;
                },
                window,
                cx,
            );
            let _ = window.draw(cx);
        });

        assert!(vcx.debug_bounds("list-board-view").is_some());
        let built_cards = (0..150)
            .filter(|i| {
                vcx.debug_bounds(Box::leak(format!("list-live-card-{i}").into_boxed_str()))
                    .is_some()
            })
            .count();
        assert!(
            built_cards > 0 && built_cards < 40,
            "150-card Board view must virtualize per lane; built {built_cards} cards"
        );

        let card0 = vcx
            .debug_bounds("list-live-card-0")
            .expect("list-live-card-0")
            .center();
        vcx.simulate_click(card0, Modifiers::default());
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            let st = panel_state("F0BRD", cx);
            assert_eq!(st.selected_record_id.as_deref(), Some("R0"));
            assert_eq!(st.focused_row_id.as_deref(), Some("R0"));
            clear_ui_store(cx);
        });
    }

    #[test]
    fn virtual_list_cache_preserves_scroll_on_unchanged_and_splices_or_resets_cleanly() {
        let cache = VirtualListCache::new(LIST_TABLE_OVERDRAW, LIST_TABLE_ROW_HEIGHT_HINT);
        let ids: Vec<String> = (0..50).map(|i| format!("R{i}")).collect();
        cache.sync(&ids, "", None, false);
        assert_eq!(cache.list_state.item_count(), 50);

        cache.list_state.scroll_to(ListOffset {
            item_ix: 20,
            offset_in_item: gpui::px(0.),
        });
        assert_eq!(cache.list_state.logical_scroll_top().item_ix, 20);

        // Identical inputs (e.g. focus-only re-render) must NOT reset scroll position.
        cache.sync(&ids, "", None, false);
        assert_eq!(cache.list_state.logical_scroll_top().item_ix, 20);

        // Prepending 1 row splices cleanly and keeps the anchored row at index 21.
        let mut prepended = vec!["R_NEW".to_owned()];
        prepended.extend(ids.iter().cloned());
        cache.sync(&prepended, "", None, false);
        assert_eq!(cache.list_state.item_count(), 51);
        assert_eq!(cache.list_state.logical_scroll_top().item_ix, 21);

        // Changing sort or query resets scroll back to top.
        cache.sync(&prepended, "", Some((0, true)), false);
        assert_eq!(cache.list_state.logical_scroll_top().item_ix, 0);
    }

    #[gpui::test]
    fn select_list_record_reveals_target_row_on_first_render_of_unopened_list(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
            clear_ui_store(cx);
        });

        let data = make_large_list_data("F0JUMP", 250);
        // Pre-select row 180 BEFORE the list has ever been opened or rendered.
        cx.update(|cx| {
            select_list_record("F0JUMP", "R180", &data, cx);
            let st = panel_state("F0JUMP", cx);
            assert_eq!(st.selected_record_id.as_deref(), Some("R180"));
            assert_eq!(st.focused_row_id.as_deref(), Some("R180"));
            assert_eq!(
                st.pending_reveal_record.borrow().as_deref(),
                Some("R180"),
                "unopened list must defer reveal until first table_list.sync"
            );
        });

        let data_for_view = data.clone();
        let updates: Rc<RefCell<Vec<(String, ListCellInput)>>> = Rc::new(RefCell::new(Vec::new()));
        let loaded_comments: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
        let win = cx.open_window(
            gpui::size(gpui::px(900.), gpui::px(500.)),
            move |window, cx| {
                let host = cx.new(|_| LiveNavHost {
                    data: data_for_view,
                    fixtures: crate::fixtures::load(),
                    updates,
                    loaded_comments,
                });
                gpui_kit::base::Root::new(host, window, cx)
            },
        );
        let mut vcx = VisualTestContext::from_window(win.into(), cx);

        // First render syncs all 250 rows and immediately reveals R180.
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });

        vcx.read(|cx| {
            let st = panel_state("F0JUMP", cx);
            assert!(
                st.pending_reveal_record.borrow().is_none(),
                "pending_reveal_record must be consumed on first render"
            );
            assert_eq!(st.table_list.list_state.item_count(), 250);
            assert!(
                st.table_list.list_state.logical_scroll_top().item_ix >= 150,
                "first render must scroll near row 180; got {:?}",
                st.table_list.list_state.logical_scroll_top()
            );
        });
        let row180 = vcx
            .debug_bounds("list-live-row-180")
            .expect("row 180 must be revealed and rendered on first render");
        let vp = vcx.read(|cx| {
            panel_state("F0JUMP", cx)
                .table_list
                .list_state
                .viewport_bounds()
        });
        assert!(
            row180.top() >= vp.top() - gpui::px(1.)
                && row180.bottom() <= vp.bottom() + gpui::px(1.),
            "row 180 ({row180:?}) must sit inside viewport ({vp:?}) on first render"
        );
        assert!(
            vcx.debug_bounds("list-live-row-0").is_none(),
            "off-screen row 0 must be virtualized out when row 180 is revealed"
        );
        assert!(
            vcx.debug_bounds("list-live-detail").is_some(),
            "detail drawer for pre-selected R180 must render"
        );

        // Selecting another row once the list is already synced reveals immediately without pending state.
        vcx.update(|window, cx| {
            select_list_record("F0JUMP", "R20", &data, cx);
            assert!(
                panel_state("F0JUMP", cx)
                    .pending_reveal_record
                    .borrow()
                    .is_none(),
                "already-synced list must reveal immediately without setting pending_reveal_record"
            );
            window.refresh();
            let _ = window.draw(cx);
        });
        assert!(
            vcx.debug_bounds("list-live-row-20").is_some(),
            "row 20 must be revealed after jumping on an already-opened list"
        );
        assert!(
            vcx.debug_bounds("list-live-row-180").is_none(),
            "previous row 180 must be virtualized out after jumping to row 20"
        );

        vcx.update(|_, cx| clear_ui_store(cx));
    }
}
