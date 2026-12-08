use super::*;
use gpui_kit::gpui;
use serde_json::json;

/// [`collect_modal_state_errors`] with the first error (sorted by block) as the message.
fn collect_modal_state(
    ts: &Ts,
    raw_blocks: &[Json],
    kit: &Entity<BlockKitState>,
    cx: &App,
) -> Result<Json, String> {
    collect_modal_state_errors(ts, raw_blocks, kit, cx).map_err(|mut map| {
        let mut keys: Vec<String> = map.keys().cloned().collect();
        keys.sort();
        keys.first()
            .and_then(|k| map.remove(k))
            .unwrap_or_else(|| "Missing or invalid field.".to_owned())
    })
}

#[test]
fn validates_email_url_number_and_plain_text_inputs() {
    let email = json!({ "type": "email_text_input" });
    assert!(validate_text_input(&email, "").is_none());
    assert!(validate_text_input(&email, "alice@example.com").is_none());
    assert!(validate_text_input(&email, "not-an-email").is_some());

    let url = json!({ "type": "url_text_input" });
    assert!(validate_text_input(&url, "https://slack.com/app").is_none());
    assert!(validate_text_input(&url, "ftp://bad").is_some());

    let int_num = json!({ "type": "number_input", "is_decimal_allowed": false, "min_value": "1", "max_value": "10" });
    assert!(validate_text_input(&int_num, "5").is_none());
    assert!(validate_text_input(&int_num, "5.5").is_some());
    assert!(validate_text_input(&int_num, "0").is_some());
    assert!(validate_text_input(&int_num, "11").is_some());

    let plain = json!({ "type": "plain_text_input", "min_length": 3, "max_length": 5 });
    assert!(validate_text_input(&plain, "hi").is_some());
    assert!(validate_text_input(&plain, "hey").is_none());
    assert!(validate_text_input(&plain, "toolong").is_some());
}

#[test]
fn converts_standard_markdown_to_mrkdwn_preserving_code() {
    let md = "### Deploy Summary\n\
              Status: **green** — see [dashboard](https://grafana.example) and ~~old~~ `**keep** [a](b)`\n\
              ```\n\
              **verbatim** [link](https://example.com)\n\
              ```";
    let out = standard_markdown_to_mrkdwn(md);
    assert_eq!(
        out,
        "*Deploy Summary*\n\
         Status: *green* — see <https://grafana.example|dashboard> and ~old~ `**keep** [a](b)`\n\
         ```\n\
         **verbatim** [link](https://example.com)\n\
         ```"
    );
}

#[gpui::test]
fn renders_all_modern_block_kit_blocks_without_panicking(cx: &mut gpui::TestAppContext) {
    use gpui::{Render, Window};

    struct BlockHost {
        fixtures: std::sync::Arc<Fixtures>,
        kit: Entity<BlockKitState>,
        blocks: Vec<Json>,
    }
    impl Render for BlockHost {
        fn render(
            &mut self,
            window: &mut Window,
            cx: &mut gpui::Context<Self>,
        ) -> impl IntoElement {
            let ts = Ts::from("1700000001.000100");
            prepare_raw_inputs(&self.kit, &ts, &self.blocks, window, cx);
            let kcx = KitCx::new(&self.fixtures, Some(&self.kit), &ts);
            div()
                .size_full()
                .p_4()
                .child(render_raw_blocks(&self.blocks, &kcx, cx))
        }
    }

    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });
    let blocks = vec![
        json!({ "type": "markdown", "text": "## Summary\nAll **checks** passed on [CI](https://ci.example)." }),
        json!({ "type": "alert", "style": "warning", "title": { "type": "plain_text", "text": "Heads up" }, "text": { "type": "mrkdwn", "text": "Deploy window opens at 14:00." } }),
        json!({ "type": "callout", "severity": "danger", "text": "Incident active" }),
        json!({
            "type": "card",
            "title": { "type": "plain_text", "text": "Service API" },
            "subtitle": "Production",
            "fields": [
                { "type": "mrkdwn", "text": "*Latency*\n12ms" },
                { "type": "mrkdwn", "text": "*Errors*\n0.01%" }
            ],
            "actions": [
                { "type": "button", "action_id": "open_runbook", "text": { "type": "plain_text", "text": "Runbook" }, "value": "rb" }
            ]
        }),
        json!({
            "type": "carousel",
            "elements": [
                { "type": "card", "title": "Slide 1", "subtitle": "First" },
                { "type": "card", "title": "Slide 2", "subtitle": "Second" }
            ]
        }),
        json!({
            "type": "video",
            "title": { "type": "plain_text", "text": "Release walkthrough" },
            "title_url": "https://video.example/1",
            "description": { "type": "plain_text", "text": "Demo of v2.4" },
            "provider_name": "Loom"
        }),
        json!({
            "type": "call",
            "call": {
                "title": "Standup",
                "active_participants": [{ "slack_id": "U0ALICE" }],
                "join_url": "https://call.example/join"
            }
        }),
        json!({ "type": "file", "external_id": "report-2026.csv" }),
        json!({
            "type": "rich_text",
            "elements": [
                { "type": "rich_text_section", "elements": [{ "type": "text", "text": "Nested rich text" }] }
            ]
        }),
        json!({
            "type": "context_actions",
            "block_id": "ctx_act_1",
            "elements": [
                {
                    "type": "feedback_buttons",
                    "action_id": "fb_1",
                    "positive_button": { "text": { "type": "plain_text", "text": "Helpful" }, "value": "good" },
                    "negative_button": { "text": { "type": "plain_text", "text": "Not helpful" }, "value": "bad" }
                },
                {
                    "type": "icon_button",
                    "action_id": "del_1",
                    "text": { "type": "plain_text", "text": "Dismiss" },
                    "value": "dismiss"
                }
            ]
        }),
        json!({
            "type": "task_card",
            "task_id": "task_1",
            "title": "Run test suite",
            "status": "complete",
            "details": { "type": "mrkdwn", "text": "Executed *155* unit tests." },
            "sources": [{ "type": "url", "url": "https://ci.example/run/1", "text": "CI log" }]
        }),
        json!({
            "type": "plan",
            "title": "Release checklist",
            "tasks": [
                { "task_id": "t1", "title": "Build macOS bundle", "status": "complete" },
                { "task_id": "t2", "title": "Publish release notes", "status": "in_progress" },
                { "task_id": "t3", "title": "Announce in #general", "status": "pending" }
            ]
        }),
        json!({
            "type": "data_table",
            "columns": [
                { "key": "service", "label": "Service" },
                { "key": "p99", "label": "p99" }
            ],
            "rows": [
                { "service": "api", "p99": "12ms" },
                { "service": "search", "p99": "8ms" }
            ]
        }),
        json!({
            "type": "context",
            "elements": [
                { "type": "tag", "label": "Production", "color": "green" },
                { "type": "citation", "title": "Runbook", "url": "https://docs.example/rb" },
                { "type": "mrkdwn", "text": "Literal https://example.com stays unlinked", "verbatim": true }
            ]
        }),
        json!({
            "type": "actions",
            "block_id": "wf_actions",
            "elements": [
                {
                    "type": "workflow_button",
                    "text": { "type": "plain_text", "text": "Start deploy" },
                    "style": "primary",
                    "accessibility_label": "Trigger production deploy workflow",
                    "workflow": { "trigger": { "url": "https://slack.com/shortcuts/Ft123" } },
                    "confirm": {
                        "title": { "type": "plain_text", "text": "Deploy now?" },
                        "text": { "type": "mrkdwn", "text": "This starts the rollout." },
                        "confirm": { "type": "plain_text", "text": "Deploy" },
                        "deny": { "type": "plain_text", "text": "Cancel" },
                        "style": "danger"
                    }
                },
                {
                    "type": "datetimepicker",
                    "action_id": "dt_1",
                    "initial_date_time": 1_700_000_000
                }
            ]
        }),
        json!({
            "type": "image",
            "alt_text": "Slack file image",
            "slack_file": { "url": "https://files.slack.com/files-pri/T1-F1/pic.png" }
        }),
        json!({
            "type": "input",
            "block_id": "notes_blk",
            "label": { "type": "plain_text", "text": "Notes" },
            "element": { "type": "plain_text_input", "action_id": "notes_act", "initial_value": "Ready" }
        }),
    ];
    let (_view, cx) = cx.add_window_view(|_, cx| BlockHost {
        fixtures: std::sync::Arc::new(crate::fixtures::load()),
        kit: cx.new(|_| BlockKitState::default()),
        blocks,
    });
    cx.update(|window, cx| {
        let _ = window.draw(cx);
        let _ = window.draw(cx);
    });
    cx.run_until_parked();
}

#[test]
fn filters_conversations_and_preserves_option_group_headings() {
    let fixtures = crate::fixtures::load();
    let pub_only = json!({
        "type": "conversations_select",
        "filter": { "include": ["public"], "exclude_external_shared_channels": true }
    });
    let filtered = filtered_conversations(&pub_only, "conversations_select", &fixtures);
    assert!(!filtered.is_empty());
    for (_, id) in &filtered {
        let ch = fixtures
            .conversation(&slackless_core::types::ChannelId::from(id.as_str()))
            .unwrap();
        assert!(!ch.is_im && !ch.is_mpim && !ch.is_private);
        assert!(!ch.is_ext_shared && !ch.is_shared);
    }

    let grouped = json!({
        "type": "static_select",
        "option_groups": [
            {
                "label": { "type": "plain_text", "text": "Priority" },
                "options": [
                    { "text": { "type": "plain_text", "text": "High" }, "value": "p1" }
                ]
            }
        ]
    });
    assert_eq!(
        options(&grouped),
        vec![("Priority · High".to_owned(), "p1".to_owned())]
    );
}

#[gpui::test]
fn collects_rich_text_input_and_file_input_modal_state(cx: &mut gpui::TestAppContext) {
    let ts = Ts::from("modal-1");
    let blocks = vec![
        json!({
            "type": "input",
            "block_id": "rt_blk",
            "label": { "type": "plain_text", "text": "Summary" },
            "element": {
                "type": "rich_text_input",
                "action_id": "rt_act",
                "initial_value": {
                    "type": "rich_text",
                    "elements": [{
                        "type": "rich_text_section",
                        "elements": [{ "type": "text", "text": "Ship it" }]
                    }]
                }
            }
        }),
        json!({
            "type": "input",
            "block_id": "file_blk",
            "optional": true,
            "label": { "type": "plain_text", "text": "Attachment" },
            "element": { "type": "file_input", "action_id": "file_act", "max_files": 3 }
        }),
    ];
    let kit = cx.new(|_| {
        let mut st = BlockKitState::default();
        st.files.insert(
            "modal-1/file_blk/file_act".to_owned(),
            vec!["/tmp/spec.pdf".to_owned()],
        );
        st
    });
    cx.update(|cx| {
        let state = collect_modal_state(&ts, &blocks, &kit, cx).expect("valid modal state");
        assert_eq!(
            state["rt_blk"]["rt_act"]["rich_text_value"]["elements"][0]["elements"][0]["text"],
            "Ship it"
        );
        assert_eq!(
            state["file_blk"]["file_act"]["files"][0]["name"],
            "/tmp/spec.pdf"
        );
    });
}

#[test]
fn parses_hex_colors_and_rich_option_descriptions() {
    assert!(parse_hex_color("#2BAC76").is_some());
    assert!(parse_hex_color("#0f8").is_some());
    assert!(parse_hex_color("not-a-color").is_none());

    let el = json!({
        "type": "radio_buttons",
        "options": [
            {
                "text": { "type": "mrkdwn", "text": "*Fast* path" },
                "value": "fast",
                "description": { "type": "plain_text", "text": "Skips optional checks" }
            }
        ]
    });
    let parsed = rich_options(&el);
    assert_eq!(parsed.len(), 1);
    assert_eq!(parsed[0].value, "fast");
    assert_eq!(parsed[0].text_obj["type"], "mrkdwn");
    assert_eq!(
        parsed[0].description.as_ref().and_then(text_of),
        Some("Skips optional checks")
    );
}

#[test]
fn timepicker_slots_cover_the_day_in_15_minute_steps() {
    // Timepicker 15-minute slots cover full 24-hour day (96 slots: 00:00..23:45)
    let slots = timepicker_slots();
    assert_eq!(slots.len(), 96);
    assert_eq!(
        slots.first(),
        Some(&("00:00".to_owned(), "00:00".to_owned()))
    );
    assert_eq!(slots[48], ("12:00".to_owned(), "12:00".to_owned()));
    assert_eq!(
        slots.last(),
        Some(&("23:45".to_owned(), "23:45".to_owned()))
    );
}

#[test]
fn filtered_conversations_supports_private_im_mpim_and_exclude_bot_users() {
    use slackless_core::types::{Conversation, User};

    let mut fixtures = crate::fixtures::load();
    fixtures.users_mut().push(User {
        id: UserId::from("U_BOT"),
        name: "bot".into(),
        is_bot: true,
        ..Default::default()
    });
    fixtures.users_mut().push(User {
        id: UserId::from("U_HUM"),
        name: "human".into(),
        ..Default::default()
    });
    fixtures.channels = vec![
        Conversation {
            id: ChannelId::from("C_PUB"),
            name: Some("pub".into()),
            is_channel: true,
            ..Default::default()
        },
        Conversation {
            id: ChannelId::from("G_PRIV"),
            name: Some("priv".into()),
            is_channel: true,
            is_private: true,
            ..Default::default()
        },
        Conversation {
            id: ChannelId::from("D_HUM"),
            is_im: true,
            user: Some(UserId::from("U_HUM")),
            ..Default::default()
        },
        Conversation {
            id: ChannelId::from("D_BOT"),
            is_im: true,
            user: Some(UserId::from("U_BOT")),
            ..Default::default()
        },
        Conversation {
            id: ChannelId::from("G_MPIM"),
            name: Some("mpdm-a-b".into()),
            is_mpim: true,
            ..Default::default()
        },
    ];

    let ids = |el: &Json, kind: &str| -> Vec<String> {
        filtered_conversations(el, kind, &fixtures)
            .into_iter()
            .map(|(_, id)| id)
            .collect()
    };

    assert_eq!(
        ids(
            &json!({ "filter": { "include": ["private"] } }),
            "conversations_select"
        ),
        vec!["G_PRIV"]
    );
    assert_eq!(
        ids(
            &json!({ "filter": { "include": ["im"], "exclude_bot_users": true } }),
            "conversations_select"
        ),
        vec!["D_HUM"]
    );
    assert_eq!(
        ids(
            &json!({ "filter": { "include": ["mpim"] } }),
            "conversations_select"
        ),
        vec!["G_MPIM"]
    );
    assert_eq!(ids(&json!({}), "channels_select"), vec!["C_PUB"]);
}

#[test]
fn attachment_helpers_classify_page_previews_parse_ts_and_strip_link_markup() {
    let mut preview = Attachment {
        from_url: Some("https://example.com".into()),
        service_name: Some("Example".into()),
        ..Default::default()
    };
    assert!(attachments::is_page_preview_attachment(&preview));

    // Color bar disqualifies plain page preview.
    preview.color = Some("good".into());
    assert!(!attachments::is_page_preview_attachment(&preview));
    preview.color = None;

    // Message unfurl or app unfurl disqualifies page preview.
    preview.is_msg_unfurl = true;
    assert!(!attachments::is_page_preview_attachment(&preview));
    preview.is_msg_unfurl = false;
    preview.extra.insert("is_app_unfurl".into(), json!(true));
    assert!(!attachments::is_page_preview_attachment(&preview));

    // attachment_secs handles int, float string, and missing/invalid.
    let mut att = Attachment::default();
    assert_eq!(attachments::attachment_secs(&att), None);
    att.ts = Some(json!(1_700_000_000));
    assert_eq!(attachments::attachment_secs(&att), Some(1_700_000_000));
    att.ts = Some(json!("1700000123.456000"));
    assert_eq!(attachments::attachment_secs(&att), Some(1_700_000_123));
    att.ts = Some(json!("not-a-ts"));
    assert_eq!(attachments::attachment_secs(&att), None);

    // link_labels strips Slack angle brackets cleanly.
    assert_eq!(
        attachments::link_labels("Built by <https://ci.example|Buildkite> · <https://status.dev>"),
        "Built by Buildkite · https://status.dev"
    );
    assert_eq!(attachments::link_labels("unclosed <tag"), "unclosed <tag");
}

#[gpui::test]
fn collect_modal_state_covers_all_input_types_required_and_validation_errors(
    cx: &mut gpui::TestAppContext,
) {
    let ts = Ts::from("m1");
    let blocks = vec![
        json!({
            "type": "input",
            "block_id": "b_date",
            "label": { "type": "plain_text", "text": "Date" },
            "element": { "type": "datepicker", "action_id": "a_date", "initial_date": "2026-01-01" }
        }),
        json!({
            "type": "input",
            "block_id": "b_time",
            "label": { "type": "plain_text", "text": "Time" },
            "element": { "type": "timepicker", "action_id": "a_time", "initial_time": "09:30" }
        }),
        json!({
            "type": "input",
            "block_id": "b_chk",
            "label": { "type": "plain_text", "text": "Checks" },
            "element": { "type": "checkboxes", "action_id": "a_chk" }
        }),
        json!({
            "type": "input",
            "block_id": "b_sel",
            "label": { "type": "plain_text", "text": "Priority" },
            "element": {
                "type": "static_select",
                "action_id": "a_sel",
                "initial_option": { "value": "p2" }
            }
        }),
        json!({
            "type": "input",
            "block_id": "b_usr",
            "label": { "type": "plain_text", "text": "Owner" },
            "element": { "type": "users_select", "action_id": "a_usr", "initial_user": "U0ME" }
        }),
        json!({
            "type": "input",
            "block_id": "b_conv",
            "label": { "type": "plain_text", "text": "Channel" },
            "element": {
                "type": "conversations_select",
                "action_id": "a_conv",
                "initial_conversation": "C0ENG"
            }
        }),
    ];

    // Missing required checkboxes returns an error naming the label.
    let empty_kit = cx.new(|_| BlockKitState::default());
    cx.update(|cx| {
        let err = collect_modal_state(&ts, &blocks, &empty_kit, cx).unwrap_err();
        assert!(err.contains("Checks"), "unexpected err: {err}");
    });

    // Populating state overrides initial values and produces Slack's state.values schema.
    let filled_kit = cx.new(|_| {
        let mut st = BlockKitState::default();
        st.choices
            .insert("m1/b_date/a_date".into(), "2026-12-31".into());
        st.checked
            .insert("m1/b_chk/a_chk".into(), HashSet::from(["opt_a".to_owned()]));
        st
    });
    cx.update(|cx| {
        let state = collect_modal_state(&ts, &blocks, &filled_kit, cx).expect("valid state");
        assert_eq!(state["b_date"]["a_date"]["selected_date"], "2026-12-31");
        assert_eq!(state["b_time"]["a_time"]["selected_time"], "09:30");
        assert_eq!(
            state["b_chk"]["a_chk"]["selected_options"][0]["value"],
            "opt_a"
        );
        assert_eq!(state["b_sel"]["a_sel"]["selected_option"]["value"], "p2");
        assert_eq!(state["b_usr"]["a_usr"]["selected_user"], "U0ME");
        assert_eq!(state["b_conv"]["a_conv"]["selected_conversation"], "C0ENG");
    });

    // Text input validation error surfaces with field label.
    let bad_email = vec![json!({
        "type": "input",
        "block_id": "b_email",
        "label": { "type": "plain_text", "text": "Contact" },
        "element": {
            "type": "email_text_input",
            "action_id": "a_email",
            "initial_value": "not-an-email"
        }
    })];
    cx.update(|cx| {
        let err = collect_modal_state(&ts, &bad_email, &empty_kit, cx).unwrap_err();
        assert!(err.contains("Contact"), "unexpected err: {err}");
    });
}

#[gpui::test]
fn external_select_inline_errors_workflow_and_hydrated_call_blocks_render(
    cx: &mut gpui::TestAppContext,
) {
    use gpui::{Render, Window};

    struct RichBlockHost {
        fixtures: std::sync::Arc<Fixtures>,
        kit: Entity<BlockKitState>,
        blocks: Vec<Json>,
        on_suggest: SuggestHandler,
        on_wf: WorkflowDetailsHandler,
        on_call: CallRefreshHandler,
    }
    impl Render for RichBlockHost {
        fn render(
            &mut self,
            window: &mut Window,
            cx: &mut gpui::Context<Self>,
        ) -> impl IntoElement {
            let ts = Ts::from("modal-V_TEST");
            prepare_raw_inputs(&self.kit, &ts, &self.blocks, window, cx);
            let kcx = KitCx::new(&self.fixtures, Some(&self.kit), &ts)
                .with_suggestions(self.on_suggest.clone())
                .with_workflow_details(self.on_wf.clone())
                .with_call_refresh(self.on_call.clone());
            div()
                .size_full()
                .p_4()
                .child(render_raw_blocks(&self.blocks, &kcx, cx))
        }
    }

    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });

    let blocks = vec![
        json!({
            "type": "input",
            "block_id": "b_title",
            "label": { "type": "plain_text", "text": "Title" },
            "element": { "type": "plain_text_input", "action_id": "a_title" }
        }),
        json!({
            "type": "input",
            "block_id": "b_ext",
            "label": { "type": "plain_text", "text": "Issue" },
            "element": {
                "type": "external_select",
                "action_id": "a_ext",
                "min_query_length": 2,
                "placeholder": { "type": "plain_text", "text": "Pick issue" },
                "initial_option": {
                    "text": { "type": "plain_text", "text": "ENG-101" },
                    "value": "ENG-101"
                }
            }
        }),
        json!({
            "type": "input",
            "block_id": "b_mext",
            "optional": true,
            "label": { "type": "plain_text", "text": "Labels" },
            "element": {
                "type": "multi_external_select",
                "action_id": "a_mext",
                "placeholder": { "type": "plain_text", "text": "Pick labels" }
            }
        }),
        json!({
            "type": "actions",
            "block_id": "b_wf",
            "elements": [
                {
                    "type": "workflow_button",
                    "action_id": "wf_run",
                    "style": "primary",
                    "text": { "type": "plain_text", "text": "Deploy now" },
                    "workflow": {
                        "trigger": {
                            "url": "https://slack.com/shortcuts/Ft0123ABC/xyz",
                            "visible_to_user_ids": ["U0ME"]
                        }
                    }
                },
                {
                    "type": "workflow_button",
                    "action_id": "wf_hidden",
                    "text": { "type": "plain_text", "text": "Admin only" },
                    "workflow": {
                        "trigger": {
                            "url": "https://slack.com/shortcuts/Ft9999/xyz",
                            "visible_to_user_ids": ["U0OTHER"]
                        }
                    }
                }
            ]
        }),
        json!({
            "type": "call",
            "call_id": "R0CALL1",
            "call": {
                "v1": {
                    "id": "R0CALL1",
                    "title": "Design Sync",
                    "join_url": "https://acme.zoom.us/j/5551234",
                    "desktop_app_join_url": "zoommtg://zoom.us/join?confno=5551234",
                    "active_participants": [{ "slack_id": "U0ME" }]
                }
            }
        }),
        json!({
            "type": "call",
            "call_id": "R0CALL_END",
            "call": {
                "id": "R0CALL_END",
                "title": "Retro",
                "date_start": 1700000000,
                "date_end": 1700001800,
                "join_url": "https://meet.google.com/abc-defg-hij"
            }
        }),
    ];

    let fixtures = std::sync::Arc::new(crate::fixtures::load());
    let kit = cx.new(|_| {
        let mut st = BlockKitState::default();
        st.set_block_errors(HashMap::from([(
            "b_title".to_owned(),
            "Title is already in use.".to_owned(),
        )]));
        st.set_suggestions(
            "modal-V_TEST/b_ext/a_ext".to_owned(),
            vec![
                ("ENG-101 · Fix OAuth".to_owned(), "ENG-101".to_owned()),
                ("ENG-204 · GPUI perf".to_owned(), "ENG-204".to_owned()),
            ],
        );
        st.set_call_info(
            "R0CALL1".to_owned(),
            slackless_core::api::CallInfo {
                id: "R0CALL1".to_owned(),
                title: Some("Design Sync (Hydrated)".to_owned()),
                date_start: Some(1700000000),
                date_end: None,
                join_url: Some("https://acme.zoom.us/j/5551234".to_owned()),
                desktop_app_join_url: Some("zoommtg://zoom.us/join?confno=5551234".to_owned()),
                users: vec![slackless_core::api::CallParticipant {
                    slack_id: Some("U0ME".to_owned()),
                    ..Default::default()
                }],
                ..Default::default()
            },
        );
        st
    });

    let kit_for_check = kit.clone();
    let blocks_for_check = blocks.clone();
    let (_view, cx) = cx.add_window_view(move |_, _| RichBlockHost {
        fixtures,
        kit,
        blocks,
        on_suggest: Rc::new(|_, _| {}),
        on_wf: Rc::new(|_, _, _| {}),
        on_call: Rc::new(|_, _| {}),
    });
    cx.update(|window, cx| {
        let _ = window.draw(cx);
        let _ = window.draw(cx);
    });
    cx.run_until_parked();

    cx.update(|_, cx| {
        let st = kit_for_check.read(cx);
        assert_eq!(st.block_error("b_title"), Some("Title is already in use."));
        assert!(
            st.suggestion_queries
                .contains_key("modal-V_TEST/b_ext/a_ext")
        );
        assert!(
            st.suggestion_queries
                .contains_key("modal-V_TEST/b_mext/a_mext")
        );
        assert_eq!(
            st.call_info("R0CALL1").and_then(|c| c.title.as_deref()),
            Some("Design Sync (Hydrated)")
        );

        let ts = Ts::from("modal-V_TEST");
        let errs =
            collect_modal_state_errors(&ts, &blocks_for_check, &kit_for_check, cx).unwrap_err();
        assert!(errs.contains_key("b_title"));
        assert!(
            !errs.contains_key("b_ext"),
            "initial_option satisfies required external_select"
        );
    });
}

#[test]
fn validate_text_input_rejects_non_finite_numbers_and_whitespace_length_violations() {
    let dec = json!({
        "type": "number_input",
        "is_decimal_allowed": true,
        "min_value": "0",
        "max_value": "100"
    });
    assert!(validate_text_input(&dec, "NaN").is_some());
    assert!(validate_text_input(&dec, "inf").is_some());
    assert!(validate_text_input(&dec, "-inf").is_some());
    assert!(validate_text_input(&dec, "42.5").is_none());
    assert!(validate_text_input(&dec, "101").is_some());

    let plain = json!({
        "type": "plain_text_input",
        "min_length": 5,
        "max_length": 10
    });
    assert!(validate_text_input(&plain, "").is_none());
    assert!(
        validate_text_input(&plain, "   ").is_some(),
        "whitespace-only string below min_length must fail validation"
    );
    assert!(
        validate_text_input(&plain, "            ").is_some(),
        "whitespace-only string above max_length must fail validation"
    );
    assert!(validate_text_input(&plain, "hello").is_none());
}

#[gpui::test]
fn context_actions_feedback_buttons_have_distinct_ids_and_icon_button_uses_label(
    cx: &mut gpui::TestAppContext,
) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });
    let fixtures = Arc::new(crate::fixtures::load());
    let kit = cx.new(|_| BlockKitState::default());
    let blocks = vec![json!({
        "type": "context_actions",
        "block_id": "ctx_fb_1",
        "elements": [
            {
                "type": "feedback_buttons",
                "action_id": "shared_fb",
                "positive_button": {
                    "text": { "type": "plain_text", "text": "Good" },
                    "value": "pos"
                },
                "negative_button": {
                    "text": { "type": "plain_text", "text": "Bad" },
                    "value": "neg"
                }
            },
            {
                "type": "icon_button",
                "action_id": "trash_act",
                "icon": "trash",
                "accessibility_label": "Delete item"
            }
        ]
    })];

    struct CtxHost {
        fixtures: Arc<crate::fixtures::Fixtures>,
        kit: Entity<BlockKitState>,
        blocks: Vec<Json>,
    }
    impl gpui::Render for CtxHost {
        fn render(
            &mut self,
            window: &mut gpui::Window,
            cx: &mut gpui::Context<Self>,
        ) -> impl IntoElement {
            let ts = Ts::from("1700000500.000100");
            prepare_raw_inputs(&self.kit, &ts, &self.blocks, window, cx);
            let kcx = KitCx::new(&self.fixtures, Some(&self.kit), &ts);
            div().child(render_raw_blocks(&self.blocks, &kcx, cx))
        }
    }

    let (_view, cx) = cx.add_window_view(|_, _| CtxHost {
        fixtures,
        kit,
        blocks,
    });
    // Drawing twice verifies GPUI does not panic or collide on duplicate ElementIds for
    // positive_button / negative_button sharing `block_id` + `action_id`.
    cx.update(|window, cx| {
        let _ = window.draw(cx);
        let _ = window.draw(cx);
    });
}

#[test]
fn standard_markdown_to_mrkdwn_does_not_swallow_preceding_brackets_into_links() {
    assert_eq!(
        standard_markdown_to_mrkdwn("[INFO] See [docs](https://example.com) and **bold**"),
        "[INFO] See <https://example.com|docs> and *bold*"
    );
    assert_eq!(
        standard_markdown_to_mrkdwn("[a](https://a.com) [b](https://b.com)"),
        "<https://a.com|a> <https://b.com|b>"
    );
    assert_eq!(
        standard_markdown_to_mrkdwn("`[code](https://no.com)` and ~~strike~~"),
        "`[code](https://no.com)` and ~strike~"
    );
    assert_eq!(
        standard_markdown_to_mrkdwn("## Heading\n[unclosed [ok](https://ok.com)"),
        "*Heading*\n[unclosed <https://ok.com|ok>"
    );
}

#[test]
fn legacy_attachment_actions_wire_payload_labels_options_and_service_id() {
    use serde_json::json;
    use slackless_core::types::{AttachmentAction, BotProfile};

    // 1. Table: action JSON -> expected wire action JSON (web-client fidelity).
    let payload_cases: &[(&str, Json, Option<&str>, Json)] = &[
        (
            "unstyled button sends empty id and style",
            json!({"name": "unack", "text": "Unacknowledge", "type": "button", "value": 65557}),
            None,
            json!({
                "id": "",
                "name": "unack",
                "text": "Unacknowledge",
                "type": "button",
                "value": "65557",
                "style": "",
            }),
        ),
        (
            "primary button with confirm preserves web-client confirm order",
            json!({
                "id": 2,
                "name": "close",
                "text": "Close",
                "type": "button",
                "value": "65557",
                "style": "primary",
                "confirm": {"title": "Close?", "text": "Resolves alert", "ok_text": "Yes", "dismiss_text": "No"}
            }),
            None,
            json!({
                "id": "2",
                "name": "close",
                "text": "Close",
                "type": "button",
                "value": "65557",
                "style": "primary",
                "confirm": {"text": "Resolves alert", "title": "Close?", "ok_text": "Yes", "dismiss_text": "No"},
            }),
        ),
        (
            "select echoes full action shape + default data_source=static + selected_options",
            json!({
                "id": "3",
                "name": "other_actions",
                "text": "Other actions...",
                "type": "select",
                "min_query_length": 2
            }),
            Some("snooze"),
            json!({
                "id": "3",
                "name": "other_actions",
                "text": "Other actions...",
                "type": "select",
                "value": "",
                "style": "",
                "data_source": "static",
                "min_query_length": 2,
                "selected_options": [{"value": "snooze"}],
            }),
        ),
        (
            "link button preserves url",
            json!({"id": "4", "name": "open", "text": "View", "type": "button", "url": "https://example.com/a"}),
            None,
            json!({
                "id": "4",
                "name": "open",
                "text": "View",
                "type": "button",
                "value": "",
                "style": "",
                "url": "https://example.com/a",
            }),
        ),
    ];
    for (label, raw, pick, expected) in payload_cases {
        let action: AttachmentAction = serde_json::from_value(raw.clone()).expect("parse action");
        let got = attachments::build_legacy_action_payload(&action, *pick);
        assert_eq!(got, *expected, "{label}");
        // Verify confirm field order (`text` before `title`) when confirm is present.
        if let Some(c) = got.get("confirm").and_then(Json::as_object) {
            let keys: Vec<&str> = c.keys().map(String::as_str).collect();
            assert_eq!(keys, vec!["text", "title", "ok_text", "dismiss_text"]);
        }
    }

    // 2. Legacy confirm defaults `ok_text` to "Okay" and forwards danger style.
    let danger_confirm_action: AttachmentAction = serde_json::from_value(json!({
        "name": "del",
        "text": "Delete",
        "type": "button",
        "style": "danger",
        "confirm": {"title": "Delete?", "text": "Cannot undo"}
    }))
    .expect("parse danger confirm");
    let confirm_json = attachments::legacy_confirm_json(&danger_confirm_action).expect("confirm");
    assert_eq!(confirm_json["ok_text"], "Okay");
    assert_eq!(confirm_json["style"], "danger");

    // 3. Attachments with actions are never downgraded to page previews; ID falls back to 1-based.
    let mut att = Attachment {
        from_url: Some("https://opsgenie.example/alert/65557".into()),
        service_name: Some("Opsgenie".into()),
        actions: vec![danger_confirm_action],
        ..Default::default()
    };
    assert!(!attachments::is_page_preview_attachment(&att));
    assert_eq!(attachments::attachment_action_id(&att, 0), "1");
    att.id = Some(4);
    assert_eq!(attachments::attachment_action_id(&att, 0), "4");

    // 4. Select label follows server `selected_options` directly (H1) and options cover all sources.
    let fx = crate::fixtures::load();
    let sel_no_pick: AttachmentAction = serde_json::from_value(json!({
        "name": "other_actions",
        "text": "Other actions...",
        "type": "select",
        "options": [{"text": "Assign", "value": "assign"}, {"text": "Snooze", "value": "snooze"}],
        "option_groups": [{"text": "More", "options": [{"text": "Add Note", "value": "add_note"}]}]
    }))
    .expect("parse select");
    assert_eq!(
        attachments::legacy_select_label(&sel_no_pick, &fx),
        "Other actions..."
    );
    let mut sel_server_picked = sel_no_pick.clone();
    sel_server_picked.selected_options = vec![
        serde_json::from_value(json!({"text": "", "value": "snooze"})).expect("selected option"),
    ];
    assert_eq!(
        attachments::legacy_select_label(&sel_server_picked, &fx),
        "Snooze"
    );
    let static_groups = attachments::legacy_select_option_groups(&sel_no_pick, &fx);
    assert_eq!(static_groups.len(), 2);
    assert_eq!(static_groups[1].0.as_deref(), Some("More"));
    for ds in ["users", "channels", "conversations"] {
        let dyn_sel = AttachmentAction {
            kind: "select".into(),
            data_source: Some(ds.into()),
            ..Default::default()
        };
        let opts = attachments::legacy_select_option_groups(&dyn_sel, &fx);
        assert!(
            !opts.is_empty() && !opts[0].1.is_empty(),
            "data_source={ds} should populate workspace options"
        );
    }

    // 5. AttachmentActionDispatch resolves service_id: bot_id -> bot_profile.id -> "B01".
    let ch = ChannelId::from("C1");
    let dummy_action = json!({"name": "close", "type": "button"});
    let cases = [
        ("bot_id wins", Some("B_BOT"), Some("B_PROF"), false, "B_BOT"),
        (
            "bot_profile fallback",
            None,
            Some("B_PROF"),
            false,
            "B_PROF",
        ),
        ("webhook fallback", None, None, true, "B01"),
    ];
    for (label, bot_id, prof_id, ephemeral, expected_service) in cases {
        let msg = Message {
            ts: Ts::from("1700000001.000100"),
            bot_id: bot_id.map(BotId::from),
            bot_profile: prof_id.map(|id| BotProfile {
                id: BotId::from(id),
                ..Default::default()
            }),
            is_ephemeral: ephemeral,
            ..Default::default()
        };
        let d =
            AttachmentActionDispatch::new(&msg, &ch, dummy_action.clone(), "1".into(), "cb".into());
        assert_eq!(d.service_id, BotId::from(expected_service), "{label}");
        assert_eq!(d.payload.is_ephemeral, ephemeral, "{label}");
    }
}

#[gpui_kit::gpui::test]
fn legacy_opsgenie_attachment_actions_render_dispatch_confirm_and_reset_on_update(
    cx: &mut gpui_kit::TestAppContext,
) {
    use std::cell::RefCell;

    use gpui::{Context, Modifiers, MouseButton, Render, Window};

    cx.update(gpui_kit::init);
    cx.update(crate::theme::init);

    let fixtures = Arc::new(crate::fixtures::load());
    let kit = cx.new(|_| BlockKitState::default());
    let dispatched: Rc<RefCell<Vec<actions::AttachmentActionClick>>> =
        Rc::new(RefCell::new(Vec::new()));
    let captured = dispatched.clone();
    let on_action: actions::ActionHandler = Rc::new(move |act, _, _| {
        if let actions::MessageAction::AttachmentAction(click) = act {
            captured.borrow_mut().push(click);
        }
    });
    let opened_links: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
    let links_captured = opened_links.clone();
    let links: LinkHandler = Rc::new(move |target, _, _| {
        if let LinkTarget::Url(u) = target {
            links_captured.borrow_mut().push(u.to_string());
        }
    });

    let opsgenie_msg = |selected_json: &str| -> Message {
        serde_json::from_str(&format!(
            r##"{{
              "ts": "1700000999.000100",
              "bot_id": "B0OPSGENIE",
              "attachments": [{{
                "id": 1,
                "callback_id": "alert_65557",
                "color": "2196f3",
                "title": "#65557: [Norce] Timeout Error P1",
                "fields": [{{"title": "Priority", "value": "P1", "short": false}}],
                "actions": [
                  {{"id": "1", "name": "unack", "text": "Unacknowledge", "type": "button", "value": "65557"}},
                  {{"id": "2", "name": "close", "text": "Close", "type": "button", "value": "65557", "style": "primary"}},
                  {{
                    "id": "3",
                    "name": "other_actions",
                    "text": "Other actions...",
                    "type": "select",
                    "options": [
                      {{"text": "Assign", "value": "assign"}},
                      {{"text": "Snooze", "value": "snooze"}}
                    ],
                    "selected_options": {selected_json}
                  }},
                  {{
                    "id": "4",
                    "name": "delete_alert",
                    "text": "Delete",
                    "type": "button",
                    "value": "65557",
                    "style": "danger",
                    "confirm": {{"title": "Delete alert?", "text": "Permanent"}}
                  }},
                  {{
                    "id": "5",
                    "name": "open_opsgenie",
                    "text": "Open",
                    "type": "button",
                    "url": "https://opsgenie.example/alert/65557"
                  }},
                  {{
                    "id": "6",
                    "name": "ext_picker",
                    "text": "Find owner",
                    "type": "select",
                    "data_source": "external"
                  }}
                ]
              }}]
            }}"##
        ))
        .expect("parse opsgenie message")
    };

    struct Host {
        fixtures: Arc<Fixtures>,
        kit: Entity<BlockKitState>,
        message: Message,
        on_action: Option<actions::ActionHandler>,
        links: LinkHandler,
    }
    impl Render for Host {
        fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let mut kcx = KitCx::new(&self.fixtures, Some(&self.kit), &self.message.ts)
                .with_links(self.links.clone());
            if let Some(on_action) = &self.on_action {
                kcx = kcx.dispatching_actions(on_action.clone());
            }
            div().children(attachments(&self.message, &kcx, cx))
        }
    }

    let host_slot: Rc<RefCell<Option<Entity<Host>>>> = Rc::new(RefCell::new(None));
    let slot_in = host_slot.clone();
    let fx_in = fixtures.clone();
    let (_root, vcx) = cx.add_window_view(move |window, cx| {
        let entity = cx.new(|_| Host {
            fixtures: fx_in,
            kit,
            message: opsgenie_msg("[]"),
            on_action: Some(on_action.clone()),
            links,
        });
        *slot_in.borrow_mut() = Some(entity.clone());
        gpui_kit::base::Root::new(entity, window, cx)
    });
    let view = host_slot.borrow_mut().take().expect("host entity");
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });

    // 1. Clicking unstyled "Unacknowledge" sends `"style": ""`, and "Close" sends `"style": "primary"`.
    for (selector, expected_name, expected_style) in [
        ("bk-att-btn-1700000999.000100-att-0-act-0", "unack", ""),
        (
            "bk-att-btn-1700000999.000100-att-0-act-1",
            "close",
            "primary",
        ),
    ] {
        let center = vcx.debug_bounds(selector).expect(selector).center();
        vcx.simulate_mouse_down(center, MouseButton::Left, Modifiers::default());
        vcx.simulate_mouse_up(center, MouseButton::Left, Modifiers::default());
        vcx.run_until_parked();
        let clicks = dispatched.borrow();
        let last = clicks.last().expect("dispatched click");
        assert_eq!(last.attachment_id, "1");
        assert_eq!(last.callback_id, "alert_65557");
        assert_eq!(last.action["name"], expected_name);
        assert_eq!(last.action["style"], expected_style);
    }
    assert_eq!(dispatched.borrow().len(), 2);

    // 2. Confirm-gated "Delete" button opens alert dialog and must NOT dispatch before confirm.
    let del_center = vcx
        .debug_bounds("bk-att-btn-1700000999.000100-att-0-act-3")
        .expect("delete btn")
        .center();
    vcx.simulate_mouse_down(del_center, MouseButton::Left, Modifiers::default());
    vcx.simulate_mouse_up(del_center, MouseButton::Left, Modifiers::default());
    vcx.run_until_parked();
    assert_eq!(
        dispatched.borrow().len(),
        2,
        "confirm-gated button must wait for dialog confirmation"
    );
    vcx.update(|window, cx| {
        assert!(
            window.has_active_dialog(cx),
            "confirm-gated legacy button must open a confirmation dialog"
        );
        window.close_dialog(cx);
        let _ = window.draw(cx);
    });

    // 3. Link button routes URL and does NOT emit chat.attachmentAction.
    let link_center = vcx
        .debug_bounds("bk-att-btn-1700000999.000100-att-0-act-4")
        .expect("link btn")
        .center();
    vcx.simulate_mouse_down(link_center, MouseButton::Left, Modifiers::default());
    vcx.simulate_mouse_up(link_center, MouseButton::Left, Modifiers::default());
    vcx.run_until_parked();
    assert_eq!(dispatched.borrow().len(), 2);
    assert_eq!(
        opened_links.borrow().as_slice(),
        ["https://opsgenie.example/alert/65557"]
    );

    // 4. External select with no static options renders disabled (present, non-zero bounds).
    let ext_bounds = vcx
        .debug_bounds("bk-att-sel-1700000999.000100-att-0-act-5")
        .expect("external select renders disabled");
    assert!(ext_bounds.size.width > px(0.));

    // 5. Server `message_changed` on the same ts controls select label (no stale local choice, H1).
    let updated_with_pick = opsgenie_msg(r#"[{"text": "Snooze", "value": "snooze"}]"#);
    assert_eq!(
        attachments::legacy_select_label(&updated_with_pick.attachments[0].actions[2], &fixtures),
        "Snooze"
    );
    let updated_reset = opsgenie_msg("[]");
    assert_eq!(
        attachments::legacy_select_label(&updated_reset.attachments[0].actions[2], &fixtures),
        "Other actions..."
    );

    // 6. Live mode with no action handler (Pins/Search/Toast) disables buttons so clicks are inert (M3).
    let mut live_fx = crate::fixtures::load();
    live_fx.sample = false;
    view.update(vcx, |host, cx| {
        host.fixtures = Arc::new(live_fx);
        host.on_action = None;
        host.message = updated_reset;
        cx.notify();
    });
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    let close_live_inert = vcx
        .debug_bounds("bk-att-btn-1700000999.000100-att-0-act-1")
        .expect("disabled close button in live read-only view")
        .center();
    vcx.simulate_mouse_down(close_live_inert, MouseButton::Left, Modifiers::default());
    vcx.simulate_mouse_up(close_live_inert, MouseButton::Left, Modifiers::default());
    vcx.run_until_parked();
    assert_eq!(dispatched.borrow().len(), 2);
}
