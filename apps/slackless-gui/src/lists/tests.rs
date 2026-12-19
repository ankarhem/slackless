use super::*;
use gpui_kit::gpui;
use slackless_core::api::SlackListChoice;
use std::collections::HashMap;

fn list_status(list_id: &str, cx: &App) -> Option<(bool, String)> {
    panel_state(list_id, cx).share_status
}

#[test]
fn filters_and_sorts_live_slack_list_rows() {
    let fixtures = crate::fixtures::load();
    let data = SlackListData {
        file_id: "F1".into(),
        title: "Tasks".into(),
        description: String::new(),
        columns: vec![
            SlackListColumn {
                id: "C1".into(),
                key: "task".into(),
                name: "Task".into(),
                kind: "text".into(),
                is_primary: true,
                choices: Vec::new(),
            },
            SlackListColumn {
                id: "C2".into(),
                key: "status".into(),
                name: "Status".into(),
                kind: "select".into(),
                is_primary: false,
                choices: vec![
                    SlackListChoice {
                        value: "opt_done".into(),
                        label: "Done".into(),
                        color: "green".into(),
                    },
                    SlackListChoice {
                        value: "opt_todo".into(),
                        label: "To do".into(),
                        color: "gray".into(),
                    },
                ],
            },
        ],
        rows: vec![
            SlackListRow {
                id: "R1".into(),
                cells: HashMap::from([
                    ("C1".into(), SlackListCellValue::Text("Zebra work".into())),
                    (
                        "C2".into(),
                        SlackListCellValue::Select(vec!["opt_todo".into()]),
                    ),
                ]),
            },
            SlackListRow {
                id: "R2".into(),
                cells: HashMap::from([
                    ("C1".into(), SlackListCellValue::Text("Alpha launch".into())),
                    (
                        "C2".into(),
                        SlackListCellValue::Select(vec!["opt_done".into()]),
                    ),
                ]),
            },
        ],
    };

    assert_eq!(
        filter_and_sort_rows(&data, &fixtures, "", Some((0, true))),
        vec![1, 0]
    );
    assert_eq!(
        filter_and_sort_rows(&data, &fixtures, "", Some((0, false))),
        vec![0, 1]
    );
    // Query matches resolved select choice label ("done") as well as text.
    assert_eq!(
        filter_and_sort_rows(&data, &fixtures, "done", None),
        vec![1]
    );
    assert_eq!(
        filter_and_sort_rows(&data, &fixtures, "zebra", None),
        vec![0]
    );
    let csv =
        "Task,Due,Done\r\n\"Ship \"\"v2\"\", fast\",2026-12-01,true\r\nCleanup,2026-12-05,false\n";
    let parsed = parse_csv_rows(csv);
    assert_eq!(parsed.len(), 3);
    assert_eq!(parsed[0], vec!["Task", "Due", "Done"]);
    assert_eq!(parsed[1], vec!["Ship \"v2\", fast", "2026-12-01", "true"]);
    assert_eq!(parsed[2], vec!["Cleanup", "2026-12-05", "false"]);

    // RFC 4180 CSV export resolves select labels and preserves column order.
    let mut csv_data = data.clone();
    csv_data.rows[0].cells.insert(
        "C1".into(),
        SlackListCellValue::Text("Zebra, \"quoted\" work".into()),
    );
    let csv = list_to_csv(&csv_data, &fixtures);
    assert_eq!(
        csv,
        "Task,Status\n\"Zebra, \"\"quoted\"\" work\",To do\nAlpha launch,Done\n"
    );

    // JSON export resolves select labels and preserves metadata + items (`F-COLLAB-218`).
    let json_str = list_to_json(&data, &fixtures);
    let parsed: crate::blockkit::serde_json::Value =
        crate::blockkit::serde_json::from_str(&json_str).expect("valid JSON");
    assert_eq!(parsed["title"], "Tasks");
    assert_eq!(parsed["items"][0]["Task"], "Zebra work");
    assert_eq!(parsed["items"][0]["Status"][0], "To do");
    assert_eq!(parsed["items"][1]["Status"][0], "Done");

    // Board lane grouping partitions rows by the first select column (`F-COLLAB-235`, `F-COLLAB-237`).
    let lanes = group_live_rows(&data, &[0, 1]);
    assert_eq!(lanes.len(), 2);
    assert_eq!(lanes[0].0, "Done");
    assert_eq!(lanes[0].2, vec![1]);
    assert_eq!(lanes[1].0, "To do");
    assert_eq!(lanes[1].2, vec![0]);
}

#[test]
fn map_csv_row_to_cells_handles_types_fallbacks_and_empty_values() {
    let cols = vec![
        ("C_TITLE".into(), "Task".into(), "text".into()),
        ("C_DONE".into(), "Done".into(), "checkbox".into()),
        ("C_DUE".into(), "Due".into(), "due_date".into()),
        ("C_POINTS".into(), "Points".into(), "number".into()),
        ("C_STARS".into(), "Rating".into(), "rating".into()),
        ("C_BUDGET".into(), "Budget".into(), "currency".into()),
        ("C_URL".into(), "Spec".into(), "link".into()),
    ];
    let headers: Vec<String> = vec![
        "TitleMismatch".into(), // col 0 falls back to primary_ix
        "DONE".into(),          // case-insensitive match
        "due".into(),
        "Points".into(),
        "Rating".into(),
        "Budget".into(),
        "spec".into(),
        "UnknownCol".into(),
    ];
    let values: Vec<String> = vec![
        "  Ship release  ".into(),
        "YES".into(),
        "2026-12-15".into(),
        "3.5".into(),
        "not-a-num".into(), // falls back to Text
        "100".into(),
        "https://example.com/spec".into(),
        "ignored".into(),
    ];

    let cells = map_csv_row_to_cells(&headers, &values, &cols, 0);
    assert_eq!(cells.len(), 7);
    assert_eq!(cells[0].column_id, "C_TITLE");
    assert!(matches!(&cells[0].value, ListCellInputValue::Text(s) if s == "Ship release"));
    assert_eq!(cells[1].column_id, "C_DONE");
    assert!(matches!(cells[1].value, ListCellInputValue::Checkbox(true)));
    assert_eq!(cells[2].column_id, "C_DUE");
    assert!(matches!(&cells[2].value, ListCellInputValue::Date(d) if d == &["2026-12-15"]));
    assert_eq!(cells[3].column_id, "C_POINTS");
    assert!(matches!(&cells[3].value, ListCellInputValue::Number(n) if n == &[3.5]));
    assert_eq!(cells[4].column_id, "C_STARS");
    assert!(matches!(&cells[4].value, ListCellInputValue::Text(s) if s == "not-a-num"));
    assert_eq!(cells[5].column_id, "C_BUDGET");
    assert!(matches!(&cells[5].value, ListCellInputValue::Number(n) if n == &[100.0]));
    assert_eq!(cells[6].column_id, "C_URL");
    assert!(matches!(
        &cells[6].value,
        ListCellInputValue::Link { url, display_name: None } if url == "https://example.com/spec"
    ));

    // Checkbox false variants and skipping empty/whitespace values
    let values2: Vec<String> = vec!["   ".into(), "no".into(), "".into()];
    let cells2 = map_csv_row_to_cells(&headers, &values2, &cols, 0);
    assert_eq!(cells2.len(), 1);
    assert_eq!(cells2[0].column_id, "C_DONE");
    assert!(matches!(
        cells2[0].value,
        ListCellInputValue::Checkbox(false)
    ));
}

#[test]
fn parse_csv_rows_handles_embedded_newlines_blank_lines_and_trailing_field() {
    let input = "A,B\n\n  ,  \n\"line1\nline2\",\"val\"\"2\"\r\nlast1,last2";
    let rows = parse_csv_rows(input);
    assert_eq!(
        rows,
        vec![
            vec!["A", "B"],
            vec!["line1\nline2", "val\"2"],
            vec!["last1", "last2"],
        ]
    );
    assert!(parse_csv_rows("").is_empty());
    assert!(parse_csv_rows("\n\r\n   \n").is_empty());
    // Trailing empty field after comma on last line without newline
    assert_eq!(parse_csv_rows("a,b,"), vec![vec!["a", "b", ""]]);
}

#[test]
fn cell_sort_key_covers_all_variants_and_sanitize_filename_cleans_names() {
    let fixtures = crate::fixtures::load();
    let col = SlackListColumn {
        id: "C1".into(),
        key: "k".into(),
        name: "Col".into(),
        kind: "select".into(),
        is_primary: false,
        choices: vec![SlackListChoice {
            value: "opt_a".into(),
            label: "In Progress".into(),
            color: "blue".into(),
        }],
    };
    assert_eq!(cell_sort_key(None, &col, &fixtures), "");
    assert_eq!(
        cell_sort_key(Some(&SlackListCellValue::Empty), &col, &fixtures),
        ""
    );
    assert_eq!(
        cell_sort_key(
            Some(&SlackListCellValue::Text("Hello".into())),
            &col,
            &fixtures
        ),
        "hello"
    );
    assert_eq!(
        cell_sort_key(
            Some(&SlackListCellValue::Date("2026-01-02".into())),
            &col,
            &fixtures
        ),
        "2026-01-02"
    );
    assert_eq!(
        cell_sort_key(
            Some(&SlackListCellValue::Number("42".into())),
            &col,
            &fixtures
        ),
        "42"
    );
    assert_eq!(
        cell_sort_key(
            Some(&SlackListCellValue::Link {
                label: "Docs".into(),
                url: "https://example.com".into(),
            }),
            &col,
            &fixtures
        ),
        "docs"
    );
    assert_eq!(
        cell_sort_key(Some(&SlackListCellValue::Checkbox(true)), &col, &fixtures),
        "1"
    );
    assert_eq!(
        cell_sort_key(Some(&SlackListCellValue::Checkbox(false)), &col, &fixtures),
        "0"
    );
    let user_id = fixtures.people().next().unwrap().id.clone();
    let expected_user = fixtures.user_name(&user_id).to_lowercase();
    assert_eq!(
        cell_sort_key(
            Some(&SlackListCellValue::Users(vec![user_id])),
            &col,
            &fixtures
        ),
        expected_user
    );
    assert_eq!(
        cell_sort_key(
            Some(&SlackListCellValue::Select(vec![
                "opt_a".into(),
                "OptUnknown".into(),
            ])),
            &col,
            &fixtures
        ),
        "in progress, optunknown"
    );

    assert_eq!(
        sanitize_filename("Q4 / Launch: Plan*"),
        "Q4 _ Launch_ Plan_"
    );
    assert_eq!(sanitize_filename("  valid-name_1  "), "valid-name_1");
    assert_eq!(sanitize_filename("   "), "slack-list");
    assert_eq!(sanitize_filename(""), "slack-list");
}

#[test]
fn group_live_rows_handles_uncategorized_unknown_options_and_no_select_column() {
    // 1. No select column -> single "All items" lane.
    let no_select = SlackListData {
        file_id: "F1".into(),
        title: "Plain".into(),
        description: String::new(),
        columns: vec![SlackListColumn {
            id: "C1".into(),
            key: "task".into(),
            name: "Task".into(),
            kind: "text".into(),
            is_primary: true,
            choices: Vec::new(),
        }],
        rows: vec![
            SlackListRow {
                id: "R1".into(),
                cells: HashMap::new(),
            },
            SlackListRow {
                id: "R2".into(),
                cells: HashMap::new(),
            },
        ],
    };
    let lanes = group_live_rows(&no_select, &[0, 1]);
    assert_eq!(lanes, vec![("All items".into(), "gray".into(), vec![0, 1])]);

    // 2. Select column with missing value -> "Uncategorized" lane + unknown choice creates ad-hoc lane.
    let with_uncat = SlackListData {
        file_id: "F2".into(),
        title: "Board".into(),
        description: String::new(),
        columns: vec![SlackListColumn {
            id: "C2".into(),
            key: "status".into(),
            name: "Status".into(),
            kind: "select".into(),
            is_primary: false,
            choices: vec![SlackListChoice {
                value: "done".into(),
                label: "Done".into(),
                color: "green".into(),
            }],
        }],
        rows: vec![
            SlackListRow {
                id: "R1".into(),
                cells: HashMap::new(),
            },
            SlackListRow {
                id: "R2".into(),
                cells: HashMap::from([(
                    "C2".into(),
                    SlackListCellValue::Select(vec!["custom_opt".into()]),
                )]),
            },
        ],
    };
    let lanes = group_live_rows(&with_uncat, &[0, 1]);
    assert_eq!(lanes.len(), 3);
    assert_eq!(lanes[0], ("Done".into(), "green".into(), vec![]));
    assert_eq!(lanes[1], ("custom_opt".into(), "gray".into(), vec![1]));
    assert_eq!(lanes[2], ("Uncategorized".into(), "gray".into(), vec![0]));
}

#[test]
fn subtask_archiving_and_view_level_archive_helpers_work_cleanly() {
    let data = SlackListData {
        file_id: "F_ARCH".into(),
        title: "Sprint".into(),
        description: String::new(),
        columns: vec![
            SlackListColumn {
                id: "C_TITLE".into(),
                key: "task".into(),
                name: "Task".into(),
                kind: "text".into(),
                is_primary: true,
                choices: Vec::new(),
            },
            SlackListColumn {
                id: "C_DONE".into(),
                key: "completed".into(),
                name: "Done".into(),
                kind: "checkbox".into(),
                is_primary: false,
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
                        value: "opt_done".into(),
                        label: "Done".into(),
                        color: "green".into(),
                    },
                    SlackListChoice {
                        value: "opt_wip".into(),
                        label: "In progress".into(),
                        color: "blue".into(),
                    },
                ],
            },
        ],
        rows: vec![
            SlackListRow {
                id: "R_PARENT".into(),
                cells: HashMap::from([
                    ("C_TITLE".into(), SlackListCellValue::Text("Ship v2".into())),
                    ("C_DONE".into(), SlackListCellValue::Checkbox(false)),
                    (
                        "C_STATUS".into(),
                        SlackListCellValue::Select(vec!["opt_wip".into()]),
                    ),
                ]),
            },
            SlackListRow {
                id: "R_SUB1".into(),
                cells: HashMap::from([
                    (
                        "C_TITLE".into(),
                        SlackListCellValue::Text("Subtask A".into()),
                    ),
                    (
                        "parent_record_id".into(),
                        SlackListCellValue::Text("R_PARENT".into()),
                    ),
                    ("C_DONE".into(), SlackListCellValue::Checkbox(true)),
                ]),
            },
            SlackListRow {
                id: "R_DONE_SEL".into(),
                cells: HashMap::from([
                    ("C_TITLE".into(), SlackListCellValue::Text("Docs".into())),
                    (
                        "C_STATUS".into(),
                        SlackListCellValue::Select(vec!["opt_done".into()]),
                    ),
                ]),
            },
        ],
    };

    // Subtask detection & parent lookup (`F-COLLAB-256`)
    assert!(!is_subtask_row(&data.rows[0], &data.columns));
    assert!(is_subtask_row(&data.rows[1], &data.columns));
    assert_eq!(
        subtask_parent_id(&data.rows[1], &data.columns).as_deref(),
        Some("R_PARENT")
    );

    let mut archived = HashSet::new();
    assert_eq!(
        subtask_rows_for_parent(&data, "R_PARENT", &archived, false),
        vec![1]
    );

    // Completed rows detected by either checkbox or Done select option (`F-COLLAB-257`)
    assert!(!is_row_completed(&data.rows[0], &data.columns));
    assert!(is_row_completed(&data.rows[1], &data.columns));
    assert!(is_row_completed(&data.rows[2], &data.columns));
    assert_eq!(
        completed_row_ids(&data, &archived),
        vec!["R_SUB1".to_owned(), "R_DONE_SEL".to_owned()]
    );

    // Archiving a subtask removes it from active view & parent subtask list unless show_archived is true
    archived.insert("R_SUB1".to_owned());
    assert!(subtask_rows_for_parent(&data, "R_PARENT", &archived, false).is_empty());
    assert_eq!(
        subtask_rows_for_parent(&data, "R_PARENT", &archived, true),
        vec![1]
    );
    assert_eq!(
        filter_archived_rows(vec![0, 1, 2], &data, &archived, false),
        vec![0, 2]
    );
    assert_eq!(
        filter_archived_rows(vec![0, 1, 2], &data, &archived, true),
        vec![0, 1, 2]
    );
    assert_eq!(
        completed_row_ids(&data, &archived),
        vec!["R_DONE_SEL".to_owned()]
    );
}

#[gpui::test]
fn list_share_drawer_and_ui_store_round_trip(cx: &mut gpui::TestAppContext) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::theme::init(cx);

        let meta = ListMeta {
            file_id: "F0SHARE".into(),
            title: "Launch Tracker".into(),
            permalink: Some("https://acme.slack.com/lists/T1/F0SHARE".into()),
            editable: true,
            access: Some("owner".into()),
            org_or_workspace_access: Some("read".into()),
            editors: vec![UserId::from("U0ME")],
            shared_channels: vec![ChannelId::from("C0ENG")],
            row_count: Some(12),
            row_count_limit: Some(5000),
            over_row_maximum: false,
            comment_channel_id: ChannelId::from("C0SHARE"),
            ..Default::default()
        };
        set_list_meta("F0SHARE", meta.clone(), cx);
        assert_eq!(list_meta("F0SHARE", cx), Some(meta));

        set_list_status("F0SHARE", false, "Shared with #engineering".into(), cx);
        assert_eq!(
            list_status("F0SHARE", cx),
            Some((false, "Shared with #engineering".to_owned()))
        );
        // Subsequent client-side validation error replaces prior server status cleanly (never shadowed).
        cx.default_global::<ListUiStore>()
            .panels
            .entry("F0SHARE".to_owned())
            .or_default()
            .share_status = Some((true, "Enter at least one channel or user ID.".into()));
        assert_eq!(
            panel_state("F0SHARE", cx).share_status,
            Some((true, "Enter at least one channel or user ID.".to_owned()))
        );
        assert_eq!(
            list_status("F0SHARE", cx),
            Some((true, "Enter at least one channel or user ID.".to_owned()))
        );
        // And a subsequent server response replaces the client-side error.
        set_list_status("F0SHARE", false, "Access updated".into(), cx);
        assert_eq!(
            panel_state("F0SHARE", cx).share_status,
            Some((false, "Access updated".to_owned()))
        );

        let data = SlackListData {
            file_id: "F0SHARE".into(),
            title: "Launch Tracker".into(),
            description: String::new(),
            columns: vec![SlackListColumn {
                id: "C1".into(),
                key: "task".into(),
                name: "Task".into(),
                kind: "text".into(),
                is_primary: true,
                choices: Vec::new(),
            }],
            rows: vec![
                SlackListRow {
                    id: "RecA".into(),
                    cells: HashMap::new(),
                },
                SlackListRow {
                    id: "RecB".into(),
                    cells: HashMap::new(),
                },
            ],
        };
        select_list_record("F0SHARE", "RecB", &data, cx);
        assert_eq!(
            panel_state("F0SHARE", cx).selected_record_id.as_deref(),
            Some("RecB")
        );
        // Prepending a new row must NOT shift the open selection away from RecB.
        let mut reordered = data.clone();
        reordered.rows.insert(
            0,
            SlackListRow {
                id: "RecNew".into(),
                cells: HashMap::new(),
            },
        );
        let sel = panel_state("F0SHARE", cx).selected_record_id;
        assert_eq!(
            sel.as_deref()
                .and_then(|id| reordered.rows.iter().find(|r| r.id == id))
                .map(|r| r.id.as_str()),
            Some("RecB"),
            "selected record must stay locked by record ID across row insertions/reorders"
        );

        select_fixture_record("fix_2", cx);
        assert_eq!(
            panel_state("fixture", cx).selected_record_id.as_deref(),
            Some("fix_2")
        );

        // Render live_list_view with share drawer open across all three share tabs.
        let fixtures = crate::fixtures::load();
        for tab in [
            ListShareTab::Share,
            ListShareTab::Access,
            ListShareTab::Settings,
        ] {
            cx.default_global::<ListUiStore>()
                .panels
                .entry("F0SHARE".to_owned())
                .or_default()
                .share_open = true;
            cx.default_global::<ListUiStore>()
                .panels
                .entry("F0SHARE".to_owned())
                .or_default()
                .share_tab = tab;
            let _ = live_list_view(
                Some(&Ok(data.clone())),
                &fixtures,
                "",
                None,
                None,
                ListActions::default(),
                cx,
            );
        }
    });
}

#[test]
fn numeric_sorting_fixture_ids_share_tokens_and_oob_grouping_hold_invariants() {
    let fixtures = crate::fixtures::load();
    let data = SlackListData {
        file_id: "F_NUM".into(),
        title: "Scores".into(),
        description: String::new(),
        columns: vec![
            SlackListColumn {
                id: "C_NUM".into(),
                key: "score".into(),
                name: "Score".into(),
                kind: "number".into(),
                is_primary: true,
                choices: Vec::new(),
            },
            SlackListColumn {
                id: "C_SEL".into(),
                key: "status".into(),
                name: "Status".into(),
                kind: "select".into(),
                is_primary: false,
                choices: vec![SlackListChoice {
                    value: "open".into(),
                    label: "Open".into(),
                    color: "blue".into(),
                }],
            },
        ],
        rows: vec![
            SlackListRow {
                id: "fix_1".into(),
                cells: HashMap::from([("C_NUM".into(), SlackListCellValue::Number("100".into()))]),
            },
            SlackListRow {
                id: "fix_2".into(),
                cells: HashMap::from([("C_NUM".into(), SlackListCellValue::Number("2".into()))]),
            },
            SlackListRow {
                id: "fix_5".into(),
                cells: HashMap::from([("C_NUM".into(), SlackListCellValue::Number("10".into()))]),
            },
            SlackListRow {
                id: "fix_3".into(),
                cells: HashMap::from([("C_NUM".into(), SlackListCellValue::Number("-5".into()))]),
            },
        ],
    };

    // Numeric sorting orders -5 < 2 < 10 < 100 (not lexicographical "10", "100", "2").
    assert_eq!(
        filter_and_sort_rows(&data, &fixtures, "", Some((0, true))),
        vec![3, 1, 2, 0]
    );
    assert_eq!(
        filter_and_sort_rows(&data, &fixtures, "", Some((0, false))),
        vec![0, 2, 1, 3]
    );

    // `next_fixture_row_id` never collides with existing `fix_5` even when len == 4.
    assert_eq!(fixture::next_fixture_row_id(&data.rows), "fix_6");

    // `group_live_rows` ignores out-of-bounds indices without panicking.
    let lanes = group_live_rows(&data, &[0, 99]);
    assert_eq!(lanes.len(), 2);
    assert_eq!(lanes[1].0, "Uncategorized");
    assert_eq!(lanes[1].2, vec![0]);

    // `append_share_target_token` must NOT treat `#C010` as already containing `#C01`.
    assert_eq!(
        share::append_share_target_token("#C010", "#C01"),
        "#C010, #C01"
    );
    assert_eq!(
        share::append_share_target_token("#C010, #C01", "#C01"),
        "#C010, #C01"
    );
    assert_eq!(share::append_share_target_token("   ", "@U1"), "@U1");

    // `cell_input_to_value` covers Clear, empty Date/Number, and Link display fallback.
    assert_eq!(
        fixture::cell_input_to_value(ListCellInputValue::Clear),
        SlackListCellValue::Empty
    );
    assert_eq!(
        fixture::cell_input_to_value(ListCellInputValue::Date(Vec::new())),
        SlackListCellValue::Empty
    );
    assert_eq!(
        fixture::cell_input_to_value(ListCellInputValue::Number(Vec::new())),
        SlackListCellValue::Empty
    );
    assert_eq!(
        fixture::cell_input_to_value(ListCellInputValue::Link {
            url: "https://example.com".into(),
            display_name: None,
        }),
        SlackListCellValue::Link {
            label: "https://example.com".into(),
            url: "https://example.com".into(),
        }
    );
}

#[gpui::test]
fn live_list_detail_drawer_board_toolbar_and_share_tabs_emit_actions(
    cx: &mut gpui::TestAppContext,
) {
    use gpui::{Context, IntoElement, Render, Window};
    use slackless_core::types::UserId;
    use std::cell::RefCell;
    use std::rc::Rc;

    struct LiveListHost {
        data: SlackListData,
        fixtures: std::sync::Arc<crate::fixtures::Fixtures>,
        created: Rc<RefCell<Vec<usize>>>,
        archived: Rc<RefCell<Vec<String>>>,
        cell_updates: Rc<RefCell<Vec<(String, String)>>>,
        deleted: Rc<RefCell<Vec<String>>>,
    }
    impl Render for LiveListHost {
        fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let created = self.created.clone();
            let archived = self.archived.clone();
            let cell_updates = self.cell_updates.clone();
            let deleted = self.deleted.clone();
            let actions = ListActions {
                on_create_item: Some(Rc::new(move |cells, _, _| {
                    created.borrow_mut().push(cells.len());
                })),
                on_update_cell: Some(Rc::new(move |rid, cell, _, _| {
                    cell_updates.borrow_mut().push((rid, cell.column_id));
                })),
                on_archive_item: Some(Rc::new(move |id, _, _| archived.borrow_mut().push(id))),
                on_delete_item: Some(Rc::new(move |id, _, _| deleted.borrow_mut().push(id))),
                on_set_access: Some(Rc::new(|_, _, _| {})),
                on_delete_access: Some(Rc::new(|_, _, _, _| {})),
                on_load_comments: Some(Rc::new(|_, _, _| {})),
                open_browser: Some(Rc::new(|_, _| {})),
                ..Default::default()
            };
            let ok = Ok(self.data.clone());
            live_list_view(Some(&ok), &self.fixtures, "", None, None, actions, cx)
        }
    }

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });

    let fixtures = std::sync::Arc::new(crate::fixtures::load());
    let data = SlackListData {
        file_id: "F0LIST1".into(),
        title: "Launch Tracker".into(),
        description: "Release items".into(),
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
                id: "C_STATUS".into(),
                key: "status".into(),
                name: "Status".into(),
                kind: "select".into(),
                is_primary: false,
                choices: vec![SlackListChoice {
                    value: "done".into(),
                    label: "Done".into(),
                    color: "green".into(),
                }],
            },
            SlackListColumn {
                id: "C_DONE".into(),
                key: "done".into(),
                name: "Shipped".into(),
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
                id: "C_URL".into(),
                key: "url".into(),
                name: "Doc".into(),
                kind: "link".into(),
                is_primary: false,
                choices: Vec::new(),
            },
        ],
        rows: vec![SlackListRow {
            id: "Rec01".into(),
            cells: HashMap::from([
                ("C_TITLE".into(), SlackListCellValue::Text("Ship v2".into())),
                (
                    "C_STATUS".into(),
                    SlackListCellValue::Select(vec!["done".into()]),
                ),
                ("C_DONE".into(), SlackListCellValue::Checkbox(true)),
                (
                    "C_OWNER".into(),
                    SlackListCellValue::Users(vec![UserId::from("U0ALICE")]),
                ),
                (
                    "C_DUE".into(),
                    SlackListCellValue::Date("2026-12-20".into()),
                ),
                (
                    "C_URL".into(),
                    SlackListCellValue::Link {
                        label: "Spec".into(),
                        url: "https://example.com/spec".into(),
                    },
                ),
            ]),
        }],
    };

    let created: Rc<RefCell<Vec<usize>>> = Rc::new(RefCell::new(Vec::new()));
    let archived: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
    let cell_updates: Rc<RefCell<Vec<(String, String)>>> = Rc::new(RefCell::new(Vec::new()));
    let deleted: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
    let cr_in = created.clone();
    let arch_in = archived.clone();
    let upd_in = cell_updates.clone();
    let del_in = deleted.clone();
    let fx_in = fixtures.clone();
    let data_in = data.clone();
    let win = cx.open_window(
        gpui::size(gpui::px(1200.), gpui::px(1200.)),
        move |window, cx| {
            let host = cx.new(|_| LiveListHost {
                data: data_in,
                fixtures: fx_in,
                created: cr_in,
                archived: arch_in,
                cell_updates: upd_in,
                deleted: del_in,
            });
            gpui_kit::base::Root::new(host, window, cx)
        },
    );
    let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);

    // 1. Select Rec01 with comments, open add bar + detail drawer; toggle checkbox -> on_update_cell,
    //    click Share -> opens share panel, then click Archive -> on_archive_item.
    vcx.update(|window, cx| {
        set_record_comments(
            "F0LIST1",
            "Rec01",
            vec![("Alice".into(), "Ready for QA".into())],
            cx,
        );
        select_list_record("F0LIST1", "Rec01", &data, cx);
        mutate_panel(
            "F0LIST1",
            |st| {
                st.adding = true;
            },
            window,
            cx,
        );
        let _ = window.draw(cx);
    });
    let chk_pt = vcx
        .debug_bounds("list-det-chk-2")
        .expect("checkbox cell in detail drawer")
        .center();
    vcx.simulate_click(chk_pt, gpui::Modifiers::default());
    vcx.run_until_parked();
    assert_eq!(
        cell_updates.borrow().as_slice(),
        [("Rec01".to_owned(), "C_DONE".to_owned())],
        "clicking detail drawer checkbox must emit on_update_cell"
    );

    let share_pt = vcx
        .debug_bounds("list-live-detail-share")
        .expect("Share button in detail drawer")
        .center();
    vcx.simulate_click(share_pt, gpui::Modifiers::default());
    vcx.run_until_parked();
    assert!(
        vcx.read(|cx| panel_state("F0LIST1", cx).share_open),
        "clicking Share in detail drawer must open share panel"
    );
    vcx.update(|window, cx| {
        mutate_panel("F0LIST1", |st| st.share_open = false, window, cx);
        let _ = window.draw(cx);
    });

    let arch_pt = vcx
        .debug_bounds("list-live-detail-archive")
        .expect("Archive button must render inside live list detail drawer")
        .center();
    vcx.simulate_click(arch_pt, gpui::Modifiers::default());
    vcx.run_until_parked();
    assert_eq!(
        archived.borrow().as_slice(),
        ["Rec01"],
        "clicking Archive in detail drawer must invoke on_archive_item for Rec01"
    );

    // Re-select Rec01 and click Delete -> emits on_delete_item and clears selection.
    vcx.update(|window, cx| {
        select_list_record("F0LIST1", "Rec01", &data, cx);
        let _ = window.draw(cx);
    });
    let del_pt = vcx
        .debug_bounds("list-live-detail-delete")
        .expect("Delete button in detail drawer")
        .center();
    vcx.simulate_click(del_pt, gpui::Modifiers::default());
    vcx.run_until_parked();
    assert!(
        deleted.borrow().is_empty(),
        "Delete must open confirmation dialog before deleting"
    );
    vcx.simulate_keystrokes("enter");
    vcx.run_until_parked();
    assert_eq!(deleted.borrow().as_slice(), ["Rec01"]);

    // 2. Switch to Board layout & click all 3 Share panel tabs (Access / Settings / Share),
    //    asserting board view renders and each tab shows its own body control while hiding others.
    vcx.update(|window, cx| {
        mutate_panel(
            "F0LIST1",
            |st| {
                st.layout = ListLayout::Board;
                st.share_open = true;
                st.show_archived = true;
            },
            window,
            cx,
        );
        let _ = window.draw(cx);
    });
    assert!(
        vcx.debug_bounds("list-board-view").is_some(),
        "Board layout must render list-board-view"
    );
    assert!(
        vcx.debug_bounds("list-live-detail").is_none(),
        "detail drawer must remain hidden after deleting Rec01"
    );
    for (selector, expected_tab, shown_ctl, hidden_ctl) in [
        (
            "list-share-tab-Access",
            share::ListShareTab::Access,
            "list-gen-F0LIST1-view",
            "list-limit-share-F0LIST1",
        ),
        (
            "list-share-tab-Settings",
            share::ListShareTab::Settings,
            "list-limit-share-F0LIST1",
            "list-share-submit-F0LIST1",
        ),
        (
            "list-share-tab-Share",
            share::ListShareTab::Share,
            "list-share-submit-F0LIST1",
            "list-gen-F0LIST1-view",
        ),
    ] {
        let pt = vcx
            .debug_bounds(selector)
            .unwrap_or_else(|| panic!("Share tab button {selector:?} must render"))
            .center();
        vcx.simulate_click(pt, gpui::Modifiers::default());
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            assert!(
                panel_state("F0LIST1", cx).share_tab == expected_tab,
                "clicking {selector:?} must switch ListShareTab"
            );
        });
        assert!(
            vcx.debug_bounds(shown_ctl).is_some(),
            "{expected_tab:?} tab must render {shown_ctl}"
        );
        assert!(
            vcx.debug_bounds(hidden_ctl).is_none(),
            "{expected_tab:?} tab must hide {hidden_ctl}"
        );
    }

    // 3. Inline add-item bar (`render_live_add_bar`): open, type a new item title, click Add -> closes bar.
    vcx.update(|window, cx| {
        let inp = cx.new(|cx| {
            let mut st = gpui_kit::component::input::InputState::new(window, cx);
            st.set_value("Polish release checklist", window, cx);
            st
        });
        mutate_panel(
            "F0LIST1",
            |st| {
                st.share_open = false;
                st.layout = ListLayout::Table;
                st.adding = true;
                st.new_item_input = Some(inp);
            },
            window,
            cx,
        );
        let _ = window.draw(cx);
    });
    let add_save_pt = vcx
        .debug_bounds("list-live-add-save")
        .expect("inline Add button in render_live_add_bar")
        .center();
    vcx.simulate_click(add_save_pt, gpui::Modifiers::default());
    vcx.run_until_parked();
    assert!(
        vcx.read(|cx| !panel_state("F0LIST1", cx).adding),
        "clicking list-live-add-save must submit item and close inline add bar"
    );

    // 4. Detail drawer inline editors (text, date, link) + select & user dropdowns + toolbar buttons.
    vcx.update(|window, cx| {
        select_list_record("F0LIST1", "Rec01", &data, cx);
        let inp = cx.new(|cx| {
            let mut st = gpui_kit::component::input::InputState::new(window, cx);
            st.set_value("2026-12-31", window, cx);
            st
        });
        mutate_panel(
            "F0LIST1",
            |st| {
                st.editing_cell = Some(EditingCell {
                    row_id: "Rec01".into(),
                    col_id: "C_DUE".into(),
                    input: CellEditorInput::SingleLine(inp),
                    error: None,
                });
            },
            window,
            cx,
        );
        let _ = window.draw(cx);
    });
    let before_upd = cell_updates.borrow().len();
    for sel in ["list-det-sel-1", "list-det-usr-3"] {
        let pt = vcx
            .debug_bounds(sel)
            .unwrap_or_else(|| panic!("detail dropdown {sel} must render"))
            .center();
        vcx.simulate_click(pt, gpui::Modifiers::default());
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });
    }
    let save_due = vcx
        .debug_bounds("list-det-save-4")
        .expect("date cell Save button")
        .center();
    vcx.simulate_click(save_due, gpui::Modifiers::default());
    vcx.run_until_parked();
    assert!(
        cell_updates.borrow().len() > before_upd,
        "saving date cell in detail drawer must emit on_update_cell"
    );

    // Link cell editor Save + Cancel + Detail close + toolbar Add item / Toggle archived / Archive completed.
    vcx.update(|window, cx| {
        let inp = cx.new(|cx| {
            let mut st = gpui_kit::component::input::InputState::new(window, cx);
            st.set_value("https://example.com/v2", window, cx);
            st
        });
        mutate_panel(
            "F0LIST1",
            |st| {
                st.editing_cell = Some(EditingCell {
                    row_id: "Rec01".into(),
                    col_id: "C_URL".into(),
                    input: CellEditorInput::SingleLine(inp),
                    error: None,
                });
            },
            window,
            cx,
        );
        let _ = window.draw(cx);
    });
    let save_url = vcx
        .debug_bounds("list-det-save-5")
        .expect("link cell Save button")
        .center();
    vcx.simulate_click(save_url, gpui::Modifiers::default());
    let close_det = vcx
        .debug_bounds("list-live-detail-close")
        .expect("detail drawer close button")
        .center();
    vcx.simulate_click(close_det, gpui::Modifiers::default());
    let tog_arch = vcx
        .debug_bounds("list-toggle-archived")
        .expect("toggle archived button")
        .center();
    vcx.simulate_click(tog_arch, gpui::Modifiers::default());
    let add_btn = vcx
        .debug_bounds("list-live-add-item")
        .expect("toolbar Add item button")
        .center();
    vcx.simulate_click(add_btn, gpui::Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        let st = panel_state("F0LIST1", cx);
        assert!(
            st.selected_record_id.is_none(),
            "detail close must clear selection"
        );
        assert!(st.adding, "toolbar Add item must open inline add bar");
    });

    // Share panel: Share submit with valid targets, Access tab general-access buttons, Settings tab limit-share toggle.
    vcx.update(|window, cx| {
        let inp = cx.new(|cx| {
            let mut st = gpui_kit::component::input::TextareaState::new(window, cx);
            st.set_value("C0GEN, U0ALICE", window, cx);
            st
        });
        mutate_panel(
            "F0LIST1",
            |st| {
                st.share_open = true;
                st.share_tab = crate::lists::ListShareTab::Share;
                st.share_target_input = Some(inp);
            },
            window,
            cx,
        );
        let _ = window.draw(cx);
    });
    let share_sub = vcx
        .debug_bounds("list-share-submit-F0LIST1")
        .expect("list share submit button")
        .center();
    vcx.simulate_click(share_sub, gpui::Modifiers::default());
    vcx.run_until_parked();
    let acc_tab = vcx
        .debug_bounds("list-share-tab-Access")
        .expect("list share Access tab")
        .center();
    vcx.simulate_click(acc_tab, gpui::Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    assert!(
        vcx.debug_bounds("list-gen-F0LIST1-view").is_some(),
        "Access tab must render general-access options"
    );
    let set_tab = vcx
        .debug_bounds("list-share-tab-Settings")
        .expect("list share Settings tab")
        .center();
    vcx.simulate_click(set_tab, gpui::Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    assert!(
        vcx.debug_bounds("list-limit-share-F0LIST1").is_some(),
        "Settings tab must render limit-sharing control"
    );

    let csv_path =
        std::env::temp_dir().join(format!("slackless-list-import-{}.csv", std::process::id()));
    std::fs::write(&csv_path, "Item,Done\nDeploy API,true\nVerify logs,false\n")
        .expect("write csv");
    let before_created = created.borrow().len();
    let import_pt = vcx
        .debug_bounds("list-import-csv")
        .expect("list-import-csv button")
        .center();
    let csv_cb = csv_path.clone();
    vcx.simulate_click(import_pt, gpui::Modifiers::default());
    vcx.simulate_path_prompt_response(move |_| Some(vec![csv_cb.clone()]));
    vcx.run_until_parked();
    let _ = std::fs::remove_file(&csv_path);
    assert_eq!(
        created.borrow().len(),
        before_created + 2,
        "Import CSV must invoke on_create_item for each parsed CSV row"
    );

    vcx.update(|_, cx| clear_ui_store(cx));
}

#[gpui::test]
fn live_list_comments_mentions_threads_and_loading_error_states_work(
    cx: &mut gpui::TestAppContext,
) {
    use gpui::{AppContext as _, IntoElement, Modifiers, Render};
    use gpui_kit::VisualTestContext;
    use slackless_core::api::{SlackListCellValue, SlackListColumn, SlackListData, SlackListRow};
    use std::cell::RefCell;

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
        clear_ui_store(cx);
    });

    struct CommentsListHost {
        fixtures: crate::fixtures::Fixtures,
        loaded: Option<Result<SlackListData, String>>,
        opened_threads: Rc<RefCell<Vec<String>>>,
    }
    impl Render for CommentsListHost {
        fn render(&mut self, _: &mut Window, cx: &mut gpui::Context<Self>) -> impl IntoElement {
            let ot = self.opened_threads.clone();
            let on_open_in_threads: DeleteListItemFn = Rc::new(move |rid, _, _| {
                ot.borrow_mut().push(rid);
            });
            live_list_view(
                self.loaded.as_ref(),
                &self.fixtures,
                "",
                None,
                None,
                ListActions {
                    on_open_in_threads: Some(on_open_in_threads),
                    ..Default::default()
                },
                cx,
            )
        }
    }

    let data = SlackListData {
        file_id: "F0CMT".into(),
        title: "Ops Tracker".into(),
        description: "Ops items".into(),
        columns: vec![SlackListColumn {
            id: "col_title".into(),
            key: "name".into(),
            name: "Task".into(),
            kind: "text".into(),
            is_primary: true,
            choices: Vec::new(),
        }],
        rows: vec![SlackListRow {
            id: "Rec01".into(),
            cells: HashMap::from([(
                "col_title".into(),
                SlackListCellValue::Text("Verify alerts".into()),
            )]),
        }],
    };

    let opened_threads = Rc::new(RefCell::new(Vec::new()));
    let ot_in = opened_threads.clone();
    let host_slot = Rc::new(RefCell::new(None));
    let host_slot_in = host_slot.clone();
    let win = cx.open_window(
        gpui::size(gpui::px(1100.), gpui::px(1000.)),
        move |window, cx| {
            let fixtures = crate::fixtures::load();
            let host = cx.new(|_| CommentsListHost {
                fixtures,
                loaded: None,
                opened_threads: ot_in,
            });
            *host_slot_in.borrow_mut() = Some(host.clone());
            gpui_kit::base::Root::new(host, window, cx)
        },
    );
    let host = host_slot.borrow_mut().take().expect("CommentsListHost");
    let mut vcx = VisualTestContext::from_window(win.into(), cx);

    // 1. Loading (None) and Error (Err) states render cleanly without detail drawer.
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    assert!(vcx.debug_bounds("list-item-comment-add").is_none());
    vcx.update(|window, cx| {
        host.update(cx, |h, cx| {
            h.loaded = Some(Err("access_denied".into()));
            cx.notify();
        });
        let _ = window.draw(cx);
    });
    assert!(vcx.debug_bounds("list-item-comment-add").is_none());

    // 2. Load data, open detail drawer on Rec01, click Add comment, type `@` mention,
    //    pick mention suggestion, post comment, and click View in Threads!
    vcx.update(|window, cx| {
        host.update(cx, |h, cx| {
            h.loaded = Some(Ok(data));
            cx.notify();
        });
        mutate_panel(
            "F0CMT",
            |st| st.selected_record_id = Some("Rec01".into()),
            window,
            cx,
        );
        let _ = window.draw(cx);
    });
    let add_cmt = vcx
        .debug_bounds("list-item-comment-add")
        .expect("Add comment button")
        .center();
    vcx.simulate_click(add_cmt, Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let st = panel_state("F0CMT", cx);
        let inp = st
            .comment_input
            .clone()
            .expect("clicking Add comment must create comment_input");
        inp.update(cx, |ta, cx| ta.set_value("Check @", window, cx));
        let _ = window.draw(cx);
    });
    let mention_pt = vcx
        .debug_bounds("list-comment-mention-0")
        .expect("@mention autocomplete row 0")
        .center();
    vcx.simulate_click(mention_pt, Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    let post_pt = vcx
        .debug_bounds("list-item-comment-post")
        .expect("Post comment button")
        .center();
    vcx.simulate_click(post_pt, Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        let st = panel_state("F0CMT", cx);
        let posted = st
            .local_comments
            .get("Rec01")
            .expect("posted local comment");
        assert_eq!(posted.len(), 1);
        assert!(
            posted[0].1.contains('@'),
            "posted comment must contain picked @mention: {:?}",
            posted[0].1
        );
    });
    let threads_pt = vcx
        .debug_bounds("list-item-open-threads")
        .expect("View in Threads button")
        .center();
    vcx.simulate_click(threads_pt, Modifiers::default());
    vcx.run_until_parked();
    assert_eq!(
        opened_threads.borrow().as_slice(),
        ["Rec01"],
        "clicking View in Threads must invoke on_open_in_threads with Rec01"
    );

    vcx.update(|_, cx| clear_ui_store(cx));
}

#[gpui::test]
fn live_list_detail_cell_editors_subtasks_bulk_archive_and_share_access_work(
    cx: &mut gpui::TestAppContext,
) {
    use gpui::{AppContext as _, IntoElement, Modifiers, Render};
    use gpui_kit::VisualTestContext;
    use slackless_core::api::{
        ListAccessLevel, ListCellInput, ListCellInputValue, ListMeta, SlackListCellValue,
        SlackListChoice, SlackListColumn, SlackListData, SlackListRow,
    };
    use std::cell::RefCell;

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
        clear_ui_store(cx);
    });

    let data = SlackListData {
        file_id: "F0LSTW".into(),
        title: "Wave M List".into(),
        description: String::new(),
        columns: vec![
            SlackListColumn {
                id: "C_TITLE".into(),
                key: "name".into(),
                name: "Item".into(),
                kind: "text".into(),
                is_primary: true,
                choices: Vec::new(),
            },
            SlackListColumn {
                id: "C_DONE".into(),
                key: "todo_completed".into(),
                name: "Done".into(),
                kind: "checkbox".into(),
                is_primary: false,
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
                        label: "To Do".into(),
                        color: "blue".into(),
                    },
                    SlackListChoice {
                        value: "doing".into(),
                        label: "In Progress".into(),
                        color: "yellow".into(),
                    },
                ],
            },
            SlackListColumn {
                id: "C_OWNER".into(),
                key: "assignee".into(),
                name: "Owner".into(),
                kind: "user".into(),
                is_primary: false,
                choices: Vec::new(),
            },
            SlackListColumn {
                id: "C_PARENT".into(),
                key: "parent_record_id".into(),
                name: "Parent".into(),
                kind: "parent_record".into(),
                is_primary: false,
                choices: Vec::new(),
            },
        ],
        rows: vec![
            SlackListRow {
                id: "R1".into(),
                cells: HashMap::from([
                    ("C_TITLE".into(), SlackListCellValue::Text("Ship v2".into())),
                    ("C_DONE".into(), SlackListCellValue::Checkbox(false)),
                    (
                        "C_STATUS".into(),
                        SlackListCellValue::Select(vec!["todo".into()]),
                    ),
                ]),
            },
            SlackListRow {
                id: "R_SUB".into(),
                cells: HashMap::from([
                    (
                        "C_TITLE".into(),
                        SlackListCellValue::Text("Verify QA".into()),
                    ),
                    ("C_DONE".into(), SlackListCellValue::Checkbox(false)),
                    (
                        "parent_record_id".into(),
                        SlackListCellValue::Text("R1".into()),
                    ),
                ]),
            },
            SlackListRow {
                id: "R_DONE".into(),
                cells: HashMap::from([
                    (
                        "C_TITLE".into(),
                        SlackListCellValue::Text("Old task".into()),
                    ),
                    ("C_DONE".into(), SlackListCellValue::Checkbox(true)),
                ]),
            },
        ],
    };

    let mut fixtures = crate::fixtures::load();
    fixtures.sample = false;
    let self_uid = fixtures.self_user.clone();
    let fixtures = std::sync::Arc::new(fixtures);

    let cell_updates: Rc<RefCell<Vec<(String, ListCellInput)>>> = Rc::new(RefCell::new(Vec::new()));
    let archived: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
    let sorted: Rc<RefCell<Vec<usize>>> = Rc::new(RefCell::new(Vec::new()));
    let access_sets: Rc<RefCell<Vec<ListAccessLevel>>> = Rc::new(RefCell::new(Vec::new()));
    let access_dels: Rc<RefCell<Vec<(usize, usize)>>> = Rc::new(RefCell::new(Vec::new()));

    struct FullListHost {
        fixtures: std::sync::Arc<crate::fixtures::Fixtures>,
        data: SlackListData,
        cell_updates: Rc<RefCell<Vec<(String, ListCellInput)>>>,
        archived: Rc<RefCell<Vec<String>>>,
        sorted: Rc<RefCell<Vec<usize>>>,
        access_sets: Rc<RefCell<Vec<ListAccessLevel>>>,
        access_dels: Rc<RefCell<Vec<(usize, usize)>>>,
    }
    impl Render for FullListHost {
        fn render(&mut self, _: &mut Window, cx: &mut gpui::Context<Self>) -> impl IntoElement {
            let loaded = Ok(self.data.clone());
            let cu = self.cell_updates.clone();
            let ar = self.archived.clone();
            let so = self.sorted.clone();
            let aset = self.access_sets.clone();
            let adel = self.access_dels.clone();
            live_list_view(
                Some(&loaded),
                &self.fixtures,
                "",
                None,
                None,
                ListActions {
                    on_sort: Some(Rc::new(move |col, _, _| so.borrow_mut().push(col))),
                    on_update_cell: Some(Rc::new(move |rid, input, _, _| {
                        cu.borrow_mut().push((rid, input));
                    })),
                    on_archive_item: Some(Rc::new(move |rid, _, _| ar.borrow_mut().push(rid))),
                    on_set_access: Some(Rc::new(move |req, _, _| {
                        aset.borrow_mut().push(req.access_level);
                    })),
                    on_delete_access: Some(Rc::new(move |chs, usrs, _, _| {
                        adel.borrow_mut().push((chs.len(), usrs.len()));
                    })),
                    ..Default::default()
                },
                cx,
            )
        }
    }

    let cu_h = cell_updates.clone();
    let ar_h = archived.clone();
    let so_h = sorted.clone();
    let as_h = access_sets.clone();
    let ad_h = access_dels.clone();
    let fx_h = fixtures.clone();
    let data_h = data.clone();
    let win = cx.open_window(
        gpui::size(gpui::px(1400.), gpui::px(900.)),
        move |window, cx| {
            let host = cx.new(|_| FullListHost {
                fixtures: fx_h,
                data: data_h,
                cell_updates: cu_h,
                archived: ar_h,
                sorted: so_h,
                access_sets: as_h,
                access_dels: ad_h,
            });
            gpui_kit::base::Root::new(host, window, cx)
        },
    );
    let mut vcx = VisualTestContext::from_window(win.into(), cx);
    vcx.update(|window, cx| {
        set_list_meta(
            "F0LSTW",
            ListMeta {
                owner_id: Some(self_uid),
                editors: vec![UserId::from("U02")],
                shared_channels: vec![ChannelId::from("C01")],
                permalink: Some("https://demo.slack.com/lists/T01/F0LSTW".into()),
                ..Default::default()
            },
            cx,
        );
        let _ = window.draw(cx);
    });

    // 1. Click column header 0 -> emits on_sort(0); click row 0 -> opens detail drawer.
    let col0 = vcx
        .debug_bounds("list-col-hdr-0")
        .expect("list-col-hdr-0")
        .center();
    vcx.simulate_click(col0, Modifiers::default());
    let row0 = vcx
        .debug_bounds("list-live-row-0")
        .expect("list-live-row-0")
        .center();
    vcx.simulate_click(row0, Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        assert_eq!(
            panel_state("F0LSTW", cx).selected_record_id.as_deref(),
            Some("R1")
        );
    });
    assert_eq!(sorted.borrow().as_slice(), [0]);

    // 2. Detail drawer: click text cell -> enters editing_cell; select dropdown + user dropdown -> emit ListCellInput; archive subtask -> emits on_archive_item.
    let txt_pt = vcx
        .debug_bounds("list-det-edit-0")
        .expect("list-det-edit-0")
        .center();
    vcx.simulate_click(txt_pt, Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(
            panel_state("F0LSTW", cx).editing_cell.is_some(),
            "clicking text cell must open inline text editor"
        );
    });
    let sel_pt = vcx
        .debug_bounds("list-det-sel-2")
        .expect("list-det-sel-2")
        .center();
    vcx.simulate_click(sel_pt, Modifiers::default());
    vcx.simulate_keystrokes("down enter");
    vcx.run_until_parked();
    vcx.simulate_keystrokes("escape");
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    let usr_pt = vcx
        .debug_bounds("list-det-usr-3")
        .expect("list-det-usr-3")
        .center();
    vcx.simulate_click(usr_pt, Modifiers::default());
    vcx.simulate_keystrokes("down enter");
    vcx.run_until_parked();
    vcx.simulate_keystrokes("escape");
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    assert!(
        cell_updates
            .borrow()
            .iter()
            .any(|(r, i)| r == "R1" && i.column_id == "C_STATUS"),
        "activating select dropdown must emit C_STATUS cell update; got {:?}",
        cell_updates.borrow()
    );
    assert!(
        cell_updates.borrow().iter().any(|(r, i)| r == "R1"
            && i.column_id == "C_OWNER"
            && matches!(i.value, ListCellInputValue::Users(_))),
        "activating user dropdown must emit C_OWNER Users update; got {:?}",
        cell_updates.borrow()
    );

    let sub_arch = vcx
        .debug_bounds("list-det-subtask-arch-1")
        .expect("list-det-subtask-arch-1")
        .center();
    vcx.simulate_click(sub_arch, Modifiers::default());
    vcx.run_until_parked();
    assert!(
        archived.borrow().contains(&"R_SUB".to_owned()),
        "clicking subtask archive must emit on_archive_item(R_SUB)"
    );

    // 3. Bulk archive completed button -> archives R_DONE.
    let bulk_arch = vcx
        .debug_bounds("list-archive-completed")
        .expect("list-archive-completed")
        .center();
    vcx.simulate_click(bulk_arch, Modifiers::default());
    vcx.run_until_parked();
    assert!(
        archived.borrow().contains(&"R_DONE".to_owned()),
        "clicking Archive completed must archive R_DONE"
    );

    // 4. Share toolbar toggle -> open Share drawer -> Access tab -> promote Owner & remove user & remove channel.
    let share_btn = vcx
        .debug_bounds("list-share-access")
        .expect("list-share-access")
        .center();
    vcx.simulate_click(share_btn, Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(panel_state("F0LSTW", cx).share_open);
    });
    let acc_tab = vcx
        .debug_bounds("list-share-tab-Access")
        .expect("list-share-tab-Access")
        .center();
    vcx.simulate_click(acc_tab, Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    for sel in [
        "list-share-promote-F0LSTW-0",
        "list-share-rm-usr-F0LSTW-0",
        "list-share-rm-ch-F0LSTW-0",
    ] {
        let pt = vcx
            .debug_bounds(sel)
            .unwrap_or_else(|| panic!("share access control {sel} must render"))
            .center();
        vcx.simulate_click(pt, Modifiers::default());
        vcx.run_until_parked();
    }
    assert_eq!(access_sets.borrow().as_slice(), [ListAccessLevel::Owner]);
    assert_eq!(access_dels.borrow().as_slice(), [(0, 1), (1, 0)]);

    // Settings tab -> "Limit sharing" is read-only on live lists (`!is_fixture`) and must not fake success.
    let set_tab = vcx
        .debug_bounds("list-share-tab-Settings")
        .expect("list-share-tab-Settings")
        .center();
    vcx.simulate_click(set_tab, Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        mutate_panel("F0LSTW", |s| s.share_status = None, window, cx);
        let _ = window.draw(cx);
    });
    let limit_pt = vcx
        .debug_bounds("list-limit-share-F0LSTW")
        .expect("list-limit-share-F0LSTW")
        .center();
    vcx.simulate_click(limit_pt, Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        let st = panel_state("F0LSTW", cx);
        assert!(
            !st.share_limit_sharing,
            "clicking limit-sharing on a live list must not mutate share_limit_sharing locally"
        );
        assert!(
            st.share_status.is_none(),
            "clicking limit-sharing on a live list must not set a fake success status; got {:?}",
            st.share_status
        );
    });

    // Close Share panel via toolbar toggle button.
    let share_close = vcx
        .debug_bounds("list-share-access")
        .expect("list-share-access")
        .center();
    vcx.simulate_click(share_close, Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(!panel_state("F0LSTW", cx).share_open);
    });

    // 5. Switch to Board layout -> click a Board card -> selects record in detail drawer.
    vcx.update(|window, cx| {
        mutate_panel(
            "F0LSTW",
            |s| {
                s.layout = ListLayout::Board;
                s.selected_record_id = None;
            },
            window,
            cx,
        );
        let _ = window.draw(cx);
    });
    let card0 = vcx
        .debug_bounds("list-live-card-0")
        .expect("list-live-card-0")
        .center();
    vcx.simulate_click(card0, Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        assert_eq!(
            panel_state("F0LSTW", cx).selected_record_id.as_deref(),
            Some("R1")
        );
        clear_ui_store(cx);
    });
}

#[gpui::test]
fn list_find_clear_emits_input_change_and_resets_subscribed_host_query(
    cx: &mut gpui::TestAppContext,
) {
    use gpui::{AppContext as _, Context, IntoElement, Modifiers, Render, Subscription, Window};
    use gpui_kit::VisualTestContext;
    use gpui_kit::component::input::InputEvent;
    use std::cell::RefCell;

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
        clear_ui_store(cx);
    });

    let fixtures = std::sync::Arc::new(crate::fixtures::load());
    let data = SlackListData {
        file_id: "F0FCLR".into(),
        title: "Searchable Tasks".into(),
        description: String::new(),
        columns: vec![SlackListColumn {
            id: "C_TITLE".into(),
            key: "task".into(),
            name: "Task".into(),
            kind: "text".into(),
            is_primary: true,
            choices: Vec::new(),
        }],
        rows: vec![
            SlackListRow {
                id: "R1".into(),
                cells: HashMap::from([(
                    "C_TITLE".into(),
                    SlackListCellValue::Text("Alpha".into()),
                )]),
            },
            SlackListRow {
                id: "R2".into(),
                cells: HashMap::from([("C_TITLE".into(), SlackListCellValue::Text("Beta".into()))]),
            },
        ],
    };

    struct SubscribedListHost {
        data: SlackListData,
        fixtures: std::sync::Arc<crate::fixtures::Fixtures>,
        search: Entity<TextareaState>,
        query: String,
        _sub: Subscription,
    }
    impl Render for SubscribedListHost {
        fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let ok = Ok(self.data.clone());
            live_list_view(
                Some(&ok),
                &self.fixtures,
                &self.query,
                Some(&self.search),
                None,
                ListActions::default(),
                cx,
            )
        }
    }

    let host_slot: Rc<RefCell<Option<Entity<SubscribedListHost>>>> = Rc::new(RefCell::new(None));
    let host_in = host_slot.clone();
    let win = cx.open_window(
        gpui::size(gpui::px(1100.), gpui::px(800.)),
        move |window, cx| {
            let search = cx.new(|cx| {
                let mut st = TextareaState::new(window, cx);
                st.set_value("Alpha", window, cx);
                st
            });
            let host = cx.new(|cx| {
                let sub = cx.subscribe(
                    &search,
                    |this: &mut SubscribedListHost, input, event: &InputEvent, cx| {
                        if let InputEvent::Change = event {
                            this.query = input.read(cx).value().to_string();
                            cx.notify();
                        }
                    },
                );
                SubscribedListHost {
                    data,
                    fixtures,
                    search,
                    query: "Alpha".to_owned(),
                    _sub: sub,
                }
            });
            *host_in.borrow_mut() = Some(host.clone());
            gpui_kit::base::Root::new(host, window, cx)
        },
    );
    let host = host_slot.borrow_mut().take().expect("SubscribedListHost");
    let mut vcx = VisualTestContext::from_window(win.into(), cx);
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    assert!(vcx.debug_bounds("list-live-row-0").is_some());
    assert!(vcx.debug_bounds("list-live-row-1").is_none());

    let clear_pt = vcx
        .debug_bounds("list-find-clear")
        .expect("list-find-clear button must render when query is non-empty")
        .center();
    vcx.simulate_click(clear_pt, Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        assert_eq!(host.read(cx).query, "");
        assert_eq!(host.read(cx).search.read(cx).value(), "");
        clear_ui_store(cx);
    });
    assert!(vcx.debug_bounds("list-find-clear").is_none());
    assert!(vcx.debug_bounds("list-live-row-1").is_some());
}

#[gpui::test]
fn list_detail_drawer_toggles_multi_user_assignees_and_rejects_non_finite_numbers(
    cx: &mut gpui::TestAppContext,
) {
    use gpui::{AppContext as _, Context, IntoElement, Modifiers, Render, Window};
    use gpui_kit::VisualTestContext;
    use std::cell::RefCell;

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
        clear_ui_store(cx);
    });

    let fixtures = std::sync::Arc::new(crate::fixtures::load());
    let mut assignable = fixtures
        .people()
        .filter(|u| !u.deleted && !u.is_bot)
        .map(|u| u.id.clone());
    let u0 = assignable.next().expect("at least 1 assignable user");
    let u1 = assignable.next().expect("at least 2 assignable users");
    drop(assignable);

    let data = SlackListData {
        file_id: "F0DETB".into(),
        title: "Detail Regression List".into(),
        description: String::new(),
        columns: vec![
            SlackListColumn {
                id: "C_TITLE".into(),
                key: "title".into(),
                name: "Task".into(),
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
            SlackListColumn {
                id: "C_SCORE".into(),
                key: "score".into(),
                name: "Score".into(),
                kind: "number".into(),
                is_primary: false,
                choices: Vec::new(),
            },
        ],
        rows: vec![SlackListRow {
            id: "R1".into(),
            cells: HashMap::from([
                (
                    "C_TITLE".into(),
                    SlackListCellValue::Text("Ship fix".into()),
                ),
                (
                    "C_OWNER".into(),
                    SlackListCellValue::Users(vec![u0.clone()]),
                ),
                ("C_SCORE".into(), SlackListCellValue::Number("10".into())),
            ]),
        }],
    };

    struct DetailBugHost {
        data: SlackListData,
        fixtures: std::sync::Arc<crate::fixtures::Fixtures>,
        updates: Rc<RefCell<Vec<(String, ListCellInput)>>>,
    }
    impl Render for DetailBugHost {
        fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let updates = self.updates.clone();
            let ok = Ok(self.data.clone());
            live_list_view(
                Some(&ok),
                &self.fixtures,
                "",
                None,
                None,
                ListActions {
                    on_update_cell: Some(Rc::new(move |rid, input, _, _| {
                        updates.borrow_mut().push((rid, input));
                    })),
                    ..Default::default()
                },
                cx,
            )
        }
    }

    let updates: Rc<RefCell<Vec<(String, ListCellInput)>>> = Rc::new(RefCell::new(Vec::new()));
    let updates_in = updates.clone();
    let host_slot: Rc<RefCell<Option<Entity<DetailBugHost>>>> = Rc::new(RefCell::new(None));
    let host_in = host_slot.clone();
    let data_init = data.clone();
    let win = cx.open_window(
        gpui::size(gpui::px(1200.), gpui::px(900.)),
        move |window, cx| {
            let host = cx.new(|_| DetailBugHost {
                data: data_init,
                fixtures,
                updates: updates_in,
            });
            *host_in.borrow_mut() = Some(host.clone());
            gpui_kit::base::Root::new(host, window, cx)
        },
    );
    let host = host_slot.borrow_mut().take().expect("DetailBugHost");
    let mut vcx = VisualTestContext::from_window(win.into(), cx);
    vcx.update(|window, cx| {
        select_list_record("F0DETB", "R1", &data, cx);
        let _ = window.draw(cx);
    });

    // 1. Selecting a second user appends to existing assignees instead of overwriting them.
    let usr_pt = vcx
        .debug_bounds("list-det-usr-1")
        .expect("list-det-usr-1")
        .center();
    vcx.simulate_click(usr_pt, Modifiers::default());
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    vcx.simulate_keystrokes("down down enter");
    vcx.run_until_parked();
    vcx.simulate_keystrokes("escape");
    {
        let log = updates.borrow();
        let last = log.last().expect("second-user update");
        assert_eq!(last.0, "R1");
        assert_eq!(last.1.column_id, "C_OWNER");
        assert!(
            matches!(&last.1.value, ListCellInputValue::Users(ids) if ids == &[u0.clone(), u1.clone()]),
            "adding second assignee must preserve first assignee; got {:?}",
            last.1.value
        );
    }

    // 2. Clicking a checked user toggles them out while preserving the remaining assignee.
    vcx.update(|window, cx| {
        host.update(cx, |h, cx| {
            h.data.rows[0].cells.insert(
                "C_OWNER".into(),
                SlackListCellValue::Users(vec![u0.clone(), u1.clone()]),
            );
            cx.notify();
        });
        let _ = window.draw(cx);
    });
    let usr_pt2 = vcx
        .debug_bounds("list-det-usr-1")
        .expect("list-det-usr-1")
        .center();
    vcx.simulate_click(usr_pt2, Modifiers::default());
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    vcx.simulate_keystrokes("down enter");
    vcx.run_until_parked();
    vcx.simulate_keystrokes("escape");
    {
        let log = updates.borrow();
        let last = log.last().expect("remove-first-user update");
        assert!(
            matches!(&last.1.value, ListCellInputValue::Users(ids) if ids == std::slice::from_ref(&u1)),
            "unchecking first user must keep second user; got {:?}",
            last.1.value
        );
    }

    // 3. Unchecking the last remaining assignee emits `ListCellInputValue::Clear`.
    vcx.update(|window, cx| {
        host.update(cx, |h, cx| {
            h.data.rows[0].cells.insert(
                "C_OWNER".into(),
                SlackListCellValue::Users(vec![u1.clone()]),
            );
            cx.notify();
        });
        let _ = window.draw(cx);
    });
    let usr_pt3 = vcx
        .debug_bounds("list-det-usr-1")
        .expect("list-det-usr-1")
        .center();
    vcx.simulate_click(usr_pt3, Modifiers::default());
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    vcx.simulate_keystrokes("down down enter");
    vcx.run_until_parked();
    vcx.simulate_keystrokes("escape");
    {
        let log = updates.borrow();
        let last = log.last().expect("clear-assignee update");
        assert!(
            matches!(last.1.value, ListCellInputValue::Clear),
            "unchecking the final assignee must emit Clear; got {:?}",
            last.1.value
        );
    }

    // 4. Numeric detail save rejects non-finite `"NaN"`/`"inf"`/`"-inf"` with an inline error (no mutation) and accepts finite floats.
    for (raw, expect_num) in [
        ("NaN", None),
        ("inf", None),
        ("-inf", None),
        ("42.5", Some(42.5)),
    ] {
        let before_len = updates.borrow().len();
        vcx.update(|window, cx| {
            let inp = cx.new(|cx| {
                let mut st = gpui_kit::component::input::InputState::new(window, cx);
                st.set_value(raw, window, cx);
                st
            });
            mutate_panel(
                "F0DETB",
                |s| {
                    s.editing_cell = Some(EditingCell {
                        row_id: "R1".into(),
                        col_id: "C_SCORE".into(),
                        input: CellEditorInput::SingleLine(inp),
                        error: None,
                    });
                },
                window,
                cx,
            );
            let _ = window.draw(cx);
        });
        let save_pt = vcx
            .debug_bounds("list-det-save-2")
            .expect("list-det-save-2")
            .center();
        vcx.simulate_click(save_pt, Modifiers::default());
        vcx.run_until_parked();
        match expect_num {
            Some(expected) => {
                let log = updates.borrow();
                assert_eq!(log.len(), before_len + 1);
                let last = log.last().expect("score save update");
                assert_eq!(last.1.column_id, "C_SCORE");
                assert!(
                    matches!(&last.1.value, ListCellInputValue::Number(nums) if nums == &[expected]),
                    "finite float {raw:?} must emit Number({expected}); got {:?}",
                    last.1.value
                );
            }
            None => {
                assert_eq!(
                    updates.borrow().len(),
                    before_len,
                    "non-finite {raw:?} must not emit a cell update"
                );
                let has_error = vcx.read(|cx| {
                    panel_state("F0DETB", cx)
                        .editing_cell
                        .as_ref()
                        .and_then(|e| e.error.as_ref())
                        .is_some()
                });
                assert!(
                    has_error,
                    "non-finite {raw:?} must keep cell editor open with an inline error"
                );
            }
        }
    }

    vcx.update(|_, cx| clear_ui_store(cx));
}

#[gpui::test]
fn live_list_item_comment_mentions_refresh_and_invoke_post_callback(cx: &mut gpui::TestAppContext) {
    use gpui::{Context, Focusable as _, IntoElement, Modifiers, Render};
    use gpui_kit::VisualTestContext;
    use std::cell::RefCell;

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
        clear_ui_store(cx);
    });

    let data = SlackListData {
        file_id: "F0CMTLIVE".into(),
        title: "Comments List".into(),
        description: String::new(),
        columns: vec![SlackListColumn {
            id: "col_title".into(),
            key: "name".into(),
            name: "Task".into(),
            kind: "text".into(),
            is_primary: true,
            choices: Vec::new(),
        }],
        rows: vec![SlackListRow {
            id: "Rec42".into(),
            cells: HashMap::from([(
                "col_title".into(),
                SlackListCellValue::Text("Ship release".into()),
            )]),
        }],
    };

    let posted: Rc<RefCell<Vec<(String, String)>>> = Rc::new(RefCell::new(Vec::new()));
    let posted_in = posted.clone();
    let data_init = data.clone();

    struct CommentPostHost {
        fixtures: Fixtures,
        data: SlackListData,
        posted: Rc<RefCell<Vec<(String, String)>>>,
    }
    impl Render for CommentPostHost {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let posted = self.posted.clone();
            let loaded = Ok(self.data.clone());
            live_list_view(
                Some(&loaded),
                &self.fixtures,
                "",
                None,
                None,
                ListActions {
                    on_post_comment: Some(Rc::new(move |rid, text, _, _| {
                        posted.borrow_mut().push((rid, text));
                    })),
                    ..Default::default()
                },
                cx,
            )
        }
    }

    let win = cx.open_window(
        gpui::size(gpui::px(1100.), gpui::px(900.)),
        move |window, cx| {
            let mut fixtures = crate::fixtures::load();
            fixtures.sample = false;
            let host = cx.new(|_| CommentPostHost {
                fixtures,
                data: data_init,
                posted: posted_in,
            });
            gpui_kit::base::Root::new(host, window, cx)
        },
    );
    let mut vcx = VisualTestContext::from_window(win.into(), cx);
    vcx.update(|window, cx| {
        select_list_record("F0CMTLIVE", "Rec42", &data, cx);
        let _ = window.draw(cx);
    });

    let add_pt = vcx
        .debug_bounds("list-item-comment-add")
        .expect("list-item-comment-add")
        .center();
    vcx.simulate_click(add_pt, Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        let inp = panel_state("F0CMTLIVE", cx)
            .comment_input
            .expect("comment_input");
        inp.read(cx).focus_handle(cx).focus(window, cx);
    });

    // Type "ping @al" without manual `window.refresh()`; Change subscription refreshes windows.
    vcx.simulate_input("ping @al");
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    assert!(
        vcx.debug_bounds("list-comment-mention-0").is_some(),
        "typing @al in item comment box must immediately render list-comment-mention-0"
    );

    let post_pt = vcx
        .debug_bounds("list-item-comment-post")
        .expect("list-item-comment-post")
        .center();
    vcx.simulate_click(post_pt, Modifiers::default());
    vcx.run_until_parked();
    assert_eq!(
        posted.borrow().as_slice(),
        [("Rec42".to_owned(), "ping @al".to_owned())],
        "clicking Post comment must invoke on_post_comment with (record_id, text)"
    );

    vcx.update(|_, cx| clear_ui_store(cx));
}

#[gpui::test]
fn live_list_share_disables_general_access_and_limit_sharing(cx: &mut gpui::TestAppContext) {
    use gpui::{Context, IntoElement, Modifiers, Render};
    use gpui_kit::VisualTestContext;

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
        clear_ui_store(cx);
    });

    struct LiveShareHost {
        fixtures: Fixtures,
    }
    impl Render for LiveShareHost {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let state = panel_state("F_LIVE", cx);
            let actions = ListActions::default();
            v_flex()
                .size_full()
                .children(share::render_list_share_panel(
                    "F_LIVE",
                    "Live Roadmap",
                    3,
                    &self.fixtures,
                    &state,
                    &actions,
                    cx,
                ))
        }
    }

    let win = cx.open_window(gpui::size(gpui::px(600.), gpui::px(800.)), |window, cx| {
        let mut fixtures = crate::fixtures::load();
        fixtures.sample = false;
        let host = cx.new(|_| LiveShareHost { fixtures });
        gpui_kit::base::Root::new(host, window, cx)
    });
    let mut vcx = VisualTestContext::from_window(win.into(), cx);
    vcx.update(|window, cx| {
        mutate_panel(
            "F_LIVE",
            |s| {
                s.share_open = true;
                s.share_tab = share::ListShareTab::Access;
            },
            window,
            cx,
        );
        let _ = window.draw(cx);
    });

    let edit_pt = vcx
        .debug_bounds("list-gen-F_LIVE-edit")
        .expect("list-gen-F_LIVE-edit")
        .center();
    vcx.simulate_click(edit_pt, Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        let st = panel_state("F_LIVE", cx);
        assert!(
            st.share_general_access.is_empty(),
            "live list General access button must not mutate state"
        );
        assert!(
            st.share_status.is_none(),
            "live list General access button must not set fake share_status"
        );
    });

    let settings_tab = vcx
        .debug_bounds("list-share-tab-Settings")
        .expect("list-share-tab-Settings")
        .center();
    vcx.simulate_click(settings_tab, Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });

    let limit_pt = vcx
        .debug_bounds("list-limit-share-F_LIVE")
        .expect("list-limit-share-F_LIVE")
        .center();
    vcx.simulate_click(limit_pt, Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        let st = panel_state("F_LIVE", cx);
        assert!(
            !st.share_limit_sharing,
            "live list Limit sharing control must not mutate state"
        );
        assert!(
            st.share_status.is_none(),
            "live list Limit sharing control must not set fake share_status"
        );
    });

    vcx.update(|_, cx| clear_ui_store(cx));
}

#[test]
fn list_toolbar_lazy_exports_match_eager_csv_and_json() {
    let fixtures = crate::fixtures::load();
    let owner_id = fixtures.self_user.clone();
    let data = SlackListData {
        file_id: "F0EXP".into(),
        title: "Export Check".into(),
        description: "Verify lazy CSV and JSON exports".into(),
        columns: vec![
            SlackListColumn {
                id: "c_title".into(),
                key: "name".into(),
                name: "Task".into(),
                kind: "text".into(),
                is_primary: true,
                choices: Vec::new(),
            },
            SlackListColumn {
                id: "c_owner".into(),
                key: "owner".into(),
                name: "Owner".into(),
                kind: "user".into(),
                is_primary: false,
                choices: Vec::new(),
            },
            SlackListColumn {
                id: "c_done".into(),
                key: "done".into(),
                name: "Done".into(),
                kind: "checkbox".into(),
                is_primary: false,
                choices: Vec::new(),
            },
        ],
        rows: vec![SlackListRow {
            id: "R1".into(),
            cells: HashMap::from([
                (
                    "c_title".into(),
                    SlackListCellValue::Text("Ship, \"v2\"".into()),
                ),
                ("c_owner".into(), SlackListCellValue::Users(vec![owner_id])),
                ("c_done".into(), SlackListCellValue::Checkbox(true)),
            ]),
        }],
    };

    let (make_csv, make_json) = toolbar::build_lazy_list_exports(&data, &fixtures);
    let expected_csv = list_to_csv(&data, &fixtures);
    let expected_json = list_to_json(&data, &fixtures);

    assert_eq!(make_csv(), expected_csv);
    assert_eq!(make_json(), expected_json);
    // Repeated invocations (multiple button clicks) stay consistent.
    assert_eq!(make_csv(), expected_csv);
    assert_eq!(make_json(), expected_json);
}

#[gpui::test]
fn fixture_list_share_removing_last_editor_and_channel_stays_empty(cx: &mut gpui::TestAppContext) {
    use gpui::{Context, IntoElement, Modifiers, Render};
    use gpui_kit::VisualTestContext;

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
        clear_ui_store(cx);
    });

    struct FixtureListShareHost {
        fixtures: Fixtures,
    }
    impl Render for FixtureListShareHost {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let state = panel_state("fixture", cx);
            let actions = ListActions::default();
            v_flex()
                .size_full()
                .children(share::render_list_share_panel(
                    "fixture",
                    "Fixture Tracker",
                    2,
                    &self.fixtures,
                    &state,
                    &actions,
                    cx,
                ))
        }
    }

    let win = cx.open_window(gpui::size(gpui::px(600.), gpui::px(900.)), |window, cx| {
        let fixtures = crate::fixtures::load();
        let host = cx.new(|_| FixtureListShareHost { fixtures });
        gpui_kit::base::Root::new(host, window, cx)
    });
    let mut vcx = VisualTestContext::from_window(win.into(), cx);
    vcx.update(|window, cx| {
        mutate_panel(
            "fixture",
            |s| {
                s.share_open = true;
                s.share_tab = share::ListShareTab::Access;
            },
            window,
            cx,
        );
        let _ = window.draw(cx);
    });

    let rm_usr = vcx
        .debug_bounds("list-share-rm-usr-fixture-0")
        .expect("default fixture editor remove button")
        .center();
    vcx.simulate_click(rm_usr, Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        let st = panel_state("fixture", cx);
        assert!(st.share_local_editors.is_empty());
        assert!(st.share_editors_seeded);
    });
    assert!(
        vcx.debug_bounds("list-share-rm-usr-fixture-0").is_none(),
        "removing the last fixture editor must stay empty on subsequent renders"
    );

    let rm_ch = vcx
        .debug_bounds("list-share-rm-ch-fixture-0")
        .expect("default fixture channel remove button")
        .center();
    vcx.simulate_click(rm_ch, Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        let st = panel_state("fixture", cx);
        assert!(st.share_local_channels.is_empty());
        assert!(st.share_channels_seeded);
    });
    assert!(
        vcx.debug_bounds("list-share-rm-ch-fixture-0").is_none(),
        "removing the last fixture channel must stay empty on subsequent renders"
    );

    vcx.update(|_, cx| clear_ui_store(cx));
}
