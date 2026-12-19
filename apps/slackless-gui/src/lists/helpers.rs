//! Slack Lists cell formatting, filtering/sorting, CSV/JSON import & export, and item comment threads.

use gpui_kit::component::input::{Escape, InputEvent};

use super::*;

pub(crate) use slackless_core::domain::lists::parse_csv_rows;
pub(super) use slackless_core::domain::lists::{map_csv_row_to_cells, row_cell};

/// Whether a Slack List column kind edits as a single-line `InputState` rather than a multi-line
/// `TextareaState`.
pub(super) fn is_single_line_cell_kind(kind: &str) -> bool {
    matches!(
        kind,
        "date" | "todo_due_date" | "due_date" | "number" | "rating" | "currency" | "link"
    )
}

/// Placeholder copy for an inline typed cell editor.
pub(super) fn cell_input_placeholder(kind: &str) -> &'static str {
    match kind {
        "date" | "todo_due_date" | "due_date" => "YYYY-MM-DD",
        "number" | "rating" | "currency" => "Enter a number…",
        "link" => "https://example.com",
        _ => "Enter text…",
    }
}

/// Validate and convert a typed Slack List cell editor draft into a [`ListCellInputValue`].
///
/// Empty input clears the cell. Invalid typed inputs (`number`/`rating`/`currency`, `date`,
/// `link`) return an inline validation message instead of silently falling back to
/// [`ListCellInputValue::Text`].
pub(super) fn validate_and_parse_cell_input(
    kind: &str,
    raw: &str,
) -> Result<ListCellInputValue, String> {
    let trimmed = raw.trim();
    match kind {
        "date" | "todo_due_date" | "due_date" => {
            if trimmed.is_empty() {
                return Ok(ListCellInputValue::Date(Vec::new()));
            }
            let bytes = trimmed.as_bytes();
            let strict_shape = bytes.len() == 10 && bytes[4] == b'-' && bytes[7] == b'-';
            if strict_shape && slackless_core::store::Date::parse(trimmed).is_some() {
                Ok(ListCellInputValue::Date(vec![trimmed.to_owned()]))
            } else {
                Err("Enter a valid date in YYYY-MM-DD format (e.g. 2026-12-31).".to_owned())
            }
        }
        "number" | "rating" | "currency" => {
            if trimmed.is_empty() {
                return Ok(ListCellInputValue::Clear);
            }
            match trimmed.parse::<f64>() {
                Ok(n) if n.is_finite() => Ok(ListCellInputValue::Number(vec![n])),
                _ => Err("Enter a valid number (e.g. 42 or 3.5).".to_owned()),
            }
        }
        "link" => {
            if trimmed.is_empty() {
                return Ok(ListCellInputValue::Clear);
            }
            match crate::bookmarks::sanitize_bookmark_url(trimmed) {
                Some(url) => Ok(ListCellInputValue::Link {
                    url,
                    display_name: None,
                }),
                None => Err("Enter a valid http:// or https:// URL.".to_owned()),
            }
        }
        _ => {
            if trimmed.is_empty() {
                Ok(ListCellInputValue::Clear)
            } else {
                Ok(ListCellInputValue::Text(trimmed.to_owned()))
            }
        }
    }
}

/// Convert an outgoing [`ListCellInputValue`] into the expected optimistic [`SlackListCellValue`].
pub(super) fn input_value_to_cell_value(value: &ListCellInputValue) -> SlackListCellValue {
    match value {
        ListCellInputValue::Text(s) => SlackListCellValue::Text(s.clone()),
        ListCellInputValue::Checkbox(b) => SlackListCellValue::Checkbox(*b),
        ListCellInputValue::Select(opts) => SlackListCellValue::Select(opts.clone()),
        ListCellInputValue::Date(dates) => dates
            .first()
            .cloned()
            .map(SlackListCellValue::Date)
            .unwrap_or(SlackListCellValue::Empty),
        ListCellInputValue::Users(users) => SlackListCellValue::Users(users.clone()),
        ListCellInputValue::Number(nums) => nums
            .first()
            .map(|n| SlackListCellValue::Number(n.to_string()))
            .unwrap_or(SlackListCellValue::Empty),
        ListCellInputValue::Link { url, display_name } => SlackListCellValue::Link {
            label: display_name.clone().unwrap_or_else(|| url.clone()),
            url: url.clone(),
        },
        ListCellInputValue::Clear => SlackListCellValue::Empty,
    }
}

/// Parse a Slack rating star string (one or more `'★'` characters, e.g. `"★★★"`) into its star count.
pub(super) fn parse_rating_stars(s: &str) -> Option<usize> {
    (!s.is_empty() && s.chars().all(|c| c == '★')).then(|| s.chars().count())
}

/// Compare two optional list cell values for optimistic overlay reconciliation, normalizing
/// `None` vs `Empty`/`Checkbox(false)`/`Text("")`, equivalent finite numbers (`"42"` vs `"42.0"`),
/// rating star strings (`"★★★"`) against their numeric value (`"3"`), and links whose server
/// response populated a display title for the same URL.
pub(super) fn cells_equivalent(
    a: Option<&SlackListCellValue>,
    b: Option<&SlackListCellValue>,
) -> bool {
    fn norm(v: Option<&SlackListCellValue>) -> Option<&SlackListCellValue> {
        match v {
            None | Some(SlackListCellValue::Empty) | Some(SlackListCellValue::Checkbox(false)) => {
                None
            }
            Some(SlackListCellValue::Text(s)) if s.is_empty() => None,
            Some(other) => Some(other),
        }
    }
    match (norm(a), norm(b)) {
        (None, None) => true,
        (Some(SlackListCellValue::Number(na)), Some(SlackListCellValue::Number(nb))) => {
            if na == nb {
                return true;
            }
            match (na.trim().parse::<f64>(), nb.trim().parse::<f64>()) {
                (Ok(fa), Ok(fb)) if fa.is_finite() && fb.is_finite() => fa == fb,
                _ => false,
            }
        }
        (Some(SlackListCellValue::Text(stars)), Some(SlackListCellValue::Number(n)))
        | (Some(SlackListCellValue::Number(n)), Some(SlackListCellValue::Text(stars))) => {
            parse_rating_stars(stars)
                .is_some_and(|count| n.trim().parse::<f64>().ok() == Some(count as f64))
        }
        (
            Some(SlackListCellValue::Link { url: ua, .. }),
            Some(SlackListCellValue::Link { url: ub, .. }),
        ) => ua == ub,
        (Some(va), Some(vb)) => va == vb,
        _ => false,
    }
}

/// Filter all assignable workspace users (non-deleted, non-bot) across the entire workspace
/// without any upfront cap, returning `(user_id, display_name, handle)` tuples.
pub(super) fn filter_assignable_users(
    fixtures: &Fixtures,
    query: &str,
) -> Vec<(UserId, String, String)> {
    let needle = query.trim().to_ascii_lowercase();
    fixtures
        .people()
        .filter(|u| !u.deleted && !u.is_bot)
        .filter_map(|u| {
            let display = fixtures.user_name(&u.id).to_owned();
            let handle = u.name.clone();
            let matches = needle.is_empty()
                || display.to_ascii_lowercase().contains(&needle)
                || u.display_name().to_ascii_lowercase().contains(&needle)
                || handle.to_ascii_lowercase().contains(&needle)
                || u.real_name
                    .as_deref()
                    .is_some_and(|r| r.to_ascii_lowercase().contains(&needle))
                || u.id.as_str().to_ascii_lowercase().contains(&needle);
            matches.then_some((u.id.clone(), display, handle))
        })
        .collect()
}

pub(super) fn live_column_icon(kind: &str) -> IconName {
    match kind {
        "user" | "todo_assignee" | "assignee" | "created_by" | "last_edited_by" | "vote" => {
            IconName::User
        }
        "select" | "multi_select" => IconName::CircleDot,
        "date" | "todo_due_date" | "due_date" | "created_time" | "last_edited_time" => {
            IconName::Calendar
        }
        "checkbox" | "todo_completed" | "completed" => IconName::SquareCheck,
        "link" => IconName::Link,
        "number" | "rating" | "currency" => IconName::Hash,
        _ => IconName::Type,
    }
}

pub(super) fn live_column_width(column: &SlackListColumn) -> f32 {
    if column.is_primary {
        return 260.;
    }
    match column.kind.as_str() {
        "checkbox" | "todo_completed" | "completed" => 90.,
        "date" | "todo_due_date" | "due_date" | "number" | "rating" => 120.,
        "select" | "multi_select" => 150.,
        "user" | "todo_assignee" | "assignee" => 180.,
        _ => 210.,
    }
}

pub(super) fn slack_choice_color(name: &str, cx: &App) -> Hsla {
    crate::theme::list_choice_color(name, cx.theme())
}

pub(super) fn cell_sort_key(
    val: Option<&SlackListCellValue>,
    col: &SlackListColumn,
    fixtures: &Fixtures,
) -> String {
    match val {
        None | Some(SlackListCellValue::Empty) => String::new(),
        Some(SlackListCellValue::Text(s))
        | Some(SlackListCellValue::Date(s))
        | Some(SlackListCellValue::Number(s)) => s.to_lowercase(),
        Some(SlackListCellValue::Link { label, .. }) => label.to_lowercase(),
        Some(SlackListCellValue::Checkbox(b)) => if *b { "1" } else { "0" }.to_owned(),
        Some(SlackListCellValue::Users(users)) => users
            .iter()
            .map(|u| fixtures.user_name(u).to_lowercase())
            .collect::<Vec<_>>()
            .join(", "),
        Some(SlackListCellValue::Select(opts)) => opts
            .iter()
            .map(|v| {
                col.choices
                    .iter()
                    .find(|c| c.value == *v)
                    .map(|c| c.label.to_lowercase())
                    .unwrap_or_else(|| v.to_lowercase())
            })
            .collect::<Vec<_>>()
            .join(", "),
    }
}

fn compare_cells(
    a: Option<&SlackListCellValue>,
    b: Option<&SlackListCellValue>,
    col: &SlackListColumn,
    fixtures: &Fixtures,
) -> std::cmp::Ordering {
    if matches!(col.kind.as_str(), "number" | "rating" | "currency") {
        let parse_num = |val: Option<&SlackListCellValue>| match val {
            Some(SlackListCellValue::Number(s)) | Some(SlackListCellValue::Text(s)) => {
                s.trim().parse::<f64>().ok().filter(|n| n.is_finite())
            }
            _ => None,
        };
        match (parse_num(a), parse_num(b)) {
            (Some(na), Some(nb)) => return na.total_cmp(&nb),
            (Some(_), None) => return std::cmp::Ordering::Less,
            (None, Some(_)) => return std::cmp::Ordering::Greater,
            (None, None) => {}
        }
    }
    let ka = cell_sort_key(a, col, fixtures);
    let kb = cell_sort_key(b, col, fixtures);
    ka.cmp(&kb)
}

/// Filter live list rows by `query` across all columns and sort by optional `(col_idx, ascending)`.
pub(crate) fn filter_and_sort_rows(
    data: &SlackListData,
    fixtures: &Fixtures,
    query: &str,
    sort: Option<(usize, bool)>,
) -> Vec<usize> {
    let needle = query.trim().to_lowercase();
    let mut indices: Vec<usize> =
        data.rows
            .iter()
            .enumerate()
            .filter(|(_, row)| {
                needle.is_empty()
                    || data.columns.iter().any(|col| {
                        cell_sort_key(row_cell(row, col), col, fixtures).contains(&needle)
                    })
            })
            .map(|(ix, _)| ix)
            .collect();
    if let Some((col_ix, asc)) = sort
        && let Some(col) = data.columns.get(col_ix)
    {
        indices.sort_by(|&a, &b| {
            let ord = compare_cells(
                row_cell(&data.rows[a], col),
                row_cell(&data.rows[b], col),
                col,
                fixtures,
            );
            if asc { ord } else { ord.reverse() }
        });
    }
    indices
}

/// Whether `row` is marked completed via a checkbox column or a "Done"/"Completed" select choice (`F-COLLAB-257`).
pub(crate) fn is_row_completed(row: &SlackListRow, columns: &[SlackListColumn]) -> bool {
    columns.iter().any(|col| match col.kind.as_str() {
        "checkbox" | "todo_completed" | "completed" => {
            matches!(row_cell(row, col), Some(SlackListCellValue::Checkbox(true)))
        }
        "select" | "multi_select" => match row_cell(row, col) {
            Some(SlackListCellValue::Select(opts)) => opts.iter().any(|opt| {
                let label = col
                    .choices
                    .iter()
                    .find(|c| c.value == *opt)
                    .map(|c| c.label.as_str())
                    .unwrap_or(opt.as_str());
                matches!(
                    label.trim().to_ascii_lowercase().as_str(),
                    "done" | "complete" | "completed"
                )
            }),
            _ => false,
        },
        _ => false,
    })
}

/// Whether a server row carries an explicit archived indicator cell (`archived` / `is_archived`).
pub(super) fn is_server_row_archived(row: &SlackListRow) -> bool {
    for key in ["archived", "is_archived"] {
        match row.cells.get(key) {
            Some(SlackListCellValue::Checkbox(true)) => return true,
            Some(SlackListCellValue::Text(s)) if s.eq_ignore_ascii_case("true") => return true,
            _ => {}
        }
    }
    false
}

/// Whether `row` is archived either optimistically in `archived` or explicitly on the server row.
pub(super) fn is_row_archived(row: &SlackListRow, archived: &HashSet<String>) -> bool {
    archived.contains(&row.id) || is_server_row_archived(row)
}

/// Reconcile local optimistic `archived_rows` against a freshly loaded server [`SlackListData`]:
/// prunes IDs no longer present on the server (confirmed archived/deleted) as well as IDs already
/// marked archived on the server row.
pub(super) fn reconcile_archived_rows_set(
    archived_rows: &mut HashSet<String>,
    data: &SlackListData,
) -> bool {
    let before = archived_rows.len();
    let active_ids: HashSet<&str> = data
        .rows
        .iter()
        .filter(|r| !is_server_row_archived(r))
        .map(|r| r.id.as_str())
        .collect();
    archived_rows.retain(|id| active_ids.contains(id.as_str()));
    archived_rows.len() != before
}

/// IDs of completed, not-yet-archived rows in the current list view (`F-COLLAB-257`).
pub(crate) fn completed_row_ids(
    data: &SlackListData,
    already_archived: &HashSet<String>,
) -> Vec<String> {
    data.rows
        .iter()
        .filter(|row| {
            !is_row_archived(row, already_archived) && is_row_completed(row, &data.columns)
        })
        .map(|row| row.id.clone())
        .collect()
}

/// Filter `indices` according to `archived` and the view-level `show_archived` toggle (`F-COLLAB-257`).
pub(crate) fn filter_archived_rows(
    indices: Vec<usize>,
    data: &SlackListData,
    archived: &HashSet<String>,
    show_archived: bool,
) -> Vec<usize> {
    if show_archived {
        return indices;
    }
    indices
        .into_iter()
        .filter(|&ix| {
            data.rows
                .get(ix)
                .is_none_or(|r| !is_row_archived(r, archived))
        })
        .collect()
}

/// Parent record ID of `row` when it is a subtask row (`F-COLLAB-256`).
pub(crate) fn subtask_parent_id(row: &SlackListRow, columns: &[SlackListColumn]) -> Option<String> {
    for key in [
        "parent_record_id",
        "parent_item_id",
        "parent_id",
        "subtask_of",
    ] {
        if let Some(SlackListCellValue::Text(parent)) = row.cells.get(key)
            && !parent.trim().is_empty()
        {
            return Some(parent.trim().to_owned());
        }
    }
    for col in columns {
        let k = col.key.to_ascii_lowercase();
        let kind = col.kind.to_ascii_lowercase();
        if (k.contains("parent") || kind.contains("subtask") || kind == "parent_record")
            && let Some(SlackListCellValue::Text(parent)) = row_cell(row, col)
            && !parent.trim().is_empty()
        {
            return Some(parent.trim().to_owned());
        }
    }
    None
}

/// Whether `row` represents a subtask in the list (`F-COLLAB-256`).
pub(crate) fn is_subtask_row(row: &SlackListRow, columns: &[SlackListColumn]) -> bool {
    subtask_parent_id(row, columns).is_some()
}

/// Child subtask row indices belonging to `parent_id` (respecting `archived` and `show_archived`).
pub(crate) fn subtask_rows_for_parent(
    data: &SlackListData,
    parent_id: &str,
    archived: &HashSet<String>,
    show_archived: bool,
) -> Vec<usize> {
    data.rows
        .iter()
        .enumerate()
        .filter(|(_, row)| {
            (show_archived || !is_row_archived(row, archived))
                && subtask_parent_id(row, &data.columns).as_deref() == Some(parent_id)
        })
        .map(|(ix, _)| ix)
        .collect()
}

pub(super) fn live_cell(
    val: Option<&SlackListCellValue>,
    column: &SlackListColumn,
    id_scope: &str,
    fixtures: &Fixtures,
    cx: &App,
) -> Div {
    let theme = cx.theme();
    match val {
        None | Some(SlackListCellValue::Empty) => {
            div().text_color(theme.muted_foreground).child("—")
        }
        Some(SlackListCellValue::Text(t)) => div().truncate().child(t.clone()),
        Some(SlackListCellValue::Date(d)) => {
            div().text_color(theme.muted_foreground).child(d.clone())
        }
        Some(SlackListCellValue::Number(n)) => {
            div().font_weight(FontWeight::MEDIUM).child(n.clone())
        }
        Some(SlackListCellValue::Checkbox(checked)) => {
            let (icon, color) = if *checked {
                (IconName::SquareCheck, theme.success)
            } else {
                (IconName::Square, theme.muted_foreground)
            };
            div().child(Icon::new(icon).text_color(color).size(px(16.)))
        }
        Some(SlackListCellValue::Link { label, url }) => {
            let safe_href = crate::bookmarks::sanitize_bookmark_url(url);
            div().child(
                div()
                    .id(gpui_kit::gpui::SharedString::from(format!(
                        "list-link-{id_scope}-{url}"
                    )))
                    .truncate()
                    .text_color(theme.link)
                    .cursor_pointer()
                    .hover(|el| el.underline())
                    .child(label.clone())
                    .on_click(move |_, _, cx| {
                        cx.stop_propagation();
                        if let Some(href) = &safe_href {
                            cx.open_url(href);
                        }
                    }),
            )
        }
        Some(SlackListCellValue::Users(users)) => {
            let mut row = h_flex()
                .gap_1p5()
                .items_center()
                .min_w_0()
                .overflow_hidden();
            for uid in users.iter().take(2) {
                let name = fixtures.user_name(uid).to_owned();
                row = row.child(
                    h_flex()
                        .gap_1()
                        .items_center()
                        .min_w_0()
                        .child(
                            div()
                                .size(px(20.))
                                .flex_none()
                                .rounded_sm()
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_xs()
                                .bg(theme::avatar_color(&name))
                                .text_color(theme::avatar_foreground())
                                .child(team_initials(&name)),
                        )
                        .child(div().truncate().child(name)),
                );
            }
            if users.len() > 2 {
                row = row.child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(format!("+{}", users.len() - 2)),
                );
            }
            row
        }
        Some(SlackListCellValue::Select(opts)) => {
            let mut row = h_flex().gap_1().items_center().flex_wrap();
            for opt in opts {
                let choice = column.choices.iter().find(|c| c.value == *opt);
                let label = choice.map(|c| c.label.as_str()).unwrap_or(opt.as_str());
                let color = choice
                    .map(|c| slack_choice_color(&c.color, cx))
                    .unwrap_or(theme.muted_foreground);
                row = row.child(
                    div()
                        .px_2()
                        .py_0p5()
                        .rounded_md()
                        .text_xs()
                        .bg(color.opacity(0.18))
                        .text_color(color)
                        .child(label.to_owned()),
                );
            }
            row
        }
    }
}

/// Serialize a live Slack List to RFC 4180 CSV (`F-COLLAB-217`), resolving user IDs and
/// select option labels cleanly via [`slackless_core::domain::lists::list_to_csv`].
pub fn list_to_csv(data: &SlackListData, fixtures: &Fixtures) -> String {
    slackless_core::domain::lists::list_to_csv(data, |u| fixtures.user_name(u).to_owned())
}

pub(super) fn sanitize_filename(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || matches!(c, '-' | '_' | ' ') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        "slack-list".to_owned()
    } else {
        trimmed.to_owned()
    }
}

/// Serialize a live Slack List to pretty-printed JSON (`F-COLLAB-218`), resolving user IDs and
/// select option labels cleanly via [`slackless_core::domain::lists::list_to_json`].
pub fn list_to_json(data: &SlackListData, fixtures: &Fixtures) -> String {
    slackless_core::domain::lists::list_to_json(data, |u| fixtures.user_name(u).to_owned())
}

/// Remove optimistic local comments from `local` that have appeared in `new_server` relative to
/// `previous_server`, preserving multiplicity for identical comment bodies and retaining
/// unconfirmed optimistic comments.
pub(super) fn prune_confirmed_local_comments(
    local: &mut Vec<(String, String)>,
    previous_server: &[(String, String)],
    new_server: &[(String, String)],
) {
    if local.is_empty() {
        return;
    }
    let mut prev_counts: HashMap<&str, usize> = HashMap::new();
    for (_, body) in previous_server {
        *prev_counts.entry(body.trim()).or_insert(0) += 1;
    }
    let mut confirmed_counts: HashMap<&str, usize> = HashMap::new();
    for (_, body) in new_server {
        let key = body.trim();
        if let Some(prev) = prev_counts.get_mut(key)
            && *prev > 0
        {
            *prev -= 1;
            continue;
        }
        *confirmed_counts.entry(key).or_insert(0) += 1;
    }
    local.retain(|(_, body)| {
        let key = body.trim();
        if let Some(rem) = confirmed_counts.get_mut(key)
            && *rem > 0
        {
            *rem -= 1;
            return false;
        }
        true
    });
}

/// Derive the Slack `(channel, thread_ts)` reply target for a list record from its loaded
/// `Event::ListRecordComments` messages, matching `list_item_thread_card` root resolution.
pub fn derive_record_comment_target(
    list_id: &str,
    messages: &[Message],
) -> Option<(ChannelId, Ts)> {
    let root = messages.iter().min_by(|a, b| a.ts.cmp(&b.ts))?;
    let thread_ts = root
        .thread_ts
        .as_ref()
        .filter(|ts| !ts.as_str().is_empty())
        .or_else(|| (!root.ts.as_str().is_empty()).then_some(&root.ts))?
        .clone();
    let channel = root
        .channel
        .as_ref()
        .filter(|c| !c.as_str().is_empty())
        .cloned()
        .unwrap_or_else(|| slackless_core::api::list_comment_channel_id(list_id));
    Some((channel, thread_ts))
}

#[allow(clippy::too_many_arguments)]
pub(super) fn render_record_comments_section(
    list_key: &str,
    record_id: &str,
    state: &ListPanelState,
    fixtures: &Fixtures,
    on_open_in_threads: Option<&DeleteListItemFn>,
    on_post_comment: Option<&ListPostCommentFn>,
    view_only: bool,
    cx: &App,
) -> Div {
    let theme = cx.theme();
    let mut all_comments = record_comments(list_key, record_id, cx);
    if let Some(local) = state.local_comments.get(record_id) {
        all_comments.extend(local.iter().cloned());
    }
    let key_open = list_key.to_owned();
    let key_post = list_key.to_owned();
    let rid_post = record_id.to_owned();
    let rid_threads = record_id.to_owned();
    let open_threads_cb = on_open_in_threads.cloned();
    let post_comment_cb = on_post_comment.cloned();

    let mut section = v_flex()
        .gap_2()
        .pt_3()
        .mt_1()
        .border_t_1()
        .border_color(theme.border)
        .child(
            h_flex()
                .items_center()
                .justify_between()
                .gap_1p5()
                .child(
                    h_flex()
                        .items_center()
                        .gap_1p5()
                        .text_xs()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.muted_foreground)
                        .child(
                            Icon::new(IconName::MessageSquare)
                                .size(px(12.))
                                .text_color(theme.muted_foreground),
                        )
                        .child(format!("Comments ({})", all_comments.len())),
                )
                .when_some(
                    (!all_comments.is_empty())
                        .then_some(open_threads_cb)
                        .flatten(),
                    |row, cb| {
                        row.child(
                            Button::new("list-item-open-threads")
                                .debug_selector(|| "list-item-open-threads".to_owned())
                                .ghost()
                                .with_size(Size::XSmall)
                                .label("View in Threads")
                                .on_click(move |_, window, cx| {
                                    cb(rid_threads.clone(), window, cx);
                                }),
                        )
                    },
                ),
        )
        .when(view_only, |col| {
            col.child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child("View access: you can comment on this item's thread."),
            )
        });

    if all_comments.is_empty() {
        section = section.child(
            div()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child("No comments on this item yet."),
        );
    } else {
        for (author, body) in &all_comments {
            section = section.child(
                v_flex()
                    .gap_0p5()
                    .p_2()
                    .rounded_md()
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.secondary.opacity(0.3))
                    .child(
                        div()
                            .text_xs()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(author.clone()),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(body.clone()),
                    ),
            );
        }
    }

    if let Some(input) = state.comment_input.clone() {
        let input_send = input.clone();
        let draft_val = input.read(cx).value().to_string();
        // Inline `@mention` autocomplete (`F-COLLAB-251`) when typing `@<query>` at the end.
        let mention_matches: Vec<(String, String, slackless_core::types::UserId)> = draft_val
            .rsplit_once('@')
            .filter(|(before, token)| {
                (before.is_empty()
                    || before
                        .chars()
                        .last()
                        .is_some_and(|c| c.is_whitespace() || c == '('))
                    && !token.contains(char::is_whitespace)
            })
            .map(|(_, token)| {
                let q = token.to_ascii_lowercase();
                fixtures
                    .people()
                    .filter(|u| !u.deleted && !u.is_bot)
                    .filter(|u| {
                        q.is_empty()
                            || u.name.to_ascii_lowercase().contains(&q)
                            || u.display_name().to_ascii_lowercase().contains(&q)
                    })
                    .take(5)
                    .map(|u| (u.display_name().to_owned(), u.name.clone(), u.id.clone()))
                    .collect()
            })
            .unwrap_or_default();
        let key_esc = list_key.to_owned();
        section = section
            .child(
                div()
                    .w_full()
                    .capture_action(move |_: &Escape, window, cx| {
                        mutate_panel(&key_esc, |s| s.comment_input = None, window, cx);
                        focus_list_root(&key_esc, window, cx);
                        cx.stop_propagation();
                    })
                    .child(crate::preferences::text_input_box(&input, true, cx)),
            )
            .when(!mention_matches.is_empty(), |col| {
                let mut picks = v_flex()
                    .gap_0p5()
                    .p_1()
                    .rounded_md()
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.popover);
                for (ix, (disp, handle, uid)) in mention_matches.into_iter().enumerate() {
                    let input_pick = input.clone();
                    let draft_base = draft_val.clone();
                    let handle_insert = handle.clone();
                    picks = picks.child(
                        h_flex()
                            .id(("list-comment-mention", ix))
                            .debug_selector(|| format!("list-comment-mention-{ix}"))
                            .items_center()
                            .gap_1p5()
                            .px_2()
                            .py_1()
                            .rounded_sm()
                            .cursor_pointer()
                            .text_xs()
                            .hover(|el| el.bg(theme.accent))
                            .child(crate::avatars::user_chip(fixtures, &uid, 18.))
                            .child(div().font_weight(FontWeight::SEMIBOLD).child(disp))
                            .child(
                                div()
                                    .text_color(theme.muted_foreground)
                                    .child(format!("@{handle}")),
                            )
                            .on_click(move |_, window, cx| {
                                let next = match draft_base.rsplit_once('@') {
                                    Some((prefix, _)) => format!("{prefix}@{handle_insert} "),
                                    None => format!("{draft_base}@{handle_insert} "),
                                };
                                input_pick.update(cx, |st, cx| st.set_value(next, window, cx));
                                window.refresh();
                            }),
                    );
                }
                col.child(picks)
            })
            .child(
                h_flex().justify_end().child(
                    Button::new("list-item-comment-post")
                        .debug_selector(|| "list-item-comment-post".to_owned())
                        .primary()
                        .with_size(Size::XSmall)
                        .label("Post comment")
                        .on_click(move |_, window, cx| {
                            let text = input_send.read(cx).value().trim().to_owned();
                            if text.is_empty() {
                                return;
                            }
                            input_send.update(cx, |st, cx| st.set_value(String::new(), window, cx));
                            let rid = rid_post.clone();
                            mutate_panel(
                                &key_post,
                                |s| {
                                    s.local_comments
                                        .entry(rid.clone())
                                        .or_default()
                                        .push(("You".to_owned(), text.clone()));
                                },
                                window,
                                cx,
                            );
                            if let Some(cb) = &post_comment_cb {
                                cb(rid, text, window, cx);
                            }
                        }),
                ),
            );
    } else {
        section = section.child(
            Button::new("list-item-comment-add")
                .debug_selector(|| "list-item-comment-add".to_owned())
                .outline()
                .with_size(Size::XSmall)
                .icon(IconName::MessageSquare)
                .label("Add comment")
                .on_click(move |_, window, cx| {
                    let input = cx.new(|cx| {
                        TextareaState::new(window, cx)
                            .placeholder("Write a comment on this item…")
                            .auto_grow(1, 3)
                    });
                    cx.subscribe(&input, |_, event: &InputEvent, cx| {
                        if let InputEvent::Change = event {
                            cx.refresh_windows();
                        }
                    })
                    .detach();
                    let focus_input = input.clone();
                    mutate_panel(&key_open, |s| s.comment_input = Some(input), window, cx);
                    focus_input.read(cx).focus_handle(cx).focus(window, cx);
                }),
        );
    }

    section
}

pub(super) fn export_file(
    content: String,
    suggested: String,
    format_label: &'static str,
    window: &mut Window,
    cx: &mut App,
) {
    let dir = slackless_platform::paths::downloads_dir()
        .filter(|p| p.is_dir())
        .unwrap_or_else(|| std::path::PathBuf::from("."));
    let receiver = cx.prompt_for_new_path(&dir, Some(&suggested));
    window
        .spawn(cx, async move |cx| {
            let Ok(Ok(Some(path))) = receiver.await else {
                return;
            };
            let write_path = path.clone();
            let result = cx
                .background_executor()
                .spawn(async move { std::fs::write(&write_path, content) })
                .await;
            let _ = cx.update(|window, cx| match result {
                Ok(()) => crate::actions::notify(
                    "List exported",
                    format!("Saved {format_label} to {}", path.display()),
                    window,
                    cx,
                ),
                Err(err) => crate::actions::notify("Export failed", err.to_string(), window, cx),
            });
        })
        .detach();
}

#[cfg(test)]
mod tests {
    use super::*;
    use slackless_core::api::{SlackListColumn, SlackListRow};

    #[test]
    fn numeric_column_sort_implements_strict_weak_order_with_mixed_values() {
        let fixtures = crate::fixtures::load();
        let col = SlackListColumn {
            id: "col_amt".into(),
            key: "amount".into(),
            name: "Amount".into(),
            kind: "currency".into(),
            is_primary: false,
            choices: vec![],
        };
        let values = [
            Some(SlackListCellValue::Number("2".into())),
            Some(SlackListCellValue::Number("10".into())),
            Some(SlackListCellValue::Number("-3.5".into())),
            Some(SlackListCellValue::Text("15 USD".into())),
            Some(SlackListCellValue::Text("15x".into())),
            Some(SlackListCellValue::Text("NaN".into())),
            Some(SlackListCellValue::Text("inf".into())),
            Some(SlackListCellValue::Empty),
            None,
        ];

        // Verify antisymmetry and transitivity across every triple.
        for a in &values {
            for b in &values {
                let ab = compare_cells(a.as_ref(), b.as_ref(), &col, &fixtures);
                let ba = compare_cells(b.as_ref(), a.as_ref(), &col, &fixtures);
                assert_eq!(ab, ba.reverse(), "antisymmetry failed for {a:?} vs {b:?}");
                for c in &values {
                    let bc = compare_cells(b.as_ref(), c.as_ref(), &col, &fixtures);
                    let ac = compare_cells(a.as_ref(), c.as_ref(), &col, &fixtures);
                    if ab == std::cmp::Ordering::Less && bc == std::cmp::Ordering::Less {
                        assert_eq!(
                            ac,
                            std::cmp::Ordering::Less,
                            "transitivity failed for {a:?} < {b:?} < {c:?}"
                        );
                    }
                }
            }
        }

        // End-to-end `filter_and_sort_rows` sorts finite numbers before non-numeric text cleanly.
        let rows: Vec<SlackListRow> = values
            .iter()
            .enumerate()
            .map(|(ix, cell)| {
                let mut cells = std::collections::HashMap::new();
                if let Some(c) = cell.clone() {
                    cells.insert(col.id.clone(), c);
                }
                SlackListRow {
                    id: format!("R{ix}"),
                    cells,
                }
            })
            .collect();
        let data = SlackListData {
            file_id: "F1".into(),
            title: "Budget".into(),
            description: String::new(),
            columns: vec![col],
            rows,
        };
        let asc = filter_and_sort_rows(&data, &fixtures, "", Some((0, true)));
        // First 3 sorted entries are -3.5 (ix 2), 2 (ix 0), 10 (ix 1).
        assert_eq!(&asc[..3], &[2, 0, 1]);
        let desc = filter_and_sort_rows(&data, &fixtures, "", Some((0, false)));
        assert_eq!(&desc[desc.len() - 3..], &[1, 0, 2]);
    }

    #[gpui_kit::gpui::test]
    fn set_record_comments_prunes_confirmed_optimistic_comments_without_duplicating(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(|cx| {
            clear_ui_store(cx);
            // Seed an initial server comment and two optimistic local comments: one distinct
            // ("Ship it") and one matching an existing server comment ("+1").
            set_record_comments("F0LIST1", "Rec01", vec![("Bob".into(), "+1".into())], cx);
            let panel = cx
                .default_global::<ListUiStore>()
                .panels
                .entry("F0LIST1".to_owned())
                .or_default();
            panel.local_comments.insert(
                "Rec01".to_owned(),
                vec![
                    ("You".to_owned(), "Ship it".to_owned()),
                    ("You".to_owned(), "+1".to_owned()),
                    ("You".to_owned(), "Still pending".to_owned()),
                ],
            );

            // A stale reload containing only the original "+1" must keep all 3 optimistic comments.
            set_record_comments("F0LIST1", "Rec01", vec![("Bob".into(), "+1".into())], cx);
            assert_eq!(
                panel_state("F0LIST1", cx)
                    .local_comments
                    .get("Rec01")
                    .cloned()
                    .unwrap_or_default()
                    .len(),
                3
            );

            // Once the server returns "Ship it" and the second "+1", those two are pruned while
            // the unconfirmed "Still pending" remains — no duplicates.
            set_record_comments(
                "F0LIST1",
                "Rec01",
                vec![
                    ("Bob".into(), "+1".into()),
                    ("Alice".into(), "  Ship it  ".into()),
                    ("Alice".into(), "+1".into()),
                ],
                cx,
            );
            assert_eq!(
                record_comments("F0LIST1", "Rec01", cx).len(),
                3,
                "server comments stored"
            );
            assert_eq!(
                panel_state("F0LIST1", cx)
                    .local_comments
                    .get("Rec01")
                    .cloned(),
                Some(vec![("You".to_owned(), "Still pending".to_owned())]),
                "only unconfirmed optimistic comment should remain"
            );

            // Final reload confirms "Still pending" and removes the empty local_comments entry.
            set_record_comments(
                "F0LIST1",
                "Rec01",
                vec![
                    ("Bob".into(), "+1".into()),
                    ("Alice".into(), "Ship it".into()),
                    ("Alice".into(), "+1".into()),
                    ("Alice".into(), "Still pending".into()),
                ],
                cx,
            );
            assert!(
                !panel_state("F0LIST1", cx)
                    .local_comments
                    .contains_key("Rec01"),
                "confirmed local comments must not duplicate after server reload"
            );
        });
    }

    #[gpui_kit::gpui::test]
    fn resolve_record_comment_target_uses_loaded_root_and_falls_back_when_absent(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(|cx| {
            clear_ui_store(cx);
            let fallback_channel = slackless_core::api::list_comment_channel_id("F0LIST1");
            // Before any comments load, falls back to synthetic (list_comment_channel_id, "{lid}-{rid}").
            assert_eq!(
                resolve_record_comment_target("F0LIST1", "Rec01", cx),
                (fallback_channel.clone(), Ts::from("F0LIST1-Rec01"))
            );

            // Unsorted messages with a real root in C_REAL at ts=1700.1.
            let reply = Message {
                channel: Some(ChannelId::from("C_REAL")),
                ts: Ts::from("1700.2"),
                thread_ts: Some(Ts::from("1700.1")),
                text: "Second".into(),
                ..Default::default()
            };
            let root = Message {
                channel: Some(ChannelId::from("C_REAL")),
                ts: Ts::from("1700.1"),
                text: "First".into(),
                ..Default::default()
            };
            let target = derive_record_comment_target("F0LIST1", &[reply, root]);
            assert_eq!(
                target,
                Some((ChannelId::from("C_REAL"), Ts::from("1700.1")))
            );
            set_record_comment_target("F0LIST1", "Rec01", target, cx);
            assert_eq!(
                resolve_record_comment_target("F0LIST1", "Rec01", cx),
                (ChannelId::from("C_REAL"), Ts::from("1700.1"))
            );

            // Root with no channel uses list_comment_channel_id while keeping real ts.
            let root_no_ch = Message {
                ts: Ts::from("1700.5"),
                text: "No channel".into(),
                ..Default::default()
            };
            let no_ch_target = derive_record_comment_target("F0LIST1", &[root_no_ch]);
            assert_eq!(
                no_ch_target,
                Some((fallback_channel.clone(), Ts::from("1700.5")))
            );

            // Empty comment list clears any stored target and restores fallback.
            set_record_comment_target(
                "F0LIST1",
                "Rec01",
                derive_record_comment_target("F0LIST1", &[]),
                cx,
            );
            assert_eq!(
                resolve_record_comment_target("F0LIST1", "Rec01", cx),
                (fallback_channel, Ts::from("F0LIST1-Rec01"))
            );
        });
    }

    #[test]
    fn validate_and_parse_cell_input_rejects_invalid_typed_values_and_accepts_valid_ones() {
        // Number / rating / currency columns reject non-numeric and non-finite inputs.
        for kind in ["number", "rating", "currency"] {
            assert!(validate_and_parse_cell_input(kind, "abc").is_err());
            assert!(validate_and_parse_cell_input(kind, "NaN").is_err());
            assert!(validate_and_parse_cell_input(kind, "inf").is_err());
            assert!(validate_and_parse_cell_input(kind, "-inf").is_err());
            assert!(matches!(
                validate_and_parse_cell_input(kind, "42.5"),
                Ok(ListCellInputValue::Number(ref nums)) if nums == &[42.5]
            ));
            assert!(matches!(
                validate_and_parse_cell_input(kind, "   "),
                Ok(ListCellInputValue::Clear)
            ));
        }

        // Date columns require valid calendar YYYY-MM-DD dates (including leap-year check).
        for kind in ["date", "todo_due_date", "due_date"] {
            assert!(validate_and_parse_cell_input(kind, "not-a-date").is_err());
            assert!(validate_and_parse_cell_input(kind, "2026-13-01").is_err());
            assert!(validate_and_parse_cell_input(kind, "2026-02-29").is_err());
            assert!(validate_and_parse_cell_input(kind, "2026-1-5").is_err());
            assert!(matches!(
                validate_and_parse_cell_input(kind, "2024-02-29"),
                Ok(ListCellInputValue::Date(ref d)) if d == &["2024-02-29"]
            ));
            assert!(matches!(
                validate_and_parse_cell_input(kind, "2026-12-31"),
                Ok(ListCellInputValue::Date(ref d)) if d == &["2026-12-31"]
            ));
            assert!(matches!(
                validate_and_parse_cell_input(kind, ""),
                Ok(ListCellInputValue::Date(ref d)) if d.is_empty()
            ));
        }

        // Link columns only allow valid http:// or https:// URLs.
        assert!(validate_and_parse_cell_input("link", "javascript:alert(1)").is_err());
        assert!(validate_and_parse_cell_input("link", "file:///etc/passwd").is_err());
        assert!(validate_and_parse_cell_input("link", "ftp://example.com").is_err());
        assert!(validate_and_parse_cell_input("link", "https://").is_err());
        assert!(matches!(
            validate_and_parse_cell_input("link", "https://example.com/spec"),
            Ok(ListCellInputValue::Link { ref url, display_name: None })
                if url == "https://example.com/spec"
        ));
        assert!(matches!(
            validate_and_parse_cell_input("link", "http://localhost:8080/ok"),
            Ok(ListCellInputValue::Link { ref url, display_name: None })
                if url == "http://localhost:8080/ok"
        ));
        assert!(matches!(
            validate_and_parse_cell_input("link", ""),
            Ok(ListCellInputValue::Clear)
        ));

        // Plain text accepts arbitrary strings and clears when blank/whitespace.
        assert!(matches!(
            validate_and_parse_cell_input("text", "  hello world  "),
            Ok(ListCellInputValue::Text(ref s)) if s == "hello world"
        ));
        assert!(matches!(
            validate_and_parse_cell_input("text", "   "),
            Ok(ListCellInputValue::Clear)
        ));
        assert!(matches!(
            validate_and_parse_cell_input("text", ""),
            Ok(ListCellInputValue::Clear)
        ));
    }

    #[test]
    fn cells_equivalent_normalizes_empty_text_false_checkbox_and_rating_stars() {
        // Unchecked checkboxes and empty text strings normalize to None/Empty.
        assert!(cells_equivalent(
            None,
            Some(&SlackListCellValue::Checkbox(false))
        ));
        assert!(cells_equivalent(
            Some(&SlackListCellValue::Empty),
            Some(&SlackListCellValue::Checkbox(false))
        ));
        assert!(!cells_equivalent(
            None,
            Some(&SlackListCellValue::Checkbox(true))
        ));
        assert!(cells_equivalent(
            None,
            Some(&SlackListCellValue::Text(String::new()))
        ));
        assert!(cells_equivalent(
            Some(&SlackListCellValue::Empty),
            Some(&SlackListCellValue::Text(String::new()))
        ));
        assert!(!cells_equivalent(
            None,
            Some(&SlackListCellValue::Text("x".into()))
        ));

        // Rating star strings reconcile against numeric cell values symmetrically.
        let three_stars = SlackListCellValue::Text("★★★".into());
        let num_three = SlackListCellValue::Number("3".into());
        let num_three_float = SlackListCellValue::Number("3.0".into());
        let num_four = SlackListCellValue::Number("4".into());
        assert!(cells_equivalent(Some(&three_stars), Some(&num_three)));
        assert!(cells_equivalent(Some(&num_three), Some(&three_stars)));
        assert!(cells_equivalent(Some(&three_stars), Some(&num_three_float)));
        assert!(!cells_equivalent(Some(&three_stars), Some(&num_four)));
        assert!(!cells_equivalent(
            Some(&SlackListCellValue::Text("★★★☆".into())),
            Some(&num_three)
        ));
        assert!(!cells_equivalent(
            Some(&SlackListCellValue::Text("abc".into())),
            Some(&num_three)
        ));
    }

    #[test]
    fn filter_assignable_users_finds_colleagues_past_index_40() {
        use slackless_core::types::{Profile, User};

        let mut fixtures = crate::fixtures::load();
        let users: Vec<User> = (0..55)
            .map(|i| User {
                id: UserId::from(format!("U{i:03}")),
                name: format!("member_{i:02}"),
                real_name: Some(format!("Member {i:02}")),
                profile: Profile {
                    display_name: Some(format!("Colleague {i:02}")),
                    real_name: Some(format!("Member {i:02}")),
                    ..Default::default()
                },
                ..Default::default()
            })
            .collect();
        fixtures.replace_users(users);

        let all = filter_assignable_users(&fixtures, "");
        assert_eq!(all.len(), 55, "must not cap workspace users at 40");

        let found = filter_assignable_users(&fixtures, "Colleague 47");
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].0, UserId::from("U047"));
    }

    #[test]
    fn reconcile_archived_rows_set_prunes_removed_and_server_archived_rows() {
        let data = SlackListData {
            file_id: "F_REC".into(),
            title: "Sprint".into(),
            description: String::new(),
            columns: Vec::new(),
            rows: vec![
                SlackListRow {
                    id: "R_ACTIVE".into(),
                    cells: HashMap::new(),
                },
                SlackListRow {
                    id: "R_SERVER_ARCH".into(),
                    cells: HashMap::from([("archived".into(), SlackListCellValue::Checkbox(true))]),
                },
            ],
        };
        let mut archived = HashSet::from([
            "R_GONE".to_owned(),
            "R_SERVER_ARCH".to_owned(),
            "R_ACTIVE".to_owned(),
        ]);
        assert!(reconcile_archived_rows_set(&mut archived, &data));
        assert!(
            !archived.contains("R_GONE"),
            "rows absent from server reload must be pruned from archived_rows"
        );
        assert!(
            !archived.contains("R_SERVER_ARCH"),
            "rows marked archived on server must be pruned from local optimistic set"
        );
        assert!(
            archived.contains("R_ACTIVE"),
            "optimistically archived row still present as active remains tracked"
        );
        assert!(
            is_row_archived(&data.rows[1], &archived),
            "server-archived row is still recognized as archived"
        );
    }
}
