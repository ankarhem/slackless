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
    ];
    fixtures.dms = vec![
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
        // Duplicate of a channel id must be deduplicated cleanly.
        Conversation {
            id: ChannelId::from("C_PUB"),
            name: Some("pub".into()),
            is_channel: true,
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
    assert_eq!(
        ids(&json!({}), "conversations_select"),
        vec!["C_PUB", "G_PRIV", "D_HUM", "D_BOT", "G_MPIM"]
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

#[gpui::test]
fn renders_data_viz_video_call_workflow_table_pickers_and_unfurl_attachments(
    cx: &mut gpui::TestAppContext,
) {
    use gpui::{Render, Window};
    use slackless_core::types::{Attachment, AttachmentField, Message};

    struct RichKitHost {
        fixtures: std::sync::Arc<Fixtures>,
        kit: Entity<BlockKitState>,
        blocks: Vec<Json>,
        message: Message,
    }
    impl Render for RichKitHost {
        fn render(
            &mut self,
            window: &mut Window,
            cx: &mut gpui::Context<Self>,
        ) -> impl IntoElement {
            let ts = Ts::from("1700000888.000100");
            prepare_raw_inputs(&self.kit, &ts, &self.blocks, window, cx);
            let kcx = KitCx::new(&self.fixtures, Some(&self.kit), &ts);
            v_flex()
                .size_full()
                .p_4()
                .gap_3()
                .child(render_raw_blocks(&self.blocks, &kcx, cx))
                .children(attachments::attachments(&self.message, &kcx, cx))
        }
    }

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });

    let blocks = vec![
        json!({
            "type": "data_visualization",
            "title": { "type": "plain_text", "text": "Deploy Latency" },
            "chart_type": "bar",
            "series": [{ "name": "p95", "data": [{ "label": "Mon", "value": 12.0 }, { "label": "Tue", "value": 18.0 }] }]
        }),
        json!({
            "type": "data_visualization",
            "title": { "type": "plain_text", "text": "Error Rate" },
            "chart_type": "line",
            "series": [{ "name": "err", "data": [{ "label": "10:00", "value": 0.2 }, { "label": "11:00", "value": 0.5 }] }]
        }),
        json!({
            "type": "data_visualization",
            "title": { "type": "plain_text", "text": "Traffic Split" },
            "chart_type": "pie",
            "series": [{ "name": "env", "data": [{ "label": "US", "value": 60.0 }, { "label": "EU", "value": 40.0 }] }]
        }),
        json!({
            "type": "call",
            "call_id": "R0ZOOM",
            "call": {
                "v1": {
                    "id": "R0ZOOM",
                    "app_id": "A0ZOOM",
                    "name": "Sprint Planning",
                    "join_url": "https://zoom.us/j/123",
                    "date_start": 1_700_000_000,
                    "active_participants": [{ "slack_id": "U0ALICE" }]
                }
            }
        }),
        json!({
            "type": "table",
            "rows": [
                [{ "type": "raw_text", "text": "Service" }, { "type": "raw_text", "text": "Status" }],
                [{ "type": "raw_text", "text": "Checkout" }, { "type": "raw_text", "text": "Healthy" }]
            ]
        }),
        json!({
            "type": "actions",
            "block_id": "b_acts",
            "elements": [
                {
                    "type": "workflow_button",
                    "action_id": "wf1",
                    "text": { "type": "plain_text", "text": "Run Deploy" },
                    "workflow": { "trigger": { "url": "https://slack.com/shortcuts/Ft01/abc" } }
                },
                {
                    "type": "overflow",
                    "action_id": "ov1",
                    "options": [{ "text": { "type": "plain_text", "text": "Archive" }, "value": "arch" }]
                }
            ]
        }),
        json!({
            "type": "input",
            "block_id": "b_dp",
            "label": { "type": "plain_text", "text": "Date" },
            "element": { "type": "datepicker", "action_id": "dp1", "initial_date": "2026-12-15" }
        }),
        json!({
            "type": "input",
            "block_id": "b_dtp",
            "optional": true,
            "label": { "type": "plain_text", "text": "DateTime" },
            "element": { "type": "datetimepicker", "action_id": "dtp1", "initial_date_time": 1_700_000_000 }
        }),
        json!({
            "type": "input",
            "block_id": "b_tp",
            "label": { "type": "plain_text", "text": "Time" },
            "element": { "type": "timepicker", "action_id": "tp1", "initial_time": "14:30" }
        }),
        json!({
            "type": "input",
            "block_id": "b_chk",
            "label": { "type": "plain_text", "text": "Flags" },
            "element": {
                "type": "checkboxes",
                "action_id": "chk1",
                "options": [{ "text": { "type": "plain_text", "text": "Notify team" }, "value": "yes" }],
                "initial_options": [{ "text": { "type": "plain_text", "text": "Notify team" }, "value": "yes" }]
            }
        }),
        json!({
            "type": "input",
            "block_id": "b_rad",
            "label": { "type": "plain_text", "text": "Rollout" },
            "element": {
                "type": "radio_buttons",
                "action_id": "rad1",
                "options": [{ "text": { "type": "plain_text", "text": "Canary" }, "value": "canary" }],
                "initial_option": { "text": { "type": "plain_text", "text": "Canary" }, "value": "canary" }
            }
        }),
        json!({
            "type": "input",
            "block_id": "b_file",
            "label": { "type": "plain_text", "text": "Logs" },
            "element": { "type": "file_input", "action_id": "fi1", "filetypes": ["txt", "log"], "max_files": 2 }
        }),
    ];

    let message = Message {
        ts: Ts::from("1700000888.000100"),
        attachments: vec![
            // Link unfurl
            Attachment {
                title: Some("Slackless Repo".into()),
                title_link: Some("https://github.com/ankarhem/slackless".into()),
                service_name: Some("GitHub".into()),
                text: Some("Native Slack desktop client in Rust.".into()),
                from_url: Some("https://github.com/ankarhem/slackless".into()),
                fields: vec![AttachmentField {
                    title: Some("Stars".into()),
                    value: Some("100".into()),
                    short: true,
                }],
                ..Default::default()
            },
            // Message unfurl (is_msg_unfurl)
            Attachment {
                is_msg_unfurl: true,
                author_name: Some("Alice".into()),
                text: Some("Quoted earlier message.".into()),
                footer: Some("Posted in #engineering".into()),
                from_url: Some("https://acme.slack.com/archives/C0ENG/p1700000001000100".into()),
                ..Default::default()
            },
        ],
        ..Default::default()
    };

    let fixtures = std::sync::Arc::new(crate::fixtures::load());
    let mut kit_slot = None;
    let win = cx.open_window(
        gpui::size(gpui::px(1100.), gpui::px(2400.)),
        |window, cx| {
            let kit = cx.new(|_| BlockKitState::default());
            kit_slot = Some(kit.clone());
            let host = cx.new(|_| RichKitHost {
                fixtures,
                kit,
                blocks: blocks.clone(),
                message,
            });
            gpui_kit::base::Root::new(host, window, cx)
        },
    );
    let kit = kit_slot.expect("mounted BlockKitState");
    let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });

    // Every rendered block & attachment type must paint non-empty bounds.
    for (label, selector) in [
        ("bar data_visualization", "bk-dataviz-Deploy Latency"),
        ("line data_visualization", "bk-dataviz-Error Rate"),
        ("pie data_visualization", "bk-dataviz-Traffic Split"),
        ("call Join button", "bk-call-join-1700000888.000100-3"),
        ("table block", "bk-table-1700000888.000100-4"),
        ("checkboxes control", "bk-1700000888.000100/b_chk/chk1-yes"),
        (
            "radio_buttons control",
            "bk-1700000888.000100/b_rad/rad1-canary",
        ),
        ("link unfurl attachment", "bk-link-unfurl-0"),
        ("message unfurl attachment", "bk-msg-unfurl-1"),
    ] {
        let bounds = vcx
            .debug_bounds(selector)
            .unwrap_or_else(|| panic!("{label} ({selector}) must render"));
        assert!(
            bounds.size.width > gpui::px(0.) && bounds.size.height > gpui::px(0.),
            "{label} must have non-zero bounds"
        );
    }

    // Dismissing the link unfurl updates dismissed_unfurls and hides only the dismissed card.
    let dismiss_pt = vcx
        .debug_bounds("bk-1700000888.000100-unfurl-0-dismiss")
        .expect("link unfurl dismiss button")
        .center();
    vcx.simulate_click(dismiss_pt, gpui::Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(
            kit.read(cx)
                .dismissed_unfurls
                .contains("1700000888.000100-unfurl-0"),
            "clicking dismiss must record the unfurl key in dismissed_unfurls"
        );
    });
    assert!(
        vcx.debug_bounds("bk-link-unfurl-0").is_none(),
        "dismissed link unfurl must no longer render"
    );
    assert!(
        vcx.debug_bounds("bk-msg-unfurl-1").is_some(),
        "sibling message unfurl must remain visible"
    );

    // Datepicker calendar interaction: open popover, navigate prev/next month, pick a day -> updates choice and closes.
    let dp_key = "1700000888.000100/b_dp/dp1";
    assert!(
        vcx.debug_bounds("bk-cal-1700000888.000100/b_dp/dp1-2026-12-20")
            .is_none(),
        "calendar popover must start closed"
    );
    let dp_trigger = vcx
        .debug_bounds("bk-1700000888.000100/b_dp/dp1")
        .expect("datepicker trigger button")
        .center();
    vcx.simulate_click(dp_trigger, gpui::Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    let prev_btn = vcx
        .debug_bounds("bk-cal-prev-1700000888.000100/b_dp/dp1")
        .expect("calendar prev-month button")
        .center();
    vcx.simulate_click(prev_btn, gpui::Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        assert_eq!(
            kit.read(cx)
                .calendar_months
                .get(dp_key)
                .map(|d| (d.year(), d.month())),
            Some((2026, 11)),
            "clicking prev month must move calendar from Dec 2026 to Nov 2026"
        );
    });
    let next_btn = vcx
        .debug_bounds("bk-cal-next-1700000888.000100/b_dp/dp1")
        .expect("calendar next-month button")
        .center();
    vcx.simulate_click(next_btn, gpui::Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    let day20 = vcx
        .debug_bounds("bk-cal-1700000888.000100/b_dp/dp1-2026-12-20")
        .expect("calendar day 2026-12-20 cell")
        .center();
    vcx.simulate_click(day20, gpui::Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        assert_eq!(
            kit.read(cx).choices.get(dp_key).map(String::as_str),
            Some("2026-12-20"),
            "clicking day cell must store chosen ISO date"
        );
    });
    assert!(
        vcx.debug_bounds("bk-cal-1700000888.000100/b_dp/dp1-2026-12-20")
            .is_none(),
        "picking a date must close the calendar popover"
    );

    vcx.update(|_, cx| {
        let ts = Ts::from("1700000888.000100");
        // Required file_input with no files attached must fail validation with an error on b_file.
        let errs = collect_modal_state_errors(&ts, &blocks, &kit, cx)
            .expect_err("required empty file_input must report validation error");
        assert!(
            errs.contains_key("b_file"),
            "expected validation error on b_file, got: {errs:?}"
        );

        // Once b_file is optional, hydrated picker/input values collect cleanly into modal state.
        let mut optional_blocks = blocks.clone();
        optional_blocks.last_mut().expect("b_file block")["optional"] = json!(true);
        let state =
            collect_modal_state_errors(&ts, &optional_blocks, &kit, cx).expect("valid modal state");
        assert_eq!(state["b_dp"]["dp1"]["selected_date"], "2026-12-20");
        assert_eq!(state["b_tp"]["tp1"]["selected_time"], "14:30");
        assert_eq!(
            state["b_chk"]["chk1"]["selected_options"][0]["value"],
            "yes"
        );
        assert_eq!(state["b_rad"]["rad1"]["selected_option"]["value"], "canary");
    });
}

#[gpui::test]
fn interactive_blocks_selects_video_workflow_and_attachments_emit_expected_outcomes(
    cx: &mut gpui::TestAppContext,
) {
    use gpui::{Modifiers, Render, Window};
    use slackless_core::types::{
        Attachment, AttachmentAction, AttachmentActionOption, AttachmentField, Message,
    };
    use std::cell::RefCell;
    use std::rc::Rc;

    // 1. `collapsed` truncates at 5 lines and at word boundaries past 700 chars.
    let six_lines = "l1\nl2\nl3\nl4\nl5\nl6";
    assert_eq!(blocks::collapsed(six_lines), "l1\nl2\nl3\nl4\nl5…");
    let long_prose = format!("{} tailword", "alpha ".repeat(130));
    let cut = blocks::collapsed(&long_prose);
    assert!(cut.ends_with('…') && cut.chars().count() <= 702);
    assert!(!cut.contains("tailword"));

    struct InteractiveKitHost {
        fixtures: Arc<Fixtures>,
        kit: Entity<BlockKitState>,
        blocks: Vec<Json>,
        message: Message,
        on_action: actions::ActionHandler,
        on_suggest: SuggestHandler,
        on_workflow_details: WorkflowDetailsHandler,
        links: LinkHandler,
    }
    impl Render for InteractiveKitHost {
        fn render(
            &mut self,
            window: &mut Window,
            cx: &mut gpui::Context<Self>,
        ) -> impl IntoElement {
            let ts = self.message.ts.clone();
            prepare_raw_inputs(&self.kit, &ts, &self.blocks, window, cx);
            let kcx = KitCx::new(&self.fixtures, Some(&self.kit), &ts)
                .with_links(self.links.clone())
                .dispatching_actions(self.on_action.clone())
                .with_suggestions(self.on_suggest.clone())
                .with_workflow_details(self.on_workflow_details.clone());
            v_flex()
                .size_full()
                .p_4()
                .gap_2()
                .child(render_raw_blocks(&self.blocks, &kcx, cx))
                .children(attachments::attachments(&self.message, &kcx, cx))
        }
    }

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });

    let ts = Ts::from("1700000777.000100");
    let blocks = vec![
        // ix 0: layout with nested columns containing canvas, list_record, and context chips
        json!({
            "type": "layout",
            "columns": [
                {
                    "blocks": [
                        {
                            "type": "canvas",
                            "title": "Launch Plan",
                            "preview": "Rollout milestones",
                            "url": "https://acme.slack.com/docs/T01/F0CAN"
                        },
                        {
                            "type": "list_record",
                            "title": "Ship v2",
                            "list_title": "Q4 Roadmap",
                            "status": "In Progress",
                            "url": "https://acme.slack.com/lists/T01/F0LIST"
                        }
                    ]
                },
                {
                    "blocks": [{
                        "type": "context",
                        "elements": [
                            { "type": "color", "value": "#2BAC76" },
                            { "type": "work_object", "title": "INC-42", "url": "https://jira.example/INC-42" },
                            { "type": "workflow", "title": "Deploy Prod", "trigger": { "id": "Ft09DEPLOY", "url": "https://slack.com/shortcuts/Ft09DEPLOY/xyz" } },
                            { "type": "url_source", "text": "Runbook", "url": "https://docs.example/runbook" },
                            { "type": "tag", "text": "P1", "color": "danger" },
                            { "type": "citation", "label": "1", "url": "https://docs.example/cite" }
                        ]
                    }]
                }
            ]
        }),
        // ix 1: direct MP4 video with provider icon + thumbnail
        json!({
            "type": "video",
            "title": { "type": "plain_text", "text": "Demo Clip" },
            "description": { "type": "plain_text", "text": "Short walkthrough" },
            "provider_name": "Loom",
            "provider_icon_url": "https://example.com/icon.png",
            "thumbnail_url": "https://example.com/thumb.png",
            "video_url": "https://files.slack.com/files/demo.mp4"
        }),
        // ix 2: external video URL (routes via LinkHandler)
        json!({
            "type": "video",
            "title": { "type": "plain_text", "text": "External Talk" },
            "thumbnail_url": "https://example.com/ext.png",
            "title_url": "https://youtube.com/watch?v=abc"
        }),
        // ix 3: alert, card, task_card, data_table
        json!({ "type": "alert", "title": "Heads up", "text": "Maintenance window", "style": "warning" }),
        json!({
            "type": "card",
            "title": "Service Card",
            "subtitle": "Production",
            "blocks": [{ "type": "section", "text": { "type": "mrkdwn", "text": "*Healthy*" } }]
        }),
        json!({
            "type": "task_card",
            "title": "Verify migrations",
            "status": "complete",
            "details": "All 12 applied"
        }),
        json!({
            "type": "data_table",
            "columns": [{ "key": "svc", "label": "Service" }, { "key": "ms", "label": "p95" }],
            "rows": [{ "svc": "checkout", "ms": "18ms" }]
        }),
        // ix 7: interactive actions (external_select with min_query_length, multi_static_select, checkboxes, radios)
        json!({
            "type": "actions",
            "block_id": "act_blk",
            "elements": [
                {
                    "type": "external_select",
                    "action_id": "ext1",
                    "min_query_length": 2,
                    "placeholder": { "type": "plain_text", "text": "Pick issue" },
                    "initial_option": { "text": { "type": "plain_text", "text": "Bug #1" }, "value": "b1" }
                },
                {
                    "type": "multi_static_select",
                    "action_id": "ms1",
                    "placeholder": { "type": "plain_text", "text": "Tags" },
                    "options": [
                        { "text": { "type": "plain_text", "text": "Backend" }, "value": "be" },
                        { "text": { "type": "plain_text", "text": "GUI" }, "value": "gui" }
                    ],
                    "initial_options": [{ "text": { "type": "plain_text", "text": "Backend" }, "value": "be" }]
                },
                {
                    "type": "checkboxes",
                    "action_id": "chk1",
                    "options": [
                        {
                            "text": { "type": "mrkdwn", "text": "*Notify* channel" },
                            "value": "notify",
                            "description": { "type": "plain_text", "text": "Posts a summary" }
                        }
                    ]
                },
                {
                    "type": "radio_buttons",
                    "action_id": "rad1",
                    "options": [
                        {
                            "text": { "type": "mrkdwn", "text": "*Canary* rollout" },
                            "value": "canary",
                            "description": { "type": "plain_text", "text": "5% traffic first" }
                        },
                        {
                            "text": { "type": "plain_text", "text": "Full rollout" },
                            "value": "full"
                        }
                    ],
                    "initial_option": { "text": { "type": "plain_text", "text": "Canary rollout" }, "value": "canary" }
                }
            ]
        }),
    ];

    let message = Message {
        ts: ts.clone(),
        attachments: vec![
            Attachment {
                is_msg_unfurl: true,
                author_name: Some("Alice".into()),
                author_icon: Some("https://example.com/alice.png".into()),
                ts: Some("1700000100.000100".into()),
                text: Some("Original message".into()),
                image_url: Some("https://example.com/snap.png".into()),
                from_url: Some("https://acme.slack.com/archives/C01/p1700000100000100".into()),
                footer: Some("Posted in #eng".into()),
                ..Default::default()
            },
            Attachment {
                service_name: Some("YouTube".into()),
                service_icon: Some("https://example.com/yt.png".into()),
                title: Some("Rust GPUI Talk".into()),
                title_link: Some("https://youtube.com/watch?v=gpui".into()),
                text: Some("Deep dive into GPUI layout.".into()),
                from_url: Some("https://youtube.com/watch?v=gpui".into()),
                thumb_url: Some("https://example.com/yt-thumb.png".into()),
                footer: Some("YouTube".into()),
                ..Default::default()
            },
            Attachment {
                id: Some(1),
                callback_id: Some("cb_legacy".into()),
                color: Some("#2BAC76".into()),
                pretext: Some("Alert pretext".into()),
                author_name: Some("Ops".into()),
                author_link: Some("https://ops.example".into()),
                title: Some("Incident #9".into()),
                title_link: Some("https://ops.example/9".into()),
                text: Some(six_lines.to_owned()),
                thumb_url: Some("https://ops.example/thumb.png".into()),
                fields: vec![AttachmentField {
                    title: Some("Owner".into()),
                    value: Some("Core".into()),
                    short: true,
                }],
                actions: vec![
                    AttachmentAction {
                        id: Some("1".into()),
                        name: "assign".into(),
                        text: "Assign".into(),
                        kind: "select".into(),
                        options: vec![AttachmentActionOption {
                            text: "Alice".into(),
                            value: "alice".into(),
                            description: None,
                        }],
                        ..Default::default()
                    },
                    AttachmentAction {
                        id: Some("2".into()),
                        name: "ext_owner".into(),
                        text: "Find owner".into(),
                        kind: "select".into(),
                        data_source: Some("external".into()),
                        ..Default::default()
                    },
                ],
                ..Default::default()
            },
        ],
        ..Default::default()
    };

    let dispatched: Rc<RefCell<Vec<actions::MessageAction>>> = Rc::new(RefCell::new(Vec::new()));
    let dispatched_cb = dispatched.clone();
    let on_action: actions::ActionHandler = Rc::new(move |act, _, _| {
        dispatched_cb.borrow_mut().push(act);
    });
    let suggests: Rc<RefCell<Vec<SuggestRequest>>> = Rc::new(RefCell::new(Vec::new()));
    let suggests_cb = suggests.clone();
    let on_suggest: SuggestHandler = Rc::new(move |req, _| {
        suggests_cb.borrow_mut().push(req);
    });
    let wf_reqs: Rc<RefCell<Vec<WorkflowDetailsRequest>>> = Rc::new(RefCell::new(Vec::new()));
    let wf_cb = wf_reqs.clone();
    let on_workflow_details: WorkflowDetailsHandler = Rc::new(move |req, _, _| {
        wf_cb.borrow_mut().push(req);
    });
    let links_opened: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
    let links_cb = links_opened.clone();
    let links: LinkHandler = Rc::new(move |target, _, _| {
        if let LinkTarget::Url(u) = target {
            links_cb.borrow_mut().push(u.to_string());
        }
    });

    let fixtures = Arc::new(crate::fixtures::load());
    let kit_slot: Rc<RefCell<Option<Entity<BlockKitState>>>> = Rc::new(RefCell::new(None));
    let kit_slot_in = kit_slot.clone();
    let win = cx.open_window(
        gpui::size(gpui::px(1100.), gpui::px(3600.)),
        move |window, cx| {
            let kit = cx.new(|_| BlockKitState::default());
            *kit_slot_in.borrow_mut() = Some(kit.clone());
            let host = cx.new(|_| InteractiveKitHost {
                fixtures,
                kit,
                blocks: blocks.clone(),
                message,
                on_action,
                on_suggest,
                on_workflow_details,
                links,
            });
            gpui_kit::base::Root::new(host, window, cx)
        },
    );
    let kit = kit_slot.borrow_mut().take().expect("mounted BlockKitState");
    let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });

    // 2. Workflow chip info button invokes WorkflowDetailsHandler and copy button writes clipboard.
    let wf_info_pt = vcx
        .debug_bounds("bk-wf-info-1700000777.000100-211")
        .expect("workflow info button")
        .center();
    vcx.simulate_click(wf_info_pt, Modifiers::default());
    vcx.run_until_parked();
    assert_eq!(wf_reqs.borrow().len(), 1);
    assert_eq!(
        wf_reqs.borrow()[0].trigger_id.as_deref(),
        Some("Ft09DEPLOY")
    );

    let wf_copy_pt = vcx
        .debug_bounds("bk-wf-copy-1700000777.000100-211")
        .expect("workflow copy button")
        .center();
    vcx.simulate_click(wf_copy_pt, Modifiers::default());
    vcx.run_until_parked();
    let copied = vcx.read(|cx| cx.read_from_clipboard().and_then(|c| c.text()));
    assert_eq!(
        copied.as_deref(),
        Some("https://slack.com/shortcuts/Ft09DEPLOY/xyz")
    );

    // 3. Clicking checkbox and radio updates BlockKitState and dispatches BlockAction payloads.
    let chk_key = "1700000777.000100/act_blk/chk1";
    let chk_pt = vcx
        .debug_bounds("bk-1700000777.000100/act_blk/chk1-notify")
        .expect("checkbox")
        .center();
    vcx.simulate_click(chk_pt, Modifiers::default());
    vcx.run_until_parked();
    assert!(vcx.read(|cx| {
        kit.read(cx)
            .checked
            .get(chk_key)
            .is_some_and(|s| s.contains("notify"))
    }));

    let rad_key = "1700000777.000100/act_blk/rad1";
    let rad_pt = vcx
        .debug_bounds("bk-1700000777.000100/act_blk/rad1-full")
        .expect("radio button")
        .center();
    vcx.simulate_click(rad_pt, Modifiers::default());
    vcx.run_until_parked();
    assert_eq!(
        vcx.read(|cx| kit.read(cx).choices.get(rad_key).cloned()),
        Some("full".to_owned())
    );
    assert_eq!(
        dispatched.borrow().len(),
        2,
        "checkbox and radio clicks must dispatch two BlockAction events"
    );

    // 4. External select honors min_query_length=2, then emits SuggestRequest and updates loading state.
    let ext_key = "1700000777.000100/act_blk/ext1";
    let ext_btn = vcx
        .debug_bounds("bk-ext-load-1700000777.000100/act_blk/ext1")
        .expect("external select search button")
        .center();
    vcx.simulate_click(ext_btn, Modifiers::default());
    vcx.run_until_parked();
    assert!(
        suggests.borrow().is_empty(),
        "empty query below min_query_length=2 must not trigger blocks.suggestions"
    );
    vcx.update(|window, cx| {
        let q = kit
            .read(cx)
            .suggestion_queries
            .get(ext_key)
            .cloned()
            .expect("prepared external_select query input");
        q.update(cx, |inp, cx| inp.set_value("rust", window, cx));
        let _ = window.draw(cx);
    });
    vcx.simulate_click(ext_btn, Modifiers::default());
    vcx.run_until_parked();
    assert_eq!(suggests.borrow().len(), 1);
    assert_eq!(suggests.borrow()[0].value, "rust");
    assert!(vcx.read(|cx| kit.read(cx).suggestions_loading.contains(ext_key)));

    // 5. Legacy external attachment select emits SuggestRequest with legacy_attachment metadata.
    let leg_btn = vcx
        .debug_bounds("bk-att-ext-load-1700000777.000100-att-2-act-1")
        .expect("legacy external select load button")
        .center();
    vcx.simulate_click(leg_btn, Modifiers::default());
    vcx.run_until_parked();
    assert_eq!(suggests.borrow().len(), 2);
    assert_eq!(
        suggests.borrow()[1]
            .legacy_attachment
            .as_ref()
            .map(|t| t.callback_id.as_str()),
        Some("cb_legacy")
    );

    // 6. External video thumbnail routes URL via LinkHandler; direct MP4 activates inline player controls.
    let ext_vid_pt = vcx
        .debug_bounds("bk-video-thumb-1700000777.000100-2")
        .expect("external video thumbnail")
        .center();
    vcx.simulate_click(ext_vid_pt, Modifiers::default());
    vcx.run_until_parked();
    assert_eq!(
        links_opened.borrow().as_slice(),
        ["https://youtube.com/watch?v=abc"]
    );

    // Clicking a direct MP4 thumbnail without a signed-in fetcher does not start playback;
    // once an inline video session is active, its player controls render and Close stops it.
    let vid_id = "bk-video-1700000777.000100-1";
    let mp4_vid_pt = vcx
        .debug_bounds("bk-video-thumb-1700000777.000100-1")
        .expect("direct mp4 video thumbnail")
        .center();
    vcx.simulate_click(mp4_vid_pt, Modifiers::default());
    vcx.run_until_parked();
    assert!(
        vcx.read(|cx| crate::media::inline_video_snapshot(vid_id, cx).is_none()),
        "signed-out direct MP4 click must not start playback"
    );

    vcx.update(|window, cx| {
        crate::media::seed_inline_video_for_test(
            crate::media::InlineVideoMeta {
                file_id: vid_id.to_owned(),
                title: "Demo Clip".to_owned(),
                url: "https://files.slack.com/files/demo.mp4".to_owned(),
                ext: "mp4".to_owned(),
                ..Default::default()
            },
            true,
            true,
            cx,
        );
        let _ = window.draw(cx);
    });
    assert!(
        vcx.read(|cx| crate::media::inline_video_snapshot(vid_id, cx).is_some()),
        "seeded inline video must render active player snapshot"
    );
    let close_pt = vcx
        .debug_bounds("bk-video-close-1700000777.000100-1")
        .expect("video close button")
        .center();
    vcx.simulate_click(close_pt, Modifiers::default());
    vcx.run_until_parked();
    assert!(
        vcx.read(|cx| crate::media::inline_video_snapshot(vid_id, cx).is_none()),
        "clicking close must stop the inline video player"
    );
}

#[gpui::test]
fn message_unfurl_variants_and_legacy_selects_render_and_route_links(
    cx: &mut gpui::TestAppContext,
) {
    use std::cell::RefCell;
    use std::rc::Rc;

    use gpui::{AppContext as _, Modifiers, ParentElement as _, Styled as _};
    use slackless_core::types::{
        Attachment, AttachmentAction, AttachmentActionOption, AttachmentActionOptionGroup,
        Conversation, Message,
    };

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });
    let mut fx = crate::fixtures::load();
    fx.sample = false;
    let arch_ch = ChannelId::from("C0ARCH1");
    let priv_ch = ChannelId::from("C0PRIV1");
    fx.channels.push(Conversation {
        id: arch_ch.clone(),
        name: Some("old-releases".into()),
        is_channel: true,
        is_archived: true,
        ..Default::default()
    });
    fx.channels.push(Conversation {
        id: priv_ch.clone(),
        name: Some("secret-ops".into()),
        is_channel: true,
        is_private: true,
        ..Default::default()
    });
    let fx = Arc::new(fx);
    let ts = Ts::from("1700009999.000100");

    let mut unfurl_arch = Attachment {
        is_msg_unfurl: true,
        channel_id: Some(arch_ch.clone()),
        author_name: Some("External Bot".into()),
        author_icon: Some("https://avatars.slack-edge.com/ext.png".into()),
        text: Some("Archived release announcement".into()),
        ts: Some(serde_json::json!("1700000100.000100")),
        ..Default::default()
    };
    unfurl_arch
        .extra
        .insert("author_id".into(), serde_json::json!("U0EXT999"));
    unfurl_arch
        .extra
        .insert("is_thread_root_unfurl".into(), serde_json::json!(true));

    let mut unfurl_priv = Attachment {
        is_msg_unfurl: true,
        channel_id: Some(priv_ch.clone()),
        author_name: Some("Alice".into()),
        blocks: vec![
            serde_json::from_value(serde_json::json!({
                "type": "section",
                "text": { "type": "mrkdwn", "text": "*Private thread reply*" }
            }))
            .expect("section block"),
        ],
        ..Default::default()
    };
    unfurl_priv
        .extra
        .insert("is_reply_unfurl".into(), serde_json::json!(true));

    let legacy_card = Attachment {
        id: Some(7),
        callback_id: Some("cb_triage".into()),
        title: Some("Incident Triage".into()),
        text: Some("Pick severity and owner".into()),
        color: Some("#e01e5a".into()),
        actions: vec![
            AttachmentAction {
                id: Some("1".into()),
                name: "severity".into(),
                text: "Severity".into(),
                kind: "select".into(),
                option_groups: vec![AttachmentActionOptionGroup {
                    text: "Priority".into(),
                    options: vec![
                        AttachmentActionOption {
                            text: "SEV-1".into(),
                            value: "sev1".into(),
                            description: None,
                        },
                        AttachmentActionOption {
                            text: "SEV-2".into(),
                            value: "sev2".into(),
                            description: None,
                        },
                    ],
                }],
                selected_options: vec![AttachmentActionOption {
                    text: "SEV-1".into(),
                    value: "sev1".into(),
                    description: None,
                }],
                ..Default::default()
            },
            AttachmentAction {
                id: Some("2".into()),
                name: "owner".into(),
                text: "Pick owner".into(),
                kind: "select".into(),
                data_source: Some("users".into()),
                ..Default::default()
            },
            AttachmentAction {
                id: Some("3".into()),
                name: "dest".into(),
                text: "Pick channel".into(),
                kind: "select".into(),
                data_source: Some("channels".into()),
                ..Default::default()
            },
        ],
        ..Default::default()
    };

    let attachments = vec![unfurl_arch, unfurl_priv, legacy_card];
    let routed_links: Rc<RefCell<Vec<crate::messages::LinkTarget>>> =
        Rc::new(RefCell::new(Vec::new()));
    let links_cb = routed_links.clone();

    struct AttHost {
        fx: Arc<Fixtures>,
        kit: gpui::Entity<BlockKitState>,
        ts: Ts,
        attachments: Vec<Attachment>,
        links: crate::messages::LinkHandler,
    }
    impl gpui::Render for AttHost {
        fn render(
            &mut self,
            _window: &mut gpui::Window,
            cx: &mut gpui::Context<Self>,
        ) -> impl gpui::IntoElement {
            let mut kcx = KitCx::new(&self.fx, Some(&self.kit), &self.ts);
            kcx.on_action = Some(Rc::new(|_, _, _| {}));
            kcx.links = Some(self.links.clone());
            let msg = Message {
                ts: self.ts.clone(),
                attachments: self.attachments.clone(),
                ..Default::default()
            };
            gpui::div()
                .size_full()
                .children(crate::blockkit::attachments(&msg, &kcx, cx))
        }
    }

    let win = cx.open_window(
        gpui::size(gpui::px(820.), gpui::px(760.)),
        move |window, cx| {
            let kit = cx.new(|_| BlockKitState::default());
            let links: crate::messages::LinkHandler = Rc::new(move |target, _, _| {
                links_cb.borrow_mut().push(target);
            });
            let host = cx.new(|_| AttHost {
                fx,
                kit,
                ts,
                attachments,
                links,
            });
            gpui_kit::component::Root::new(host, window, cx)
        },
    );
    let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });

    for sel in [
        "bk-msg-unfurl-0",
        "bk-msg-unfurl-1",
        "bk-att-sel-1700009999.000100-att-2-act-0",
        "bk-att-sel-1700009999.000100-att-2-act-1",
        "bk-att-sel-1700009999.000100-att-2-act-2",
    ] {
        assert!(
            vcx.debug_bounds(sel).is_some(),
            "expected attachment element {sel} to render"
        );
    }

    // Clicking the archived channel "Thread in #old-releases (archived)" routes LinkTarget::Channel(arch_ch).
    let posted_in_pt = vcx
        .debug_bounds("bk-1700009999.000100-att-0-posted-in")
        .expect("unfurl posted-in link")
        .center();
    vcx.simulate_click(posted_in_pt, Modifiers::default());
    vcx.run_until_parked();
    assert!(
        routed_links
            .borrow()
            .iter()
            .any(|t| matches!(t, crate::messages::LinkTarget::Channel(ch) if *ch == arch_ch)),
        "clicking posted-in link must route LinkTarget::Channel(arch_ch)"
    );

    // Open the severity legacy select dropdown to exercise its lazy option_groups builder.
    let sel_pt = vcx
        .debug_bounds("bk-att-sel-1700009999.000100-att-2-act-0")
        .expect("severity select")
        .center();
    vcx.simulate_click(sel_pt, Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
}

#[gpui::test]
fn blockkit_buttons_workflow_buttons_confirm_dialog_and_overflow_menus_dispatch_actions(
    cx: &mut gpui::TestAppContext,
) {
    use gpui::Modifiers;
    use gpui_kit::component::WindowExt as _;
    use std::cell::RefCell;

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });
    let fx = Arc::new(crate::fixtures::load());
    let me = fx.self_user.as_str().to_owned();
    let ts = Ts::from("1700009950.000100");
    let blocks = vec![json!({
        "type": "actions",
        "block_id": "act_btns",
        "elements": [
            {
                "type": "button",
                "action_id": "btn_primary",
                "style": "primary",
                "value": "approve",
                "text": { "type": "plain_text", "text": "Approve" },
                "accessibility_label": "Approve request"
            },
            {
                "type": "button",
                "action_id": "btn_confirm",
                "style": "danger",
                "value": "nuke",
                "text": { "type": "plain_text", "text": "Delete" },
                "confirm": {
                    "title": { "type": "plain_text", "text": "Are you sure?" },
                    "text": { "type": "mrkdwn", "text": "This cannot be undone." },
                    "confirm": { "type": "plain_text", "text": "Yes, delete" },
                    "deny": { "type": "plain_text", "text": "Cancel" }
                }
            },
            {
                "type": "workflow_button",
                "action_id": "wf_hidden",
                "text": { "type": "plain_text", "text": "Hidden WF" },
                "workflow": {
                    "trigger": {
                        "url": "https://slack.com/shortcuts/FtHIDE/abc",
                        "visible_to_user_ids": ["U_SOMEONE_ELSE"]
                    }
                }
            },
            {
                "type": "workflow_button",
                "action_id": "wf_url",
                "style": "primary",
                "text": { "type": "plain_text", "text": "Run Deploy" },
                "workflow": {
                    "trigger": {
                        "url": "https://slack.com/shortcuts/FtRUN/xyz",
                        "visible_to_user_ids": [me]
                    }
                }
            },
            {
                "type": "workflow_button",
                "action_id": "wf_action",
                "style": "danger",
                "text": { "type": "plain_text", "text": "Trigger Local" }
            },
            {
                "type": "overflow",
                "action_id": "ovf_1",
                "options": [
                    { "text": { "type": "plain_text", "text": "Archive" }, "value": "arch" },
                    {
                        "text": { "type": "plain_text", "text": "Open Docs" },
                        "value": "docs",
                        "url": "https://docs.example.test"
                    }
                ]
            }
        ]
    })];

    let actions_fired: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
    let act_cb = actions_fired.clone();
    let links_fired: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
    let lnk_cb = links_fired.clone();

    struct BtnHost {
        fx: Arc<Fixtures>,
        kit: gpui::Entity<BlockKitState>,
        ts: Ts,
        blocks: Vec<Json>,
        on_action: crate::actions::ActionHandler,
        links: crate::messages::LinkHandler,
    }
    impl gpui::Render for BtnHost {
        fn render(
            &mut self,
            _window: &mut gpui::Window,
            cx: &mut gpui::Context<Self>,
        ) -> impl gpui::IntoElement {
            let mut kcx = KitCx::new(&self.fx, Some(&self.kit), &self.ts);
            kcx.on_action = Some(self.on_action.clone());
            kcx.links = Some(self.links.clone());
            kcx.on_workflow_details = Some(Rc::new(|_, _, _| {}));
            gpui::div()
                .size_full()
                .p_4()
                .child(render_raw_blocks(&self.blocks, &kcx, cx))
        }
    }

    let win = cx.open_window(
        gpui::size(gpui::px(820.), gpui::px(500.)),
        move |window, cx| {
            let kit = cx.new(|_| BlockKitState::default());
            let on_action: crate::actions::ActionHandler = Rc::new(move |act, _, _| {
                if let crate::actions::MessageAction::BlockAction { action, .. } = act {
                    act_cb
                        .borrow_mut()
                        .push(action["action_id"].as_str().unwrap_or("").to_owned());
                }
            });
            let links: crate::messages::LinkHandler = Rc::new(move |target, _, _| {
                if let crate::messages::LinkTarget::Url(u) = target {
                    lnk_cb.borrow_mut().push(u.to_string());
                }
            });
            let host = cx.new(|_| BtnHost {
                fx,
                kit,
                ts,
                blocks,
                on_action,
                links,
            });
            gpui_kit::component::Root::new(host, window, cx)
        },
    );
    let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });

    // Hidden workflow button must NOT render for another user.
    assert!(
        vcx.debug_bounds("bk-wf-1700009950.000100/act_btns/wf_hidden")
            .is_none(),
        "workflow_button restricted to another user must not render"
    );

    // 1. Primary button dispatches BlockAction immediately.
    let btn0 = vcx
        .debug_bounds("bk-1700009950.000100/act_btns/btn_primary")
        .expect("primary button")
        .center();
    vcx.simulate_click(btn0, Modifiers::default());
    vcx.run_until_parked();
    assert!(actions_fired.borrow().contains(&"btn_primary".to_owned()));

    // 2. Danger button with confirm opens a confirmation dialog.
    let btn1 = vcx
        .debug_bounds("bk-1700009950.000100/act_btns/btn_confirm")
        .expect("confirm button")
        .center();
    vcx.simulate_click(btn1, Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(
            window.has_active_dialog(cx),
            "button with confirm object must open confirmation dialog"
        );
        window.close_dialog(cx);
    });

    // 3. Visible workflow_button with trigger URL routes LinkTarget::Url; local workflow_button dispatches BlockAction.
    let wf_url_pt = vcx
        .debug_bounds("bk-wf-1700009950.000100/act_btns/wf_url")
        .expect("workflow url button")
        .center();
    vcx.simulate_click(wf_url_pt, Modifiers::default());
    let wf_act_pt = vcx
        .debug_bounds("bk-wf-1700009950.000100/act_btns/wf_action")
        .expect("workflow action button")
        .center();
    vcx.simulate_click(wf_act_pt, Modifiers::default());
    vcx.run_until_parked();
    assert!(links_fired.borrow().iter().any(|u| u.contains("FtRUN")));
    assert!(actions_fired.borrow().contains(&"wf_action".to_owned()));

    // 4. Open workflow options dropdown & overflow menu dropdown.
    let wf_more = vcx
        .debug_bounds("bk-wf-more-1700009950.000100/act_btns/wf_url")
        .expect("workflow more dropdown")
        .center();
    vcx.simulate_click(wf_more, Modifiers::default());
    vcx.run_until_parked();
    vcx.simulate_keystrokes("escape");
    let ovf_pt = vcx
        .debug_bounds("bk-1700009950.000100/act_btns/ovf_1")
        .expect("overflow menu button")
        .center();
    vcx.simulate_click(ovf_pt, Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
}

#[gpui::test]
fn blockkit_validation_rich_cards_tables_file_input_and_video_call_unfurls_work(
    cx: &mut gpui::TestAppContext,
) {
    use gpui::{AppContext as _, IntoElement, Modifiers, Render};
    use slackless_core::types::{Attachment, AttachmentField, Message, Ts};
    use std::cell::RefCell;

    // 1. Table-driven validation tests for plain_text, email, url, and number Block Kit inputs.
    let validation_cases: &[(Json, &str, bool)] = &[
        (
            serde_json::json!({"type": "plain_text_input", "min_length": 4, "max_length": 8}),
            "abc",
            false,
        ),
        (
            serde_json::json!({"type": "plain_text_input", "min_length": 4, "max_length": 8}),
            "123456789",
            false,
        ),
        (
            serde_json::json!({"type": "plain_text_input", "min_length": 4, "max_length": 8}),
            "hello",
            true,
        ),
        (
            serde_json::json!({"type": "email_text_input"}),
            "bad-email",
            false,
        ),
        (
            serde_json::json!({"type": "email_text_input"}),
            "ops@example.com",
            true,
        ),
        (
            serde_json::json!({"type": "url_text_input"}),
            "ftp://invalid",
            false,
        ),
        (
            serde_json::json!({"type": "url_text_input"}),
            "https://example.com/path",
            true,
        ),
        (
            serde_json::json!({"type": "number_input", "is_decimal_allowed": false, "min_value": "1", "max_value": "10"}),
            "3.5",
            false,
        ),
        (
            serde_json::json!({"type": "number_input", "is_decimal_allowed": true, "min_value": 1.0, "max_value": 10.0}),
            "0.5",
            false,
        ),
        (
            serde_json::json!({"type": "number_input", "is_decimal_allowed": true, "min_value": 1.0, "max_value": 10.0}),
            "12.5",
            false,
        ),
        (
            serde_json::json!({"type": "number_input", "is_decimal_allowed": true, "min_value": 1.0, "max_value": 10.0}),
            "4.5",
            true,
        ),
    ];
    for (el, val, expect_ok) in validation_cases {
        let err = super::elements::validate_text_input(el, val);
        assert_eq!(
            err.is_none(),
            *expect_ok,
            "validate_text_input({el}, {val:?}) returned {err:?}"
        );
    }

    // 2. Render alert, card, task_card, file, data_visualization, layout, table, file_input,
    //    and video/call link unfurls, and assert click routing + file_input clearing.
    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });

    let ts = Ts::from("1700009980.000100");
    let blocks: Vec<Json> = vec![
        serde_json::json!({
            "type": "alert",
            "style": "danger",
            "title": "Deployment blocked",
            "text": "Smoke suite failed.",
            "blocks": [{"type": "divider"}]
        }),
        serde_json::json!({
            "type": "alert",
            "severity": "warning",
            "text": {"type": "mrkdwn", "text": "High latency"}
        }),
        serde_json::json!({
            "type": "alert",
            "variant": "success",
            "message": "All checks green"
        }),
        serde_json::json!({
            "type": "card",
            "title": "Release Checklist",
            "title_url": "https://example.invalid/release",
            "slack_icon": "canvas",
            "subtitle": "v2.4",
            "fields": [{"type": "mrkdwn", "text": "*Owner*\nCore"}]
        }),
        serde_json::json!({
            "type": "card",
            "title": "Icon Card",
            "icon_url": "https://example.invalid/icon.png",
            "icon": "warning"
        }),
        serde_json::json!({
            "type": "task_card",
            "task_id": "t1",
            "title": "Run migration",
            "status": "complete",
            "details": {"type": "plain_text", "text": "Zero downtime"},
            "output": {"type": "plain_text", "text": "12 tables migrated"}
        }),
        serde_json::json!({
            "type": "file",
            "external_id": "EXT1",
            "source": "remote"
        }),
        serde_json::json!({
            "type": "data_visualization",
            "title": "Errors",
            "data": [{"label": "5xx", "value": 3}]
        }),
        serde_json::json!({
            "type": "layout",
            "elements": [
                {"type": "canvas", "title": "Spec", "url": "https://example.invalid/canvas/F1"},
                {"type": "list_record", "title": "Fix bug", "url": "https://example.invalid/list/L1"},
                {"type": "work_object", "title": "PROJ-12", "url": "https://example.invalid/jira/12"},
                {"type": "workflow_link", "title": "Deploy", "url": "https://slack.com/shortcuts/Ft1"},
                {"type": "url_source", "title": "Docs", "url": "https://example.invalid/docs"},
                {"type": "tag", "text": "P1"},
                {"type": "citation", "title": "RFC-1", "url": "https://example.invalid/rfc"}
            ]
        }),
        serde_json::json!({
            "type": "table",
            "rows": [
                [{"type": "raw_text", "text": "Service"}, {"type": "raw_text", "text": "Status"}],
                [{"type": "raw_text", "text": "API"}, {"type": "raw_text", "text": "OK"}]
            ]
        }),
        serde_json::json!({
            "type": "input",
            "block_id": "file_blk",
            "label": {"type": "plain_text", "text": "Logs"},
            "element": {"type": "file_input", "action_id": "log_files", "max_files": 3}
        }),
    ];
    let mut video_extra = serde_json::Map::new();
    video_extra.insert("video_html".into(), serde_json::json!("<iframe/>"));
    let msg = Message {
        ts: ts.clone(),
        attachments: vec![
            Attachment {
                title: Some("Sprint Standup".into()),
                from_url: Some("https://us02web.zoom.us/j/123456789".into()),
                title_link: Some("https://us02web.zoom.us/j/123456789".into()),
                text: Some("Daily sync call".into()),
                service_name: Some("Zoom".into()),
                thumb_url: Some("https://example.invalid/zoom.png".into()),
                extra: video_extra,
                ..Default::default()
            },
            Attachment {
                title: Some("Build report".into()),
                fields: vec![AttachmentField {
                    title: Some("Branch".into()),
                    value: Some("main".into()),
                    short: true,
                }],
                ..Default::default()
            },
        ],
        ..Default::default()
    };

    struct RichKitHost {
        fx: Arc<crate::fixtures::Fixtures>,
        kit: Entity<BlockKitState>,
        ts: Ts,
        blocks: Vec<Json>,
        msg: Message,
        links: LinkHandler,
    }
    impl Render for RichKitHost {
        fn render(&mut self, _: &mut Window, cx: &mut gpui::Context<Self>) -> impl IntoElement {
            let kcx =
                KitCx::new(&self.fx, Some(&self.kit), &self.ts).with_links(self.links.clone());
            let mut root =
                v_flex()
                    .size_full()
                    .gap_2()
                    .child(render_raw_blocks(&self.blocks, &kcx, cx));
            if let Some(el) = attachments(&self.msg, &kcx, cx) {
                root = root.child(el);
            }
            root
        }
    }

    let links_opened: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
    let links_cb = links_opened.clone();
    let links: LinkHandler = Rc::new(move |target, _, _| {
        if let LinkTarget::Url(u) = target {
            links_cb.borrow_mut().push(u.to_string());
        }
    });
    let kit_slot = Rc::new(RefCell::new(None));
    let kit_slot_in = kit_slot.clone();
    let file_key = format!("{}/file_blk/log_files", ts.as_str());
    let file_key_in = file_key.clone();
    let win = cx.open_window(
        gpui::size(gpui::px(1000.), gpui::px(2400.)),
        move |window, cx| {
            let fx = Arc::new(crate::fixtures::load());
            let kit = cx.new(|_| {
                let mut st = BlockKitState::default();
                st.files.insert(file_key_in, vec!["trace.log".into()]);
                st
            });
            *kit_slot_in.borrow_mut() = Some(kit.clone());
            let host = cx.new(|_| RichKitHost {
                fx,
                kit,
                ts,
                blocks,
                msg,
                links,
            });
            gpui_kit::base::Root::new(host, window, cx)
        },
    );
    let kit = kit_slot.borrow_mut().take().expect("BlockKitState");
    let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });

    // Click Zoom call join button and video unfurl play overlay -> both route the Zoom URL.
    for sel in [
        "bk-1700009980.000100-att-0-call-join",
        "bk-1700009980.000100-att-0-play",
    ] {
        let pt = vcx.debug_bounds(sel).expect(sel).center();
        vcx.simulate_click(pt, Modifiers::default());
        vcx.run_until_parked();
    }
    assert_eq!(
        links_opened
            .borrow()
            .iter()
            .filter(|u| u.contains("zoom.us"))
            .count(),
        2,
        "clicking Zoom join button and video play overlay must both route Zoom URL"
    );

    // Click file_input clear button -> removes seeded files from BlockKitState.
    let clear_sel: &'static str = Box::leak(format!("bk-file-clear-{file_key}").into_boxed_str());
    let clear_pt = vcx.debug_bounds(clear_sel).expect(clear_sel).center();
    vcx.simulate_click(clear_pt, Modifiers::default());
    vcx.run_until_parked();
    assert!(
        vcx.read(|cx| !kit.read(cx).files.contains_key(&file_key)),
        "clicking file_input clear button must clear selected files"
    );
}

#[gpui::test]
fn blockkit_multi_and_single_selects_dispatch_typed_payloads(cx: &mut gpui::TestAppContext) {
    use gpui::Modifiers;
    use std::cell::RefCell;

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });
    let fx = Arc::new(crate::fixtures::load());
    let ts = Ts::from("1700009991.000100");
    let blocks = vec![json!({
        "type": "actions",
        "block_id": "blk_sel",
        "elements": [
            {
                "type": "multi_static_select",
                "action_id": "ms_static",
                "placeholder": { "type": "plain_text", "text": "Tags" },
                "options": [
                    { "text": { "type": "plain_text", "text": "Alpha" }, "value": "alpha" },
                    { "text": { "type": "plain_text", "text": "Beta" }, "value": "beta" }
                ]
            },
            {
                "type": "multi_users_select",
                "action_id": "ms_users",
                "placeholder": { "type": "plain_text", "text": "Reviewers" }
            },
            {
                "type": "multi_conversations_select",
                "action_id": "ms_convs",
                "placeholder": { "type": "plain_text", "text": "Conversations" }
            },
            {
                "type": "multi_channels_select",
                "action_id": "ms_chans",
                "placeholder": { "type": "plain_text", "text": "Channels" }
            },
            {
                "type": "static_select",
                "action_id": "ss_static",
                "placeholder": { "type": "plain_text", "text": "Env" },
                "options": [
                    { "text": { "type": "plain_text", "text": "Prod" }, "value": "prod" }
                ]
            },
            {
                "type": "users_select",
                "action_id": "ss_users",
                "placeholder": { "type": "plain_text", "text": "Owner" }
            },
            {
                "type": "conversations_select",
                "action_id": "ss_convs",
                "placeholder": { "type": "plain_text", "text": "Target" }
            },
            {
                "type": "channels_select",
                "action_id": "ss_chans",
                "placeholder": { "type": "plain_text", "text": "Channel" }
            }
        ]
    })];

    let dispatched: Rc<RefCell<Vec<Json>>> = Rc::new(RefCell::new(Vec::new()));
    let disp_in = dispatched.clone();
    struct SelectHost {
        fx: Arc<Fixtures>,
        kit: Entity<BlockKitState>,
        ts: Ts,
        blocks: Vec<Json>,
        on_action: crate::actions::ActionHandler,
    }
    impl gpui::Render for SelectHost {
        fn render(&mut self, _: &mut Window, cx: &mut gpui::Context<Self>) -> impl IntoElement {
            let mut kcx = KitCx::new(&self.fx, Some(&self.kit), &self.ts);
            kcx.on_action = Some(self.on_action.clone());
            gpui::div()
                .size_full()
                .p_4()
                .child(render_raw_blocks(&self.blocks, &kcx, cx))
        }
    }
    let win = cx.open_window(
        gpui::size(gpui::px(1100.), gpui::px(700.)),
        move |window, cx| {
            let kit = cx.new(|_| BlockKitState::default());
            let on_action: crate::actions::ActionHandler = Rc::new(move |act, _, _| {
                if let crate::actions::MessageAction::BlockAction { action, .. } = act {
                    disp_in.borrow_mut().push(action);
                }
            });
            let host = cx.new(|_| SelectHost {
                fx,
                kit,
                ts,
                blocks,
                on_action,
            });
            gpui_kit::base::Root::new(host, window, cx)
        },
    );
    let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });

    let cases = [
        (
            "bk-1700009991.000100/blk_sel/ms_static",
            "ms_static",
            "selected_options",
            Some("alpha"),
        ),
        (
            "bk-1700009991.000100/blk_sel/ms_users",
            "ms_users",
            "selected_users",
            None,
        ),
        (
            "bk-1700009991.000100/blk_sel/ms_convs",
            "ms_convs",
            "selected_conversations",
            None,
        ),
        (
            "bk-1700009991.000100/blk_sel/ms_chans",
            "ms_chans",
            "selected_channels",
            None,
        ),
        (
            "bk-1700009991.000100/blk_sel/ss_static",
            "ss_static",
            "selected_option",
            Some("prod"),
        ),
        (
            "bk-1700009991.000100/blk_sel/ss_users",
            "ss_users",
            "selected_user",
            None,
        ),
        (
            "bk-1700009991.000100/blk_sel/ss_convs",
            "ss_convs",
            "selected_conversation",
            None,
        ),
        (
            "bk-1700009991.000100/blk_sel/ss_chans",
            "ss_chans",
            "selected_channel",
            None,
        ),
    ];
    for (sel, action_id, payload_key, exact_val) in cases {
        let before = dispatched.borrow().len();
        let pt = vcx
            .debug_bounds(sel)
            .unwrap_or_else(|| panic!("select control {sel} must render"))
            .center();
        vcx.simulate_click(pt, Modifiers::default());
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        vcx.simulate_keystrokes("down enter");
        vcx.run_until_parked();
        vcx.simulate_keystrokes("escape");
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        let list = dispatched.borrow();
        assert_eq!(list.len(), before + 1);
        let ev = &list[before];
        assert_eq!(ev["action_id"].as_str(), Some(action_id));
        assert_eq!(ev["block_id"].as_str(), Some("blk_sel"));
        let val = &ev[payload_key];
        assert!(!val.is_null(), "{action_id} missing `{payload_key}`: {ev}");
        if let Some(arr) = val.as_array() {
            assert_eq!(arr.len(), 1);
            if let Some(expected) = exact_val {
                assert_eq!(arr[0]["value"].as_str(), Some(expected));
            }
        } else if let Some(expected) = exact_val {
            assert_eq!(val["value"].as_str(), Some(expected));
        } else {
            assert!(val.as_str().is_some_and(|s| !s.is_empty()));
        }
    }
}

#[gpui_kit::gpui::test]
fn legacy_attachment_external_and_static_selects_suggest_and_dispatch(
    cx: &mut gpui_kit::TestAppContext,
) {
    use std::cell::RefCell;

    use gpui::{Context, Modifiers, Render, Window};

    cx.update(gpui_kit::init);
    cx.update(crate::theme::init);

    let fixtures = Arc::new(crate::fixtures::load());
    let kit = cx.new(|_| BlockKitState::default());
    let dispatched: Rc<RefCell<Vec<actions::AttachmentActionClick>>> =
        Rc::new(RefCell::new(Vec::new()));
    let cap_act = dispatched.clone();
    let on_action: actions::ActionHandler = Rc::new(move |act, _, _| {
        if let actions::MessageAction::AttachmentAction(click) = act {
            cap_act.borrow_mut().push(click);
        }
    });
    let suggests: Rc<RefCell<Vec<SuggestRequest>>> = Rc::new(RefCell::new(Vec::new()));
    let cap_sug = suggests.clone();
    let on_suggest: SuggestHandler = Rc::new(move |req, _| {
        cap_sug.borrow_mut().push(req);
    });

    let ts = "1700009995.000100";
    let msg: Message = serde_json::from_str(&format!(
        r#"{{
          "ts": "{ts}",
          "bot_id": "B0LEG",
          "attachments": [{{
            "id": 1,
            "callback_id": "cb_legacy",
            "title": "Legacy Selects",
            "actions": [
              {{
                "id": "1",
                "name": "static_pick",
                "text": "Pick severity",
                "type": "select",
                "options": [
                  {{"text": "Sev 1", "value": "sev1"}},
                  {{"text": "Sev 2", "value": "sev2"}}
                ]
              }},
              {{
                "id": "2",
                "name": "ext_owner",
                "text": "Pick owner",
                "type": "select",
                "data_source": "external"
              }}
            ]
          }}]
        }}"#
    ))
    .expect("parse legacy select message");

    struct Host {
        fixtures: Arc<Fixtures>,
        kit: Entity<BlockKitState>,
        message: Message,
        on_action: actions::ActionHandler,
        on_suggest: SuggestHandler,
    }
    impl Render for Host {
        fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let kcx = KitCx::new(&self.fixtures, Some(&self.kit), &self.message.ts)
                .dispatching_actions(self.on_action.clone())
                .with_suggestions(self.on_suggest.clone());
            div().p_2().children(attachments(&self.message, &kcx, cx))
        }
    }

    let kit_handle = kit.clone();
    let (_root, vcx) = cx.add_window_view(move |window, cx| {
        let host = cx.new(|_| Host {
            fixtures,
            kit: kit_handle,
            message: msg,
            on_action,
            on_suggest,
        });
        gpui_kit::base::Root::new(host, window, cx)
    });
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });

    // 1. Static select dropdown click -> dispatches AttachmentAction with value "sev1".
    let st_pt = vcx
        .debug_bounds("bk-att-sel-1700009995.000100-att-0-act-0")
        .expect("static select must render")
        .center();
    vcx.simulate_click(st_pt, Modifiers::default());
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    vcx.simulate_keystrokes("down enter");
    vcx.run_until_parked();
    vcx.simulate_keystrokes("escape");
    assert!(
        dispatched.borrow().iter().any(|c| {
            c.action["name"].as_str() == Some("static_pick")
                && c.action["selected_options"][0]["value"].as_str() == Some("sev1")
        }),
        "static legacy select must dispatch sev1; got={:?}",
        dispatched.borrow()
    );

    // 2. External select Load button -> invokes on_suggest with LegacySuggestTarget; populating
    //    suggestions enables dropdown and selecting option dispatches AttachmentAction("alice").
    let load_pt = vcx
        .debug_bounds("bk-att-ext-load-1700009995.000100-att-0-act-1")
        .expect("external load button must render")
        .center();
    vcx.simulate_click(load_pt, Modifiers::default());
    vcx.run_until_parked();
    let req = suggests
        .borrow()
        .first()
        .cloned()
        .expect("clicking Load must fire SuggestRequest");
    assert_eq!(req.action_id, "ext_owner");
    assert_eq!(
        req.legacy_attachment
            .as_ref()
            .map(|l| l.callback_id.as_str()),
        Some("cb_legacy")
    );

    vcx.update(|window, cx| {
        kit.update(cx, |s, cx| {
            s.set_suggestions(req.key, vec![("Alice".into(), "alice".into())]);
            cx.notify();
        });
        let _ = window.draw(cx);
    });
    let ext_pt = vcx
        .debug_bounds("bk-att-sel-1700009995.000100-att-0-act-1")
        .expect("external select dropdown")
        .center();
    vcx.simulate_click(ext_pt, Modifiers::default());
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    vcx.simulate_keystrokes("down enter");
    vcx.run_until_parked();
    assert!(
        dispatched.borrow().iter().any(|c| {
            c.action["name"].as_str() == Some("ext_owner")
                && c.action["selected_options"][0]["value"].as_str() == Some("alice")
        }),
        "external legacy select must dispatch alice; got={:?}",
        dispatched.borrow()
    );
}

#[gpui::test]
fn blockkit_elements_variants_picture_open_and_fixture_log_actions_work(
    cx: &mut gpui::TestAppContext,
) {
    use gpui::{AppContext as _, Context, Modifiers, Render, Window};
    use std::cell::RefCell;
    use std::rc::Rc;

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });

    let fx = crate::fixtures::load();
    let img_url = fx
        .block_images
        .keys()
        .next()
        .cloned()
        .unwrap_or_else(|| "https://example.com/demo.png".to_owned());
    let fixtures = Arc::new(fx);
    let kit = cx.update(|cx| cx.new(|_| BlockKitState::default()));
    let opened_images: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
    let oi_cb = opened_images.clone();
    let on_open: crate::image_viewer::ImageClick = Rc::new(move |origin, _, _| {
        if let crate::image_viewer::ImageOrigin::Url(u) = origin {
            oi_cb.borrow_mut().push(u);
        }
    });

    let ts = Ts::from("1700009996.000100");
    let raw_blocks = vec![
        serde_json::json!({
            "type": "image",
            "block_id": "img_open",
            "image_url": img_url,
            "alt_text": "Architecture diagram",
            "title": { "type": "plain_text", "text": "Architecture" }
        }),
        serde_json::json!({
            "type": "context",
            "block_id": "ctx_mix",
            "elements": [
                { "type": "image", "image_url": img_url, "alt_text": "Mini icon" },
                { "type": "tag", "text": "v2.4", "color": "blue" },
                { "type": "citation", "url": "https://example.com/cite", "label": "1" },
                { "type": "color", "value": "#36C5F0" },
                { "type": "file", "file": { "name": "trace.log", "filetype": "text" } },
                { "type": "canvas_unfurl", "title": "Release Canvas", "url": "https://example.slack.com/docs/T1/F1" },
                { "type": "list_record", "title": "Track Launch", "url": "https://example.slack.com/lists/T1/F2" },
                { "type": "work_object", "title": "ENG-42", "url": "https://jira.example.com/ENG-42" },
                { "type": "workflow", "title": "Deploy Prod", "url": "https://example.slack.com/workflows/W1" },
                { "type": "url_source", "title": "Docs", "url": "https://docs.example.com" },
                { "type": "custom_unknown_widget" }
            ]
        }),
        serde_json::json!({
            "type": "actions",
            "block_id": "act_log",
            "elements": [
                {
                    "type": "button",
                    "action_id": "btn_demo",
                    "value": "go",
                    "text": { "type": "plain_text", "text": "Run :rocket:" }
                }
            ]
        }),
    ];

    struct VarHost {
        fixtures: Arc<Fixtures>,
        kit: Entity<BlockKitState>,
        ts: Ts,
        blocks: Vec<Json>,
        on_open: Option<crate::image_viewer::ImageClick>,
    }
    impl Render for VarHost {
        fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let mut kcx = KitCx::new(&self.fixtures, Some(&self.kit), &self.ts);
            if let Some(open) = self.on_open.clone() {
                kcx = kcx.opening_images(open);
            }
            div().p_2().child(render_raw_blocks(&self.blocks, &kcx, cx))
        }
    }

    let kit_h = kit.clone();
    let fx_h = fixtures.clone();
    let (root, vcx) = cx.add_window_view(move |window, cx| {
        let host = cx.new(|_| VarHost {
            fixtures: fx_h,
            kit: kit_h,
            ts,
            blocks: raw_blocks,
            on_open: Some(on_open),
        });
        gpui_kit::base::Root::new(host, window, cx)
    });
    let _ = root;
    use gpui_kit::component::WindowExt as _;
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        let before_notifs = window.notifications(cx).len();
        // Exercise fixture-mode button & legacy attachment action logging helpers directly.
        elements::log_button(
            &serde_json::json!({
                "action_id": "btn_demo",
                "value": "go",
                "text": { "type": "plain_text", "text": "Run :rocket:" }
            }),
            window,
            cx,
        );
        elements::log_attachment_action(
            &serde_json::json!({
                "name": "approve",
                "text": "Approve",
                "value": "yes"
            }),
            window,
            cx,
        );
        elements::log_attachment_action(
            &serde_json::json!({
                "name": "pick",
                "text": "Severity",
                "selected_options": [{ "value": "sev1" }]
            }),
            window,
            cx,
        );
        assert!(
            window.notifications(cx).len() >= before_notifs + 3,
            "log_button and log_attachment_action must push toast notifications"
        );
    });
    let btn_pt = vcx
        .debug_bounds("bk-1700009996.000100/act_log/btn_demo")
        .expect("demo button must render")
        .center();
    let before_click = vcx.update(|window, cx| window.notifications(cx).len());
    vcx.simulate_click(btn_pt, Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        assert!(
            window.notifications(cx).len() > before_click,
            "clicking fixture-mode Block Kit button must push a toast notification"
        );
    });
    assert!(
        opened_images.borrow().is_empty(),
        "clicking action button must not invoke image_open callback"
    );
}

#[gpui::test]
fn prepare_message_inputs_external_attachment_selects_and_routed_link_work(
    cx: &mut gpui::TestAppContext,
) {
    use gpui::{Modifiers, MouseButton};
    use slackless_core::types::{Attachment, AttachmentAction, Message, Ts};
    use std::cell::RefCell;

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });

    let fx = Arc::new(crate::fixtures::load());
    let ts = Ts::from("1700009998.000100");
    let msg = Message {
        ts: ts.clone(),
        attachments: vec![Attachment {
            actions: vec![
                AttachmentAction {
                    kind: "select".into(),
                    data_source: Some("external".into()),
                    min_query_length: Some(2),
                    text: "Pick user".into(),
                    ..Default::default()
                },
                AttachmentAction {
                    kind: "select".into(),
                    data_source: Some("external".into()),
                    min_query_length: None,
                    text: "Project".into(),
                    ..Default::default()
                },
                AttachmentAction {
                    kind: "select".into(),
                    data_source: Some("external".into()),
                    min_query_length: None,
                    text: String::new(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        }],
        ..Default::default()
    };

    let clicked_urls: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
    let clicked_cb = clicked_urls.clone();
    struct LinkHost {
        fx: Arc<Fixtures>,
        kit: Entity<BlockKitState>,
        ts: Ts,
        links: crate::messages::LinkHandler,
    }
    impl gpui::Render for LinkHost {
        fn render(&mut self, _: &mut Window, cx: &mut gpui::Context<Self>) -> impl IntoElement {
            let kcx =
                KitCx::new(&self.fx, Some(&self.kit), &self.ts).with_links(self.links.clone());
            gpui::div().size_full().p_4().child(
                super::routed_link(
                    "bk-test-routed-link".into(),
                    "Open PR".into(),
                    "https://github.com/ankarhem/slackless".into(),
                    &kcx,
                    gpui::FontWeight::SEMIBOLD,
                    cx,
                )
                .debug_selector(|| "bk-test-routed-link".to_owned()),
            )
        }
    }

    let kit_slot = Rc::new(RefCell::new(None));
    let kit_in = kit_slot.clone();
    let win = cx.open_window(
        gpui::size(gpui::px(600.), gpui::px(300.)),
        move |window, cx| {
            let kit = cx.new(|_| BlockKitState::default());
            *kit_in.borrow_mut() = Some(kit.clone());
            let links: crate::messages::LinkHandler = Rc::new(move |target, _, _| {
                if let crate::messages::LinkTarget::Url(u) = target {
                    clicked_cb.borrow_mut().push(u.to_string());
                }
            });
            let host = cx.new(|_| LinkHost { fx, kit, ts, links });
            gpui_kit::base::Root::new(host, window, cx)
        },
    );
    let kit = kit_slot.borrow_mut().take().expect("BlockKitState");
    let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);

    vcx.update(|window, cx| {
        super::prepare_inputs(&kit, &msg, window, cx);
        super::prepare_inputs(&kit, &msg, window, cx);
        let st = kit.read(cx);
        for ix in 0..3 {
            let key = format!("1700009998.000100-att-0-act-{ix}");
            assert!(
                st.suggestion_queries.contains_key(&key),
                "missing prepared suggestion input for {key}"
            );
        }
        let _ = window.draw(cx);
    });

    let link_pt = vcx
        .debug_bounds("bk-test-routed-link")
        .expect("routed link must render")
        .center();
    vcx.simulate_mouse_move(link_pt, None, Modifiers::default());
    vcx.simulate_mouse_move(
        gpui::point(gpui::px(1.), gpui::px(1.)),
        None,
        Modifiers::default(),
    );
    vcx.simulate_mouse_down(link_pt, MouseButton::Right, Modifiers::default());
    vcx.simulate_mouse_up(link_pt, MouseButton::Right, Modifiers::default());
    vcx.simulate_click(link_pt, Modifiers::default());
    vcx.run_until_parked();
    assert_eq!(
        clicked_urls.borrow().as_slice(),
        &["https://github.com/ankarhem/slackless"]
    );
}

#[gpui::test]
fn task_card_actions_empty_data_viz_and_mixed_tables_render_and_dispatch(
    cx: &mut gpui::TestAppContext,
) {
    use crate::actions::{ActionHandler, MessageAction};
    use gpui::{
        AppContext as _, Context, IntoElement, Modifiers, ParentElement as _, Render, Styled as _,
        Window,
    };
    use std::cell::RefCell;

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });
    let mut fx = crate::fixtures::load();
    fx.sample = false;
    let fx = Arc::new(fx);
    let ts = Ts::from("1700009999.000100");
    let blocks = vec![
        serde_json::json!({
            "type": "task_card",
            "block_id": "tc1",
            "title": "Run migration",
            "status": "in_progress",
            "details": {
                "type": "rich_text",
                "elements": [{
                    "type": "rich_text_section",
                    "elements": [{ "type": "text", "text": "Checking schema" }]
                }]
            },
            "output": "2 tables updated",
            "sources": [{ "url": "https://example.com/run/1", "text": "Run log" }],
            "actions": [{
                "type": "button",
                "action_id": "tc_retry",
                "value": "retry_now",
                "text": { "type": "plain_text", "text": "Retry" }
            }]
        }),
        serde_json::json!({
            "type": "data_visualization",
            "block_id": "dv_empty",
            "title": "EmptyMetrics",
            "subtitle": "Last 24h",
            "data": []
        }),
        serde_json::json!({
            "type": "data_table",
            "block_id": "dt_mix",
            "columns": [
                { "label": "Name" },
                { "label": "Count" },
                { "label": "Active" },
                { "label": "Note" }
            ],
            "rows": [
                ["alpha", 42, true, null]
            ]
        }),
        serde_json::json!({
            "type": "table",
            "block_id": "tbl_rt",
            "column_settings": [{ "align": "left" }, { "align": "right" }],
            "rows": [
                [{ "type": "raw_text", "text": "Metric" }, { "type": "raw_text", "text": "Value" }],
                [
                    {
                        "type": "rich_text",
                        "elements": [{
                            "type": "rich_text_section",
                            "elements": [{ "type": "text", "text": "Latency" }]
                        }]
                    },
                    { "type": "raw_text", "text": "12ms" }
                ]
            ]
        }),
    ];

    let dispatched: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
    let disp_cb = dispatched.clone();
    let handler: ActionHandler = Rc::new(move |act, _, _| {
        if let MessageAction::BlockAction { action, .. } = act {
            disp_cb.borrow_mut().push(format!(
                "{}:{:?}",
                action["action_id"].as_str().unwrap_or_default(),
                action["value"].as_str()
            ));
        }
    });

    struct MixedHost {
        fx: Arc<Fixtures>,
        kit: Entity<BlockKitState>,
        ts: Ts,
        blocks: Vec<Json>,
        handler: ActionHandler,
    }
    impl Render for MixedHost {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let mut kcx = KitCx::new(&self.fx, Some(&self.kit), &self.ts);
            kcx.on_action = Some(self.handler.clone());
            gpui::div()
                .size_full()
                .p_3()
                .child(render_raw_blocks(&self.blocks, &kcx, cx))
        }
    }

    let win = cx.open_window(
        gpui::size(gpui::px(900.), gpui::px(800.)),
        move |window, cx| {
            let kit = cx.new(|_| BlockKitState::default());
            let host = cx.new(|_| MixedHost {
                fx,
                kit,
                ts,
                blocks,
                handler,
            });
            gpui_kit::base::Root::new(host, window, cx)
        },
    );
    let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });

    for sel in [
        "bk-dataviz-EmptyMetrics",
        "bk-table-1700009999.000100-2",
        "bk-table-1700009999.000100-3",
    ] {
        assert!(
            vcx.debug_bounds(sel).is_some(),
            "expected block selector {sel} to render"
        );
    }
    let retry_pt = vcx
        .debug_bounds("bk-1700009999.000100/tc1/tc_retry")
        .expect("task_card retry button must render")
        .center();
    vcx.simulate_click(retry_pt, Modifiers::default());
    vcx.run_until_parked();
    assert_eq!(
        dispatched.borrow().as_slice(),
        &["tc_retry:Some(\"retry_now\")"]
    );
}

#[gpui::test]
fn an_image_click_opens_the_viewer_without_reaching_the_row(cx: &mut gpui::TestAppContext) {
    use gpui::{
        AppContext as _, Context, Image, ImageFormat, InteractiveElement as _, IntoElement,
        Modifiers, ParentElement as _, Render, StatefulInteractiveElement as _, Styled as _,
        Window,
    };
    use std::cell::RefCell;

    struct Row {
        fx: Arc<Fixtures>,
        blocks: Vec<Json>,
        clicks: Rc<RefCell<Vec<&'static str>>>,
    }
    impl Render for Row {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let (opened, row) = (self.clicks.clone(), self.clicks.clone());
            let ts = Ts::from("1700022222.000100");
            let kcx = KitCx::new(&self.fx, None, &ts)
                .opening_images(Rc::new(move |_, _, _| opened.borrow_mut().push("image")));
            gpui::div()
                .id("row")
                .size_full()
                .on_click(move |_, _, _| row.borrow_mut().push("row"))
                .child(render_raw_blocks(&self.blocks, &kcx, cx))
        }
    }

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });
    let img_url = "https://files.slack.com/pri/chart.png";
    let mut fx = crate::fixtures::load();
    fx.sample = false;
    let image = fx.block_images.values().next().cloned().unwrap_or_else(|| {
        Arc::new(Image::from_bytes(
            ImageFormat::Png,
            b"\x89PNG\r\n\x1a\n".to_vec(),
        ))
    });
    fx.block_images.insert(img_url.to_owned(), image);
    let blocks = vec![serde_json::json!({
        "type": "image",
        "image_url": img_url,
        "alt_text": "Chart",
        "image_width": 120,
        "image_height": 80
    })];
    let clicks: Rc<RefCell<Vec<&'static str>>> = Rc::default();
    let (fx, clicks_in) = (Arc::new(fx), clicks.clone());
    let win = cx.open_window(
        gpui::size(gpui::px(600.), gpui::px(400.)),
        move |window, cx| {
            let row = cx.new(|_| Row {
                fx,
                blocks,
                clicks: clicks_in,
            });
            gpui_kit::base::Root::new(row, window, cx)
        },
    );
    let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    let pt = vcx
        .debug_bounds("img-https://files.slack.com/pri/chart.png")
        .expect("the image renders")
        .center();
    vcx.simulate_click(pt, Modifiers::default());
    assert_eq!(clicks.borrow().as_slice(), &["image"]);
}

#[gpui::test]
fn feedback_icon_file_input_dispatch_text_and_image_block_work(cx: &mut gpui::TestAppContext) {
    use crate::actions::{ActionHandler, MessageAction};
    use gpui::{
        AppContext as _, Context, Image, ImageFormat, IntoElement, Modifiers, ParentElement as _,
        Render, Styled as _, Window,
    };
    use gpui_kit::component::WindowExt as _;
    use std::cell::RefCell;

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });

    let img_url = "https://files.slack.com/pri/diagram.png";
    let mut fx = crate::fixtures::load();
    fx.sample = false;
    let sample_img = fx.block_images.values().next().cloned().unwrap_or_else(|| {
        Arc::new(Image::from_bytes(
            ImageFormat::Png,
            b"\x89PNG\r\n\x1a\n".to_vec(),
        ))
    });
    fx.block_images.insert(img_url.to_owned(), sample_img);
    let fx = Arc::new(fx);
    let ts = Ts::from("1700011111.000100");
    let blocks = vec![
        serde_json::json!({
            "type": "actions",
            "block_id": "fb",
            "elements": [
                {
                    "type": "feedback_buttons",
                    "action_id": "fb_act",
                    "positive_button": {
                        "text": { "type": "plain_text", "text": "Good" },
                        "value": "pos"
                    },
                    "negative_button": {
                        "action_id": "fb_neg",
                        "text": { "type": "plain_text", "text": "Bad" },
                        "value": "neg"
                    }
                },
                {
                    "type": "icon_button",
                    "action_id": "ib1",
                    "accessibility_label": "Bookmark",
                    "value": "bm"
                },
                { "type": "mystery_widget" }
            ]
        }),
        serde_json::json!({
            "type": "input",
            "block_id": "fi",
            "label": { "type": "plain_text", "text": "Attachments" },
            "element": {
                "type": "file_input",
                "action_id": "fi1",
                "max_files": 3
            }
        }),
        serde_json::json!({
            "type": "input",
            "block_id": "ti",
            "dispatch_action": true,
            "label": { "type": "plain_text", "text": "Title" },
            "element": {
                "type": "plain_text_input",
                "action_id": "ti1",
                "min_length": 2,
                "initial_value": "Launch"
            }
        }),
        serde_json::json!({
            "type": "input",
            "block_id": "rti",
            "dispatch_action": true,
            "label": { "type": "plain_text", "text": "Notes" },
            "element": {
                "type": "rich_text_input",
                "action_id": "rti1"
            }
        }),
        serde_json::json!({
            "type": "image",
            "block_id": "img1",
            "title": { "type": "plain_text", "text": "Architecture" },
            "image_url": img_url,
            "alt_text": "Architecture diagram",
            "image_width": 120,
            "image_height": 80
        }),
    ];

    let msg = Message {
        ts: ts.clone(),
        blocks: blocks
            .iter()
            .map(|b| serde_json::from_value(b.clone()).expect("Block"))
            .collect(),
        ..Default::default()
    };

    let dispatched: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
    let disp_cb = dispatched.clone();
    let handler: ActionHandler = Rc::new(move |act, _, _| {
        if let MessageAction::BlockAction { action, .. } = act {
            disp_cb.borrow_mut().push(format!(
                "{}:{:?}",
                action["action_id"].as_str().unwrap_or_default(),
                action["value"].as_str()
            ));
        }
    });

    struct ElemHost {
        fx: Arc<Fixtures>,
        kit: Entity<BlockKitState>,
        ts: Ts,
        blocks: Vec<Json>,
        handler: ActionHandler,
        with_image_open: bool,
    }
    impl Render for ElemHost {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let mut kcx = KitCx::new(&self.fx, Some(&self.kit), &self.ts);
            kcx.on_action = Some(self.handler.clone());
            if self.with_image_open {
                kcx.image_open = Some(Rc::new(|_, _, _| {}));
            }
            gpui::div()
                .size_full()
                .p_3()
                .child(render_raw_blocks(&self.blocks, &kcx, cx))
        }
    }

    let kit_slot: Rc<RefCell<Option<Entity<BlockKitState>>>> = Rc::new(RefCell::new(None));
    let kit_in = kit_slot.clone();
    let host_slot: Rc<RefCell<Option<Entity<ElemHost>>>> = Rc::new(RefCell::new(None));
    let host_in = host_slot.clone();
    let win = cx.open_window(
        gpui::size(gpui::px(900.), gpui::px(900.)),
        move |window, cx| {
            let kit = cx.new(|_| BlockKitState::default());
            prepare_inputs(&kit, &msg, window, cx);
            kit.update(cx, |s, _| {
                s.files.insert(
                    "1700011111.000100/fi/fi1".into(),
                    vec!["/tmp/report.pdf".into()],
                );
            });
            let host = cx.new(|_| ElemHost {
                fx,
                kit: kit.clone(),
                ts,
                blocks,
                handler,
                with_image_open: true,
            });
            *kit_in.borrow_mut() = Some(kit);
            *host_in.borrow_mut() = Some(host.clone());
            gpui_kit::base::Root::new(host, window, cx)
        },
    );
    let kit = kit_slot.borrow_mut().take().expect("kit");
    let host = host_slot.borrow_mut().take().expect("host");
    let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        let state = kit.read(cx);
        assert!(state.inputs.contains_key("1700011111.000100/ti/ti1"));
        assert!(state.inputs.contains_key("1700011111.000100/rti/rti1"));
    });

    for sel in [
        "bk-1700011111.000100/fb/fb_act-fb0",
        "bk-1700011111.000100/fb/fb_act-fb1",
        "bk-1700011111.000100/fb/ib1",
    ] {
        let pt = vcx
            .debug_bounds(sel)
            .unwrap_or_else(|| panic!("{sel} must render"))
            .center();
        vcx.simulate_click(pt, Modifiers::default());
    }
    let clear_pt = vcx
        .debug_bounds("bk-file-clear-1700011111.000100/fi/fi1")
        .expect("file clear button must render when files are attached")
        .center();
    vcx.simulate_click(clear_pt, Modifiers::default());
    vcx.run_until_parked();

    assert_eq!(
        dispatched.borrow().as_slice(),
        &[
            "fb_act:Some(\"pos\")",
            "fb_neg:Some(\"neg\")",
            "ib1:Some(\"bm\")",
        ]
    );
    assert!(
        kit.read_with(&vcx, |s, _| !s
            .files
            .contains_key("1700011111.000100/fi/fi1")),
        "clicking bk-file-clear must remove attached files"
    );

    // Static image block (without image_open) + fixture fallback log_button / log_attachment_action.
    vcx.update(|window, cx| {
        host.update(cx, |h, cx| {
            h.with_image_open = false;
            cx.notify();
        });
        let _ = window.draw(cx);

        let before = window.notifications(cx).len();
        elements::log_button(
            &serde_json::json!({
                "action_id": "act_log",
                "text": { "type": "plain_text", "text": "Approve" },
                "value": "ok"
            }),
            window,
            cx,
        );
        elements::log_attachment_action(
            &serde_json::json!({
                "name": "att_sel",
                "text": "Assign",
                "selected_options": [{ "value": "u1" }]
            }),
            window,
            cx,
        );
        elements::log_attachment_action(
            &serde_json::json!({
                "name": "att_btn",
                "text": "Ack",
                "value": "ack"
            }),
            window,
            cx,
        );
        assert!(
            window.notifications(cx).len() >= before + 3,
            "log_button and log_attachment_action must emit toast notifications"
        );
    });
}

#[test]
fn kit_cx_nested_shares_strictly_increasing_document_order() {
    let fixtures = Arc::new(crate::fixtures::load());
    let root_ts = Ts::from("1700000100.123456");
    let kcx = KitCx::new(&fixtures, None, &root_ts);

    let (_, o0) = kcx.text_theme();
    let cell0_ts = Ts::new(format!("{}-t0r0c0", root_ts.as_str()));
    let cell1_ts = Ts::new(format!("{}-t0r0c1", root_ts.as_str()));
    let nested_cell0 = kcx.nested(&fixtures, None, &cell0_ts);
    let nested_cell1 = kcx.nested(&fixtures, None, &cell1_ts);
    let (_, o1) = nested_cell0.text_theme();
    let (_, o2) = nested_cell1.text_theme();
    let (_, o3) = kcx.text_theme();
    let att_ts = Ts::new(format!("{}-att0", root_ts.as_str()));
    let nested_att = kcx.nested(&fixtures, None, &att_ts);
    let (_, o4) = nested_att.text_theme();
    let (_, o5) = nested_att.text_theme();

    let orders = [o0, o1, o2, o3, o4, o5];
    for pair in orders.windows(2) {
        assert!(
            pair[0] < pair[1],
            "nested KitCx orders must strictly increase: {orders:?}"
        );
    }
    assert_eq!(o5 - o0, 5 * THEME_ORDER_STRIDE);
}

#[gpui::test]
fn collect_modal_state_errors_handles_datetimepicker_required_optional_initial_and_override(
    cx: &mut gpui::TestAppContext,
) {
    let ts = Ts::from("modal-dtp");
    let blocks = vec![
        json!({
            "type": "input",
            "block_id": "b_req",
            "label": { "type": "plain_text", "text": "Start" },
            "element": { "type": "datetimepicker", "action_id": "a_req" }
        }),
        json!({
            "type": "input",
            "block_id": "b_opt",
            "optional": true,
            "label": { "type": "plain_text", "text": "Reminder" },
            "element": { "type": "datetimepicker", "action_id": "a_opt" }
        }),
        json!({
            "type": "input",
            "block_id": "b_init",
            "label": { "type": "plain_text", "text": "Deadline" },
            "element": {
                "type": "datetimepicker",
                "action_id": "a_init",
                "initial_date_time": 1_700_000_000i64
            }
        }),
    ];

    let kit = cx.new(|_| BlockKitState::default());
    cx.update(|cx| {
        let errs = collect_modal_state_errors(&ts, &blocks, &kit, cx).unwrap_err();
        assert!(
            errs.contains_key("b_req"),
            "missing required datetimepicker must report block error; got {errs:?}"
        );
        assert!(!errs.contains_key("b_opt"));
        assert!(!errs.contains_key("b_init"));
    });

    kit.update(cx, |st, _| {
        st.choices
            .insert("modal-dtp/b_req/a_req".into(), "1700086400".into());
    });
    cx.update(|cx| {
        let values = collect_modal_state_errors(&ts, &blocks, &kit, cx).expect("valid modal");
        assert_eq!(values["b_req"]["a_req"]["type"], "datetimepicker");
        assert_eq!(
            values["b_req"]["a_req"]["selected_date_time"],
            json!(1_700_086_400i64)
        );
        assert_eq!(values["b_opt"]["a_opt"]["type"], "datetimepicker");
        assert_eq!(values["b_opt"]["a_opt"]["selected_date_time"], Json::Null);
        assert_eq!(values["b_init"]["a_init"]["type"], "datetimepicker");
        assert_eq!(
            values["b_init"]["a_init"]["selected_date_time"],
            json!(1_700_000_000i64)
        );
    });
}

#[gpui::test]
fn button_with_url_and_overflow_url_route_through_link_handler(cx: &mut gpui::TestAppContext) {
    use gpui::{Context, Modifiers, Render, Window};

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });

    let fixtures = Arc::new(crate::fixtures::load());
    let kit = cx.new(|_| BlockKitState::default());
    let routed: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
    let routed_cb = routed.clone();
    let links: LinkHandler = Rc::new(move |target, _, _| {
        if let LinkTarget::Url(url) = target {
            routed_cb.borrow_mut().push(url.to_string());
        }
    });

    let blocks = vec![json!({
        "type": "actions",
        "block_id": "b_links",
        "elements": [
            {
                "type": "button",
                "action_id": "btn_perm",
                "text": { "type": "plain_text", "text": "Open thread" },
                "url": "https://acme.slack.com/archives/C0ENG/p1700000001000100"
            },
            {
                "type": "overflow",
                "action_id": "ov_url",
                "options": [
                    {
                        "text": { "type": "plain_text", "text": "Open docs" },
                        "value": "docs",
                        "url": "slack://channel?team=T1&id=C0ENG"
                    }
                ]
            }
        ]
    })];

    struct LinkBtnHost {
        fixtures: Arc<Fixtures>,
        kit: Entity<BlockKitState>,
        blocks: Vec<Json>,
        links: LinkHandler,
    }
    impl Render for LinkBtnHost {
        fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let ts = Ts::from("1700022222.000100");
            let kcx =
                KitCx::new(&self.fixtures, Some(&self.kit), &ts).with_links(self.links.clone());
            div()
                .size_full()
                .p_4()
                .child(render_raw_blocks(&self.blocks, &kcx, cx))
        }
    }

    let win = cx.open_window(gpui::size(px(640.), px(400.)), move |window, cx| {
        let host = cx.new(|_| LinkBtnHost {
            fixtures,
            kit,
            blocks,
            links,
        });
        gpui_kit::base::Root::new(host, window, cx)
    });
    let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });

    let btn_pt = vcx
        .debug_bounds("bk-1700022222.000100/b_links/btn_perm")
        .expect("url button renders")
        .center();
    vcx.simulate_click(btn_pt, Modifiers::default());
    vcx.run_until_parked();

    let ov_pt = vcx
        .debug_bounds("bk-1700022222.000100/b_links/ov_url")
        .expect("overflow menu renders")
        .center();
    vcx.simulate_click(ov_pt, Modifiers::default());
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    vcx.simulate_keystrokes("down enter");
    vcx.run_until_parked();

    assert_eq!(
        routed.borrow().as_slice(),
        &[
            "https://acme.slack.com/archives/C0ENG/p1700000001000100",
            "slack://channel?team=T1&id=C0ENG",
        ],
        "Block Kit URL button and overflow item must route through kcx.links"
    );
}

#[gpui::test]
fn legacy_external_select_without_on_suggest_opens_cached_options_and_disables_when_empty(
    cx: &mut gpui::TestAppContext,
) {
    use gpui::{Context, Modifiers, Render, Window};

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });

    let fixtures = Arc::new(crate::fixtures::load());
    let ts = Ts::from("1700033333.000100");
    let kit = cx.new(|_| {
        let mut st = BlockKitState::default();
        st.set_suggestions(
            format!("{}-att-0-act-0", ts.as_str()),
            vec![("Alice".into(), "alice".into())],
        );
        st
    });
    let message: Message = serde_json::from_value(json!({
        "ts": ts.as_str(),
        "bot_id": "B0LEGACY",
        "attachments": [{
            "id": 1,
            "callback_id": "cb_ext_nosuggest",
            "color": "good",
            "title": "Owner",
            "actions": [
                {
                    "id": "1",
                    "name": "ext_cached",
                    "text": "Pick cached",
                    "type": "select",
                    "data_source": "external"
                },
                {
                    "id": "2",
                    "name": "ext_empty",
                    "text": "Pick empty",
                    "type": "select",
                    "data_source": "external"
                }
            ]
        }]
    }))
    .expect("parse legacy attachment");

    let dispatched: Rc<RefCell<Vec<actions::AttachmentActionClick>>> =
        Rc::new(RefCell::new(Vec::new()));
    let disp_cb = dispatched.clone();
    let on_action: actions::ActionHandler = Rc::new(move |act, _, _| {
        if let actions::MessageAction::AttachmentAction(click) = act {
            disp_cb.borrow_mut().push(click);
        }
    });

    struct ExtNoSuggestHost {
        fixtures: Arc<Fixtures>,
        kit: Entity<BlockKitState>,
        message: Message,
        on_action: actions::ActionHandler,
    }
    impl Render for ExtNoSuggestHost {
        fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let kcx = KitCx::new(&self.fixtures, Some(&self.kit), &self.message.ts)
                .dispatching_actions(self.on_action.clone());
            div()
                .size_full()
                .p_4()
                .children(attachments(&self.message, &kcx, cx))
        }
    }

    let win = cx.open_window(gpui::size(px(640.), px(400.)), move |window, cx| {
        let host = cx.new(|_| ExtNoSuggestHost {
            fixtures,
            kit,
            message,
            on_action,
        });
        gpui_kit::base::Root::new(host, window, cx)
    });
    let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });

    // Cached options without on_suggest must open a working dropdown and dispatch.
    let cached_pt = vcx
        .debug_bounds("bk-att-sel-1700033333.000100-att-0-act-0")
        .expect("cached external select renders")
        .center();
    vcx.simulate_click(cached_pt, Modifiers::default());
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    vcx.simulate_keystrokes("down enter");
    vcx.run_until_parked();
    assert_eq!(dispatched.borrow().len(), 1);
    assert_eq!(dispatched.borrow()[0].action["name"], "ext_cached");
    assert_eq!(
        dispatched.borrow()[0].action["selected_options"][0]["value"],
        "alice"
    );

    // Empty options without on_suggest stays disabled and inert.
    let empty_pt = vcx
        .debug_bounds("bk-att-sel-1700033333.000100-att-0-act-1")
        .expect("empty external select renders disabled")
        .center();
    vcx.simulate_click(empty_pt, Modifiers::default());
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    vcx.simulate_keystrokes("down enter");
    vcx.run_until_parked();
    assert_eq!(
        dispatched.borrow().len(),
        1,
        "empty external select without on_suggest must remain inert"
    );
}

#[gpui::test]
fn image_blocks_without_block_id_collapse_independently(cx: &mut gpui::TestAppContext) {
    use gpui::{Context, Modifiers, Render, Window};

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });

    let fixtures = Arc::new(crate::fixtures::load());
    let kit = cx.new(|_| BlockKitState::default());
    let ts = Ts::from("1700044444.000100");
    let blocks = vec![
        json!({
            "type": "image",
            "title": { "type": "plain_text", "text": "Chart A" },
            "image_url": "https://example.invalid/a.png",
            "alt_text": "Chart A",
            "image_width": 120,
            "image_height": 80
        }),
        json!({
            "type": "image",
            "title": { "type": "plain_text", "text": "Chart B" },
            "image_url": "https://example.invalid/b.png",
            "alt_text": "Chart B",
            "image_width": 120,
            "image_height": 80
        }),
    ];

    struct ImgHost {
        fixtures: Arc<Fixtures>,
        kit: Entity<BlockKitState>,
        ts: Ts,
        blocks: Vec<Json>,
    }
    impl Render for ImgHost {
        fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let kcx = KitCx::new(&self.fixtures, Some(&self.kit), &self.ts);
            div()
                .size_full()
                .p_4()
                .child(render_raw_blocks(&self.blocks, &kcx, cx))
        }
    }

    let kit_check = kit.clone();
    let win = cx.open_window(gpui::size(px(640.), px(640.)), move |window, cx| {
        let host = cx.new(|_| ImgHost {
            fixtures,
            kit,
            ts,
            blocks,
        });
        gpui_kit::base::Root::new(host, window, cx)
    });
    let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        let _ = window.draw(cx);
    });

    let title0 = vcx
        .debug_bounds("img-title-1700044444.000100-img-0")
        .expect("first image title must have index-scoped id");
    let title1 = vcx
        .debug_bounds("img-title-1700044444.000100-img-1")
        .expect("second image title must have index-scoped id");
    assert!(title1.origin.y > title0.origin.y);

    // Collapsing only the first image must not collapse the second.
    vcx.simulate_click(title0.center(), Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        let collapsed = &kit_check.read(cx).collapsed;
        assert!(collapsed.contains("1700044444.000100-img-0"));
        assert!(!collapsed.contains("1700044444.000100-img-1"));
    });
}

#[gpui::test]
fn modal_inputs_clear_block_errors_on_mutation(cx: &mut gpui::TestAppContext) {
    use gpui::{Context, Modifiers, Render, Window};

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });

    let fixtures = Arc::new(crate::fixtures::load());
    let ts = Ts::from("modal-errs");
    let blocks = vec![
        json!({
            "type": "input",
            "block_id": "b_dp",
            "label": { "type": "plain_text", "text": "Due date" },
            "element": { "type": "datepicker", "action_id": "a_dp", "initial_date": "2026-12-10" }
        }),
        json!({
            "type": "input",
            "block_id": "b_multi",
            "label": { "type": "plain_text", "text": "Tags" },
            "element": {
                "type": "multi_static_select",
                "action_id": "a_multi",
                "options": [
                    { "text": { "type": "plain_text", "text": "Urgent" }, "value": "urgent" }
                ]
            }
        }),
        json!({
            "type": "input",
            "block_id": "b_chk",
            "label": { "type": "plain_text", "text": "Confirm" },
            "element": {
                "type": "checkboxes",
                "action_id": "a_chk",
                "options": [
                    { "text": { "type": "plain_text", "text": "Ready" }, "value": "ready" }
                ]
            }
        }),
        json!({
            "type": "input",
            "block_id": "b_file",
            "label": { "type": "plain_text", "text": "Files" },
            "element": { "type": "file_input", "action_id": "a_file", "max_files": 2 }
        }),
    ];

    let kit = cx.new(|_| {
        let mut st = BlockKitState::default();
        st.set_block_errors(HashMap::from([
            ("b_dp".to_owned(), "Date required".to_owned()),
            ("b_multi".to_owned(), "Tags required".to_owned()),
            ("b_chk".to_owned(), "Check required".to_owned()),
            ("b_file".to_owned(), "File required".to_owned()),
        ]));
        st.files.insert(
            "modal-errs/b_file/a_file".to_owned(),
            vec!["/tmp/old.txt".to_owned()],
        );
        st
    });

    struct ErrHost {
        fixtures: Arc<Fixtures>,
        kit: Entity<BlockKitState>,
        ts: Ts,
        blocks: Vec<Json>,
    }
    impl Render for ErrHost {
        fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let kcx = KitCx::new(&self.fixtures, Some(&self.kit), &self.ts);
            div()
                .size_full()
                .p_4()
                .child(render_raw_blocks(&self.blocks, &kcx, cx))
        }
    }

    let kit_check = kit.clone();
    let win = cx.open_window(gpui::size(px(800.), px(1200.)), move |window, cx| {
        let host = cx.new(|_| ErrHost {
            fixtures,
            kit,
            ts,
            blocks,
        });
        gpui_kit::base::Root::new(host, window, cx)
    });
    let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });

    // 1. Datepicker day pick clears b_dp error.
    let dp_trigger = vcx
        .debug_bounds("bk-modal-errs/b_dp/a_dp")
        .expect("datepicker trigger")
        .center();
    vcx.simulate_click(dp_trigger, Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    let day15 = vcx
        .debug_bounds("bk-cal-modal-errs/b_dp/a_dp-2026-12-15")
        .expect("datepicker day 15")
        .center();
    vcx.simulate_click(day15, Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(
            kit_check.read(cx).block_error("b_dp").is_none(),
            "picking a date must clear b_dp block error"
        );
    });

    // 2. multi_static_select toggle clears b_multi error.
    let multi_trigger = vcx
        .debug_bounds("bk-modal-errs/b_multi/a_multi")
        .expect("multi select trigger")
        .center();
    vcx.simulate_click(multi_trigger, Modifiers::default());
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    vcx.simulate_keystrokes("down enter");
    vcx.run_until_parked();
    vcx.simulate_keystrokes("escape");
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(
            kit_check.read(cx).block_error("b_multi").is_none(),
            "selecting an option in multi_static_select must clear b_multi block error"
        );
    });

    // 3. checkboxes click clears b_chk error.
    let chk_pt = vcx
        .debug_bounds("bk-modal-errs/b_chk/a_chk-ready")
        .expect("checkbox option")
        .center();
    vcx.simulate_click(chk_pt, Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(
            kit_check.read(cx).block_error("b_chk").is_none(),
            "toggling checkbox must clear b_chk block error"
        );
    });

    // 4. file_input clear button clears b_file error; file pick also clears re-seeded b_file error.
    let clear_pt = vcx
        .debug_bounds("bk-file-clear-modal-errs/b_file/a_file")
        .expect("file clear button")
        .center();
    vcx.simulate_click(clear_pt, Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|_, cx| {
        assert!(
            kit_check.read(cx).block_error("b_file").is_none(),
            "clearing file_input must clear b_file block error"
        );
        kit_check.update(cx, |st, _| {
            st.set_block_errors(HashMap::from([(
                "b_file".to_owned(),
                "File required again".to_owned(),
            )]));
        });
        elements::apply_file_input_selection(
            &kit_check,
            "modal-errs/b_file/a_file".to_owned(),
            "b_file",
            vec![std::path::PathBuf::from("/tmp/new.pdf")],
            2,
            cx,
        );
        assert!(
            kit_check.read(cx).block_error("b_file").is_none(),
            "picking files in file_input must clear b_file block error"
        );
    });
}

#[test]
fn convert_inline_markdown_preserves_balanced_parentheses_in_urls() {
    assert_eq!(
        standard_markdown_to_mrkdwn(
            "See [Rust](https://en.wikipedia.org/wiki/Rust_(programming_language)) and [Go](https://go.dev)"
        ),
        "See <https://en.wikipedia.org/wiki/Rust_(programming_language)|Rust> and <https://go.dev|Go>"
    );
    assert_eq!(
        standard_markdown_to_mrkdwn("[Nested](https://example.com/a_(b_(c)))"),
        "<https://example.com/a_(b_(c))|Nested>"
    );
    // Unbalanced open paren stays literal instead of truncating.
    assert_eq!(
        standard_markdown_to_mrkdwn("[Broken](https://example.com/a_(b)"),
        "[Broken](https://example.com/a_(b)"
    );
}

#[test]
fn selectable_users_excludes_deleted_users() {
    use slackless_core::types::User;

    let mut fixtures = crate::fixtures::load();
    fixtures.users_mut().push(User {
        id: UserId::from("U_ACTIVE_TEST"),
        name: "active_user".into(),
        deleted: false,
        ..Default::default()
    });
    fixtures.users_mut().push(User {
        id: UserId::from("U_DELETED_TEST"),
        name: "deleted_user".into(),
        deleted: true,
        ..Default::default()
    });

    let ids: Vec<String> = elements::selectable_users(&fixtures)
        .into_iter()
        .map(|(_, id)| id)
        .collect();
    assert!(ids.iter().any(|id| id == "U_ACTIVE_TEST"));
    assert!(
        !ids.iter().any(|id| id == "U_DELETED_TEST"),
        "deleted users must be excluded from users_select / multi_users_select"
    );
}

#[test]
fn needs_prepare_inputs_matches_prepare_inputs_surfaces() {
    use slackless_core::types::AttachmentAction;

    // Plain messages and non-external interactive blocks do not need prepare_inputs.
    let plain = Message {
        ts: Ts::from("1700020001.000100"),
        text: "Just a plain message".into(),
        ..Default::default()
    };
    assert!(!needs_prepare_inputs(&plain));

    let non_input_blocks = Message {
        ts: Ts::from("1700020002.000100"),
        blocks: vec![
            Block::Unknown {
                r#type: "header".into(),
                raw: json!({ "type": "header", "text": { "type": "plain_text", "text": "Hi" } }),
            },
            Block::Unknown {
                r#type: "section".into(),
                raw: json!({
                    "type": "section",
                    "text": { "type": "mrkdwn", "text": "Body" },
                    "accessory": { "type": "button", "action_id": "b1", "text": { "type": "plain_text", "text": "Go" } }
                }),
            },
            Block::Unknown {
                r#type: "actions".into(),
                raw: json!({
                    "type": "actions",
                    "elements": [
                        { "type": "static_select", "action_id": "s1", "options": [] }
                    ]
                }),
            },
        ],
        attachments: vec![Attachment {
            actions: vec![
                AttachmentAction {
                    kind: "button".into(),
                    name: "ok".into(),
                    text: "OK".into(),
                    ..Default::default()
                },
                AttachmentAction {
                    kind: "select".into(),
                    name: "pick".into(),
                    text: "Pick".into(),
                    data_source: Some("static".into()),
                    ..Default::default()
                },
            ],
            ..Default::default()
        }],
        ..Default::default()
    };
    assert!(!needs_prepare_inputs(&non_input_blocks));

    // 1. `input` block -> true.
    let with_input = Message {
        ts: Ts::from("1700020003.000100"),
        blocks: vec![Block::Unknown {
            r#type: "input".into(),
            raw: json!({
                "type": "input",
                "block_id": "b1",
                "label": { "type": "plain_text", "text": "Title" },
                "element": { "type": "plain_text_input", "action_id": "a1" }
            }),
        }],
        ..Default::default()
    };
    assert!(needs_prepare_inputs(&with_input));

    // 2. `section.accessory` with `external_select` / `multi_external_select` -> true.
    for kind in ["external_select", "multi_external_select"] {
        let with_section_ext = Message {
            ts: Ts::from("1700020004.000100"),
            blocks: vec![Block::Unknown {
                r#type: "section".into(),
                raw: json!({
                    "type": "section",
                    "text": { "type": "mrkdwn", "text": "Pick" },
                    "accessory": { "type": kind, "action_id": "ext_acc" }
                }),
            }],
            ..Default::default()
        };
        assert!(
            needs_prepare_inputs(&with_section_ext),
            "section.accessory {kind} must require prepare_inputs"
        );
    }

    // 3. `actions` block containing `external_select` / `multi_external_select` -> true.
    for kind in ["external_select", "multi_external_select"] {
        let with_actions_ext = Message {
            ts: Ts::from("1700020005.000100"),
            blocks: vec![Block::Unknown {
                r#type: "actions".into(),
                raw: json!({
                    "type": "actions",
                    "elements": [
                        { "type": "button", "action_id": "btn" },
                        { "type": kind, "action_id": "ext_act" }
                    ]
                }),
            }],
            ..Default::default()
        };
        assert!(
            needs_prepare_inputs(&with_actions_ext),
            "actions.{kind} must require prepare_inputs"
        );
    }

    // 4. Legacy `attachments[].actions` external select -> true.
    let with_legacy_ext = Message {
        ts: Ts::from("1700020006.000100"),
        attachments: vec![Attachment {
            actions: vec![AttachmentAction {
                kind: "select".into(),
                name: "assignee".into(),
                text: "Assignee".into(),
                data_source: Some("external".into()),
                ..Default::default()
            }],
            ..Default::default()
        }],
        ..Default::default()
    };
    assert!(needs_prepare_inputs(&with_legacy_ext));
}

#[gpui::test]
fn single_line_blockkit_inputs_and_suggestion_queries_use_input_state_and_ignore_enter(
    cx: &mut gpui::TestAppContext,
) {
    use gpui::{Context, Focusable as _, Render};

    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });

    let ts = Ts::from("1700020010.000100");
    let blocks = vec![
        json!({
            "type": "input",
            "block_id": "b_single",
            "label": { "type": "plain_text", "text": "Single" },
            "element": {
                "type": "plain_text_input",
                "action_id": "a_single",
                "initial_value": "hello"
            }
        }),
        json!({
            "type": "input",
            "block_id": "b_multi",
            "label": { "type": "plain_text", "text": "Multi" },
            "element": {
                "type": "plain_text_input",
                "action_id": "a_multi",
                "multiline": true
            }
        }),
        json!({
            "type": "actions",
            "block_id": "b_ext",
            "elements": [{
                "type": "external_select",
                "action_id": "a_ext"
            }]
        }),
    ];

    struct InputHost {
        fixtures: Arc<Fixtures>,
        kit: Entity<BlockKitState>,
        ts: Ts,
        blocks: Vec<Json>,
    }
    impl Render for InputHost {
        fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let kcx = KitCx::new(&self.fixtures, Some(&self.kit), &self.ts)
                .with_suggestions(Rc::new(|_, _| {}));
            div()
                .size_full()
                .p_4()
                .child(render_raw_blocks(&self.blocks, &kcx, cx))
        }
    }

    let fixtures = Arc::new(crate::fixtures::load());
    let kit_slot: Rc<RefCell<Option<Entity<BlockKitState>>>> = Rc::new(RefCell::new(None));
    let kit_in = kit_slot.clone();
    let win = cx.open_window(gpui::size(px(640.), px(480.)), move |window, cx| {
        let kit = cx.new(|_| BlockKitState::default());
        prepare_raw_inputs(&kit, &ts, &blocks, window, cx);
        *kit_in.borrow_mut() = Some(kit.clone());
        let host = cx.new(|_| InputHost {
            fixtures,
            kit,
            ts,
            blocks,
        });
        gpui_kit::base::Root::new(host, window, cx)
    });
    let kit = kit_slot.borrow_mut().take().expect("BlockKitState");
    let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);

    let (single_state, query_state) = vcx.update(|window, cx| {
        let _ = window.draw(cx);
        let st = kit.read(cx);
        let single = match st.inputs.get("1700020010.000100/b_single/a_single") {
            Some(BlockInputState::Single(s)) => s.clone(),
            _ => panic!("single-line plain_text_input must use BlockInputState::Single"),
        };
        assert!(
            matches!(
                st.inputs.get("1700020010.000100/b_multi/a_multi"),
                Some(BlockInputState::Multi(_))
            ),
            "multiline plain_text_input must use BlockInputState::Multi"
        );
        let query = st
            .suggestion_queries
            .get("1700020010.000100/b_ext/a_ext")
            .cloned()
            .expect("external_select suggestion query must be prepared");
        single.update(cx, |s, cx| s.focus_handle(cx).focus(window, cx));
        let _ = window.draw(cx);
        (single, query)
    });

    vcx.simulate_keystrokes("enter");
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let val = single_state.read(cx).value();
        assert!(
            !val.contains('\n'),
            "pressing Enter in single-line plain_text_input must not insert a newline; got {val:?}"
        );
        query_state.update(cx, |s, cx| {
            s.set_value("query", window, cx);
            s.focus_handle(cx).focus(window, cx);
        });
        let _ = window.draw(cx);
    });

    vcx.simulate_keystrokes("enter");
    vcx.run_until_parked();
    vcx.read(|cx| {
        let val = query_state.read(cx).value();
        assert!(
            !val.contains('\n'),
            "pressing Enter in external_select suggestion query must not insert a newline; got {val:?}"
        );
        assert_eq!(val, "query");
    });
}

#[gpui::test]
fn closed_users_channels_and_multi_users_selects_render_selected_labels_lazily(
    cx: &mut gpui::TestAppContext,
) {
    use gpui::{Context, Modifiers, Render};
    use slackless_core::types::User;

    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });

    let mut fixtures = crate::fixtures::load();
    for (id, name) in [
        ("U_LAZY_1", "Ada"),
        ("U_LAZY_2", "Babbage"),
        ("U_LAZY_3", "Curie"),
    ] {
        fixtures.users_mut().push(User {
            id: UserId::from(id),
            name: name.to_lowercase(),
            real_name: Some(name.to_owned()),
            deleted: false,
            ..Default::default()
        });
    }
    let ch = fixtures
        .channels
        .iter()
        .find(|c| c.is_channel && !c.is_private)
        .expect("sample fixtures have at least one public channel")
        .clone();
    let expected_ch_label = fixtures.conversation_label(&ch);
    let fixtures = Arc::new(fixtures);
    let ts = Ts::from("1700020020.000100");
    let kit = cx.new(|_| BlockKitState::default());

    let user_sel = json!({
        "type": "users_select",
        "action_id": "u_sel",
        "placeholder": { "type": "plain_text", "text": "Pick user" },
        "initial_user": "U_LAZY_1"
    });
    let ch_sel = json!({
        "type": "channels_select",
        "action_id": "c_sel",
        "placeholder": { "type": "plain_text", "text": "Pick channel" },
        "initial_channel": ch.id.as_str()
    });
    let multi_user_sel_2 = json!({
        "type": "multi_users_select",
        "action_id": "mu_sel_2",
        "placeholder": { "type": "plain_text", "text": "Pick people" },
        "initial_users": ["U_LAZY_2", "U_LAZY_1"]
    });
    let multi_user_sel_3 = json!({
        "type": "multi_users_select",
        "action_id": "mu_sel_3",
        "placeholder": { "type": "plain_text", "text": "Pick people" },
        "initial_users": ["U_LAZY_3", "U_LAZY_2", "U_LAZY_1"]
    });

    cx.update(|cx| {
        let kcx = KitCx::new(&fixtures, Some(&kit), &ts);
        let user_opts = elements::SelectOptions::Users(Arc::clone(&fixtures));
        let ch_opts = elements::SelectOptions::Conversations {
            filter: None,
            public_only: true,
            fixtures: Arc::clone(&fixtures),
        };
        assert_eq!(
            elements::select_button_label(&user_sel, "k/u", &user_opts, &kcx, cx),
            "Ada"
        );
        assert_eq!(
            elements::select_button_label(&ch_sel, "k/c", &ch_opts, &kcx, cx),
            expected_ch_label
        );
        assert_eq!(
            elements::select_button_label(&multi_user_sel_2, "k/mu2", &user_opts, &kcx, cx),
            "Ada, Babbage"
        );
        assert_eq!(
            elements::select_button_label(&multi_user_sel_3, "k/mu3", &user_opts, &kcx, cx),
            "Ada, +2 more"
        );

        // Selecting a different user in BlockKitState overrides initial_user in O(1).
        kit.update(cx, |st, _| {
            st.choices.insert("k/u".into(), "U_LAZY_3".into());
        });
        assert_eq!(
            elements::select_button_label(&user_sel, "k/u", &user_opts, &kcx, cx),
            "Curie"
        );
    });

    // Render closed selects in a GPUI window and verify opening users_select lazily populates menu.
    let blocks = vec![json!({
        "type": "actions",
        "block_id": "b_lazy",
        "elements": [user_sel, ch_sel, multi_user_sel_2]
    })];
    let dispatched: Rc<RefCell<Vec<Json>>> = Rc::new(RefCell::new(Vec::new()));
    let dispatched_cb = dispatched.clone();
    let on_action: actions::ActionHandler = Rc::new(move |act, _, _| {
        if let actions::MessageAction::BlockAction { action, .. } = act {
            dispatched_cb.borrow_mut().push(action);
        }
    });

    struct LazyHost {
        fixtures: Arc<Fixtures>,
        kit: Entity<BlockKitState>,
        ts: Ts,
        blocks: Vec<Json>,
        on_action: actions::ActionHandler,
    }
    impl Render for LazyHost {
        fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let kcx = KitCx::new(&self.fixtures, Some(&self.kit), &self.ts)
                .dispatching_actions(self.on_action.clone());
            div()
                .size_full()
                .p_4()
                .child(render_raw_blocks(&self.blocks, &kcx, cx))
        }
    }

    let win = cx.open_window(gpui::size(px(800.), px(400.)), move |window, cx| {
        let host = cx.new(|_| LazyHost {
            fixtures,
            kit,
            ts,
            blocks,
            on_action,
        });
        gpui_kit::base::Root::new(host, window, cx)
    });
    let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });

    for sel in [
        "bk-1700020020.000100/b_lazy/u_sel",
        "bk-1700020020.000100/b_lazy/c_sel",
        "bk-1700020020.000100/b_lazy/mu_sel_2",
    ] {
        assert!(
            vcx.debug_bounds(sel).is_some(),
            "closed select {sel} must render"
        );
    }

    // Open users_select dropdown and select first option via keyboard to prove lazy menu works.
    let u_pt = vcx
        .debug_bounds("bk-1700020020.000100/b_lazy/u_sel")
        .expect("users_select button")
        .center();
    vcx.simulate_click(u_pt, Modifiers::default());
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    vcx.simulate_keystrokes("down enter");
    vcx.run_until_parked();
    assert_eq!(dispatched.borrow().len(), 1);
    assert!(
        dispatched.borrow()[0]["selected_user"].is_string(),
        "lazy users_select menu pick must dispatch selected_user"
    );
}

#[gpui::test]
fn confirm_dialog_gates_select_checkboxes_radios_datepicker_and_timepicker(
    cx: &mut gpui::TestAppContext,
) {
    use gpui::{Context, Modifiers, Render};

    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });

    let confirm_obj = json!({
        "title": { "type": "plain_text", "text": "Confirm &amp; proceed :rocket:" },
        "text": { "type": "plain_text", "text": "Apply this change?" },
        "confirm": { "type": "plain_text", "text": "Yes" },
        "deny": { "type": "plain_text", "text": "No" },
        "style": "danger"
    });
    let ts = Ts::from("1700020030.000100");
    let blocks = vec![
        json!({
            "type": "actions",
            "block_id": "b_conf",
            "elements": [
                {
                    "type": "static_select",
                    "action_id": "sel_c",
                    "confirm": confirm_obj,
                    "options": [
                        { "text": { "type": "plain_text", "text": "Alpha" }, "value": "a" },
                        { "text": { "type": "plain_text", "text": "Beta" }, "value": "b" }
                    ]
                },
                {
                    "type": "multi_static_select",
                    "action_id": "msel_c",
                    "confirm": confirm_obj,
                    "options": [
                        { "text": { "type": "plain_text", "text": "One" }, "value": "1" }
                    ]
                },
                {
                    "type": "timepicker",
                    "action_id": "tp_c",
                    "confirm": confirm_obj
                },
                {
                    "type": "datepicker",
                    "action_id": "dp_c",
                    "initial_date": "2026-12-01",
                    "confirm": confirm_obj
                }
            ]
        }),
        json!({
            "type": "actions",
            "block_id": "b_conf2",
            "elements": [
                {
                    "type": "checkboxes",
                    "action_id": "chk_c",
                    "confirm": confirm_obj,
                    "options": [
                        { "text": { "type": "plain_text", "text": "Enable" }, "value": "en" }
                    ]
                },
                {
                    "type": "radio_buttons",
                    "action_id": "rad_c",
                    "confirm": confirm_obj,
                    "options": [
                        { "text": { "type": "plain_text", "text": "Option X" }, "value": "x" }
                    ]
                }
            ]
        }),
    ];

    let fixtures = Arc::new(crate::fixtures::load());
    let kit = cx.new(|_| BlockKitState::default());
    let kit_check = kit.clone();
    let dispatched: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
    let dispatched_cb = dispatched.clone();
    let on_action: actions::ActionHandler = Rc::new(move |act, _, _| {
        if let actions::MessageAction::BlockAction { action, .. } = act {
            dispatched_cb
                .borrow_mut()
                .push(action["action_id"].as_str().unwrap_or_default().to_owned());
        }
    });

    struct ConfirmHost {
        fixtures: Arc<Fixtures>,
        kit: Entity<BlockKitState>,
        ts: Ts,
        blocks: Vec<Json>,
        on_action: actions::ActionHandler,
    }
    impl Render for ConfirmHost {
        fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let kcx = KitCx::new(&self.fixtures, Some(&self.kit), &self.ts)
                .dispatching_actions(self.on_action.clone());
            div()
                .size_full()
                .p_4()
                .child(render_raw_blocks(&self.blocks, &kcx, cx))
        }
    }

    let win = cx.open_window(gpui::size(px(800.), px(900.)), move |window, cx| {
        let host = cx.new(|_| ConfirmHost {
            fixtures,
            kit,
            ts,
            blocks,
            on_action,
        });
        gpui_kit::base::Root::new(host, window, cx)
    });
    let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });

    // 1. static_select with confirm opens alert dialog and does not mutate state on cancel.
    let sel_pt = vcx
        .debug_bounds("bk-1700020030.000100/b_conf/sel_c")
        .expect("static_select")
        .center();
    vcx.simulate_click(sel_pt, Modifiers::default());
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    vcx.simulate_keystrokes("down enter");
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(
            window.has_active_dialog(cx),
            "static_select with confirm must open confirmation dialog"
        );
        assert!(
            !kit_check
                .read(cx)
                .choices
                .contains_key("1700020030.000100/b_conf/sel_c"),
            "static_select must not mutate state before confirmation"
        );
        window.close_dialog(cx);
        let _ = window.draw(cx);
    });

    // 2. multi_static_select with confirm opens alert dialog.
    let msel_pt = vcx
        .debug_bounds("bk-1700020030.000100/b_conf/msel_c")
        .expect("multi_static_select")
        .center();
    vcx.simulate_click(msel_pt, Modifiers::default());
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    vcx.simulate_keystrokes("down enter");
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(
            window.has_active_dialog(cx),
            "multi_static_select with confirm must open confirmation dialog"
        );
        assert!(
            !kit_check
                .read(cx)
                .checked
                .contains_key("1700020030.000100/b_conf/msel_c"),
            "multi_static_select must not mutate state before confirmation"
        );
        window.close_dialog(cx);
        let _ = window.draw(cx);
    });

    // 3. timepicker with confirm opens alert dialog.
    let tp_pt = vcx
        .debug_bounds("bk-1700020030.000100/b_conf/tp_c")
        .expect("timepicker")
        .center();
    vcx.simulate_click(tp_pt, Modifiers::default());
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    vcx.simulate_keystrokes("down enter");
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(
            window.has_active_dialog(cx),
            "timepicker with confirm must open confirmation dialog"
        );
        window.close_dialog(cx);
        let _ = window.draw(cx);
    });

    // 4. checkboxes with confirm opens alert dialog.
    let chk_pt = vcx
        .debug_bounds("bk-1700020030.000100/b_conf2/chk_c-en")
        .expect("checkbox")
        .center();
    vcx.simulate_click(chk_pt, Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(
            window.has_active_dialog(cx),
            "checkboxes with confirm must open confirmation dialog"
        );
        window.close_dialog(cx);
        let _ = window.draw(cx);
    });

    // 5. radio_buttons with confirm opens alert dialog.
    let rad_pt = vcx
        .debug_bounds("bk-1700020030.000100/b_conf2/rad_c-x")
        .expect("radio")
        .center();
    vcx.simulate_click(rad_pt, Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(
            window.has_active_dialog(cx),
            "radio_buttons with confirm must open confirmation dialog"
        );
        window.close_dialog(cx);
        let _ = window.draw(cx);
    });

    // 6. datepicker with confirm opens alert dialog and does not update date on cancel.
    let dp_pt = vcx
        .debug_bounds("bk-1700020030.000100/b_conf/dp_c")
        .expect("datepicker")
        .center();
    vcx.simulate_click(dp_pt, Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    let day15 = vcx
        .debug_bounds("bk-cal-1700020030.000100/b_conf/dp_c-2026-12-15")
        .expect("datepicker day 15")
        .center();
    vcx.simulate_click(day15, Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(
            window.has_active_dialog(cx),
            "datepicker with confirm must open confirmation dialog"
        );
        assert!(
            !kit_check
                .read(cx)
                .choices
                .contains_key("1700020030.000100/b_conf/dp_c"),
            "datepicker must not mutate state before confirmation"
        );
        window.close_dialog(cx);
    });

    assert!(
        dispatched.borrow().is_empty(),
        "dismissed confirm dialogs must never dispatch actions; got {:?}",
        dispatched.borrow()
    );
}

#[gpui::test]
fn plain_label_and_attachment_footer_honor_html_entities_emoji_text_mode_and_clock_24h(
    cx: &mut gpui::TestAppContext,
) {
    use gpui::{Context, Render};

    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });

    // 1. plain_label decodes HTML entities and honors DisplayPrefs::emoji_text_mode.
    cx.update(|cx| {
        cx.set_global(crate::preferences::DisplayPrefs {
            emoji_text_mode: false,
            clock_24h: false,
            ..Default::default()
        });
        assert_eq!(
            plain_label("Ship &amp; deploy :rocket: &lt;prod&gt;", cx),
            "Ship & deploy \u{1F680} <prod>"
        );

        cx.set_global(crate::preferences::DisplayPrefs {
            emoji_text_mode: true,
            clock_24h: true,
            ..Default::default()
        });
        assert_eq!(
            plain_label("Ship &amp; deploy :rocket: &lt;prod&gt;", cx),
            "Ship & deploy :rocket: <prod>"
        );
    });

    // 2. Attachment footer timestamp respects DisplayPrefs::clock_24h and HTML/emoji prefs.
    let ts_secs: i64 = 1_700_000_000;
    let ts_str = Ts::new(ts_secs.to_string());
    let att = Attachment {
        footer: Some("Ops &amp; Alerts :rocket:".into()),
        ts: Some(json!(ts_secs)),
        ..Default::default()
    };
    cx.update(|cx| {
        cx.set_global(crate::preferences::DisplayPrefs {
            emoji_text_mode: false,
            clock_24h: false,
            ..Default::default()
        });
        let footer_12h =
            attachments::attachment_footer_text(&att, cx).expect("12h attachment footer");
        let expected_12h = format!(
            "Ops & Alerts \u{1F680} | {}",
            messages::day_and_time_with(&ts_str, false)
        );
        assert_eq!(footer_12h, expected_12h);
        assert!(
            footer_12h.contains("AM") || footer_12h.contains("PM"),
            "12h attachment footer must contain AM/PM; got {footer_12h:?}"
        );

        cx.set_global(crate::preferences::DisplayPrefs {
            emoji_text_mode: true,
            clock_24h: true,
            ..Default::default()
        });
        let footer_24h =
            attachments::attachment_footer_text(&att, cx).expect("24h attachment footer");
        let expected_24h = format!(
            "Ops & Alerts :rocket: | {}",
            messages::day_and_time_with(&ts_str, true)
        );
        assert_eq!(footer_24h, expected_24h);
        assert!(
            !footer_24h.contains("AM") && !footer_24h.contains("PM"),
            "24h attachment footer must omit AM/PM; got {footer_24h:?}"
        );
    });

    // 3. Render button, workflow_button, image title, and input label with entities & emoji_text_mode.
    let blocks = vec![
        json!({
            "type": "actions",
            "block_id": "b_lbl",
            "elements": [
                {
                    "type": "button",
                    "action_id": "b1",
                    "text": { "type": "plain_text", "text": "Build &amp; Ship :rocket:" }
                },
                {
                    "type": "workflow_button",
                    "action_id": "wf1",
                    "text": { "type": "plain_text", "text": "Run &lt;CI&gt; :rocket:" },
                    "workflow": { "trigger": { "url": "https://slack.com/shortcuts/Ft999" } }
                }
            ]
        }),
        json!({
            "type": "image",
            "block_id": "img_lbl",
            "title": { "type": "plain_text", "text": "Q1 &amp; Q2 :rocket:" },
            "alt_text": "chart",
            "image_url": "https://example.com/chart.png"
        }),
        json!({
            "type": "input",
            "block_id": "in_lbl",
            "label": { "type": "plain_text", "text": "Owner &amp; Team :rocket:" },
            "hint": { "type": "plain_text", "text": "Use &lt;handle&gt; :rocket:" },
            "element": { "type": "plain_text_input", "action_id": "a_in" }
        }),
    ];

    struct LabelHost {
        fixtures: Arc<Fixtures>,
        kit: Entity<BlockKitState>,
        ts: Ts,
        blocks: Vec<Json>,
    }
    impl Render for LabelHost {
        fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let kcx = KitCx::new(&self.fixtures, Some(&self.kit), &self.ts);
            div()
                .size_full()
                .p_4()
                .child(render_raw_blocks(&self.blocks, &kcx, cx))
        }
    }

    let fixtures = Arc::new(crate::fixtures::load());
    let ts = Ts::from("1700020040.000100");
    let win = cx.open_window(gpui::size(px(700.), px(600.)), move |window, cx| {
        let kit = cx.new(|_| BlockKitState::default());
        prepare_raw_inputs(&kit, &ts, &blocks, window, cx);
        let host = cx.new(|_| LabelHost {
            fixtures,
            kit,
            ts,
            blocks,
        });
        gpui_kit::base::Root::new(host, window, cx)
    });
    let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        cx.set_global(crate::preferences::DisplayPrefs {
            emoji_text_mode: false,
            clock_24h: false,
            ..Default::default()
        });
        let _ = window.draw(cx);
    });
}

#[test]
fn classifies_colored_link_and_video_unfurls_separately_from_bot_cards() {
    use slackless_core::types::{AttachmentAction, AttachmentField, Block};

    // Uncolored page preview matches both helpers.
    let page_preview = Attachment {
        from_url: Some("https://example.com/article".into()),
        service_name: Some("Example".into()),
        ..Default::default()
    };
    assert!(attachments::is_page_preview_attachment(&page_preview));
    assert!(attachments::is_link_unfurl_attachment(&page_preview));

    // Colored YouTube-style video unfurl keeps its color bar (not a plain page preview)
    // while still being treated as a link/video unfurl for preferences and dismissal.
    let mut yt_extra = serde_json::Map::new();
    yt_extra.insert(
        "video_html".into(),
        json!("<iframe src=\"https://www.youtube.com/embed/abc\"></iframe>"),
    );
    let yt_unfurl = Attachment {
        color: Some("ff0000".into()),
        from_url: Some("https://www.youtube.com/watch?v=abc".into()),
        service_name: Some("YouTube".into()),
        thumb_url: Some("https://i.ytimg.com/vi/abc/hqdefault.jpg".into()),
        extra: yt_extra.clone(),
        ..Default::default()
    };
    assert!(!attachments::is_page_preview_attachment(&yt_unfurl));
    assert!(attachments::is_link_unfurl_attachment(&yt_unfurl));

    // Colored video unfurl with video_html alone (no service_name) is also a link unfurl.
    let video_only = Attachment {
        color: Some("1ab7ea".into()),
        from_url: Some("https://vimeo.com/42".into()),
        extra: yt_extra,
        ..Default::default()
    };
    assert!(attachments::is_link_unfurl_attachment(&video_only));

    // Empty/null video_html without service_name is NOT a link unfurl.
    let mut empty_video = serde_json::Map::new();
    empty_video.insert("video_html".into(), json!("   "));
    let not_video = Attachment {
        color: Some("1ab7ea".into()),
        from_url: Some("https://example.com".into()),
        extra: empty_video,
        ..Default::default()
    };
    assert!(!attachments::is_link_unfurl_attachment(&not_video));

    // Structured colored bot cards (fields, actions, blocks, is_app_unfurl, or missing from_url)
    // are never classified as dismissible/hideable link unfurls.
    let mut bot_with_fields = Attachment {
        color: Some("#2BAC76".into()),
        from_url: Some("https://jira.example/browse/ENG-7".into()),
        service_name: Some("Jira".into()),
        fields: vec![AttachmentField {
            title: Some("Status".into()),
            value: Some("Open".into()),
            short: true,
        }],
        ..Default::default()
    };
    assert!(!attachments::is_link_unfurl_attachment(&bot_with_fields));

    bot_with_fields.fields.clear();
    bot_with_fields.actions.push(AttachmentAction {
        name: "ack".into(),
        text: "Acknowledge".into(),
        ..Default::default()
    });
    assert!(!attachments::is_link_unfurl_attachment(&bot_with_fields));

    bot_with_fields.actions.clear();
    bot_with_fields.blocks.push(Block::Unknown {
        r#type: "divider".into(),
        raw: json!({ "type": "divider" }),
    });
    assert!(!attachments::is_link_unfurl_attachment(&bot_with_fields));

    bot_with_fields.blocks.clear();
    bot_with_fields
        .extra
        .insert("is_app_unfurl".into(), json!(true));
    assert!(!attachments::is_link_unfurl_attachment(&bot_with_fields));

    // Plain color + text notification without from_url and message unfurls are untouched.
    let plain_alert = Attachment {
        color: Some("danger".into()),
        service_name: Some("Alertmanager".into()),
        text: Some("High CPU".into()),
        ..Default::default()
    };
    assert!(!attachments::is_link_unfurl_attachment(&plain_alert));

    let msg_unfurl = Attachment {
        is_msg_unfurl: true,
        color: Some("ff0000".into()),
        from_url: Some("https://acme.slack.com/archives/C1/p1".into()),
        service_name: Some("Slack".into()),
        ..Default::default()
    };
    assert!(!attachments::is_link_unfurl_attachment(&msg_unfurl));
}

#[gpui::test]
fn colored_video_unfurls_and_bot_cards_render_thumbs_play_overlay_prefs_and_dismiss(
    cx: &mut gpui::TestAppContext,
) {
    use gpui::{Context, Modifiers, Render, Resource, SharedUri};
    use slackless_core::types::AttachmentField;

    let cache = cx.update(|cx| {
        gpui_kit::init(cx);
        crate::theme::init(cx);
        cx.set_http_client(Arc::new(crate::media::OfflineHttp));
        let cache =
            crate::media::BoundedImageCache::new(crate::media::DEFAULT_MEDIA_IMAGE_CACHE_BYTES, cx);
        crate::media::set_default_image_cache(cache.clone(), cx);
        cx.set_global(crate::preferences::DisplayPrefs {
            link_previews: true,
            ..Default::default()
        });
        cache
    });

    let ts = Ts::from("1700021400.000100");
    let yt_url = "https://www.youtube.com/watch?v=gpui123";
    let yt_thumb = "https://example.invalid/yt-thumb.jpg";
    let vimeo_url = "https://vimeo.com/987654";
    let vimeo_poster = "https://example.invalid/vimeo-poster.jpg";
    let jira_thumb = "https://example.invalid/jira-thumb.png";
    let recovered_thumb = "https://example.invalid/recovered-thumb.png";
    let only_thumb = "https://example.invalid/only-thumb.png";

    let mut video_extra = serde_json::Map::new();
    video_extra.insert("video_html".into(), json!("<iframe/>"));

    let message = Message {
        ts: ts.clone(),
        attachments: vec![
            // 0: Colored YouTube-style unfurl (thumb_url + video_html, image_url: None)
            Attachment {
                color: Some("ff0000".into()),
                from_url: Some(yt_url.into()),
                service_name: Some("YouTube".into()),
                author_name: Some("RustConf".into()),
                title: Some("GPUI Performance".into()),
                title_link: Some(yt_url.into()),
                thumb_url: Some(yt_thumb.into()),
                extra: video_extra.clone(),
                ..Default::default()
            },
            // 1: Colored Vimeo-style unfurl (image_url + video_html)
            Attachment {
                color: Some("1ab7ea".into()),
                from_url: Some(vimeo_url.into()),
                service_name: Some("Vimeo".into()),
                title: Some("Vimeo Walkthrough".into()),
                image_url: Some(vimeo_poster.into()),
                extra: video_extra,
                ..Default::default()
            },
            // 2: Colored bot card with fields + thumb_url (must NOT hide when link_previews=false)
            Attachment {
                color: Some("#2BAC76".into()),
                from_url: Some("https://jira.example/browse/ENG-42".into()),
                service_name: Some("Jira".into()),
                title: Some("ENG-42: Render attachment thumbs".into()),
                fields: vec![AttachmentField {
                    title: Some("Status".into()),
                    value: Some("In Progress".into()),
                    short: true,
                }],
                thumb_url: Some(jira_thumb.into()),
                ..Default::default()
            },
            // 3: Invalid thumb_url must be safely ignored via valid_http_image_url
            Attachment {
                color: Some("warning".into()),
                title: Some("Invalid thumb card".into()),
                thumb_url: Some("javascript:alert(1)".into()),
                fallback: Some("Fallback shown only when rich empty".into()),
                ..Default::default()
            },
            // 4: Invalid image_url falls back cleanly to valid thumb_url
            Attachment {
                color: Some("good".into()),
                title: Some("Recovered thumb card".into()),
                image_url: Some("/relative/broken.png".into()),
                thumb_url: Some(recovered_thumb.into()),
                ..Default::default()
            },
            // 5: Thumb-only card (empty_rich must consider valid thumb_url)
            Attachment {
                color: Some("good".into()),
                thumb_url: Some(only_thumb.into()),
                fallback: Some("Should not be treated as empty_rich".into()),
                ..Default::default()
            },
            // 6: Empty/whitespace thumb_url must be safely ignored via valid_http_image_url
            Attachment {
                color: Some("warning".into()),
                thumb_url: Some("   ".into()),
                fallback: Some("Empty thumb falls back".into()),
                ..Default::default()
            },
        ],
        ..Default::default()
    };

    struct AttachmentCardHost {
        fixtures: Arc<Fixtures>,
        kit: Entity<BlockKitState>,
        cache: Entity<crate::media::BoundedImageCache>,
        message: Message,
        links: LinkHandler,
    }
    impl Render for AttachmentCardHost {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let kcx = KitCx::new(&self.fixtures, Some(&self.kit), &self.message.ts)
                .with_links(self.links.clone());
            div()
                .size_full()
                .p_4()
                .image_cache(self.cache.clone())
                .children(attachments(&self.message, &kcx, cx))
        }
    }

    let links_opened: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
    let links_cb = links_opened.clone();
    let links: LinkHandler = Rc::new(move |target, _, _| {
        if let LinkTarget::Url(u) = target {
            links_cb.borrow_mut().push(u.to_string());
        }
    });

    let mut fx = crate::fixtures::load();
    fx.sample = false;
    let fixtures = Arc::new(fx);
    let host_cache = cache.clone();
    let kit_slot: Rc<RefCell<Option<Entity<BlockKitState>>>> = Rc::new(RefCell::new(None));
    let kit_in = kit_slot.clone();
    let host_slot: Rc<RefCell<Option<Entity<AttachmentCardHost>>>> = Rc::new(RefCell::new(None));
    let host_in = host_slot.clone();

    let win = cx.open_window(gpui::size(px(800.), px(1400.)), move |window, cx| {
        let kit = cx.new(|_| BlockKitState::default());
        *kit_in.borrow_mut() = Some(kit.clone());
        let host = cx.new(|_| AttachmentCardHost {
            fixtures,
            kit,
            cache: host_cache,
            message,
            links,
        });
        *host_in.borrow_mut() = Some(host.clone());
        gpui_kit::base::Root::new(host, window, cx)
    });
    let kit = kit_slot.borrow_mut().take().expect("BlockKitState");
    let host = host_slot.borrow_mut().take().expect("AttachmentCardHost");
    let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });

    // 1. Colored YouTube unfurl renders card, thumb, play overlay, and dismiss button.
    for selector in [
        "bk-att-card-0",
        "bk-1700021400.000100-att-0-thumb",
        "bk-1700021400.000100-att-0-play",
        "bk-1700021400.000100-unfurl-0-dismiss",
        "bk-att-card-1",
        "bk-1700021400.000100-att-1-image",
        "bk-1700021400.000100-att-1-play",
        "bk-1700021400.000100-unfurl-1-dismiss",
        "bk-att-card-2",
        "bk-1700021400.000100-att-2-thumb",
        "bk-att-card-3",
        "bk-1700021400.000100-att-4-thumb",
        "bk-1700021400.000100-att-5-thumb",
        "bk-att-card-6",
    ] {
        let bounds = vcx
            .debug_bounds(selector)
            .unwrap_or_else(|| panic!("{selector} must render"));
        assert!(
            bounds.size.width > px(0.) && bounds.size.height > px(0.),
            "{selector} must have non-zero bounds"
        );
    }

    // Bot card must not render play overlay or dismiss button; invalid thumb/image URLs must not render.
    for absent in [
        "bk-1700021400.000100-att-2-play",
        "bk-1700021400.000100-unfurl-2-dismiss",
        "bk-1700021400.000100-att-3-thumb",
        "bk-1700021400.000100-att-3-play",
        "bk-1700021400.000100-att-4-image",
        "bk-1700021400.000100-att-6-thumb",
    ] {
        assert!(
            vcx.debug_bounds(absent).is_none(),
            "{absent} must not render"
        );
    }

    // Valid HTTP thumb/image URLs load into the cache; invalid URLs are never submitted.
    vcx.read(|cx| {
        let c = cache.read(cx);
        for valid in [
            yt_thumb,
            vimeo_poster,
            jira_thumb,
            recovered_thumb,
            only_thumb,
        ] {
            assert!(
                c.contains(&Resource::Uri(SharedUri::from(valid))),
                "valid attachment image URL must load into cache: {valid}"
            );
        }
        assert!(!c.contains(&Resource::Uri(SharedUri::from("javascript:alert(1)"))));
        assert!(!c.contains(&Resource::Uri(SharedUri::from("/relative/broken.png"))));
    });

    // 2. Clicking the play-button overlays routes both the YouTube and Vimeo URLs.
    for sel in [
        "bk-1700021400.000100-att-0-play",
        "bk-1700021400.000100-att-1-play",
    ] {
        let pt = vcx.debug_bounds(sel).expect(sel).center();
        vcx.simulate_click(pt, Modifiers::default());
        vcx.run_until_parked();
    }
    assert_eq!(
        *links_opened.borrow(),
        vec![yt_url.to_owned(), vimeo_url.to_owned()],
        "play overlays must route their video URLs"
    );

    // 3. Disabling DisplayPrefs::link_previews hides colored video unfurls while keeping bot cards visible.
    vcx.update(|window, cx| {
        cx.set_global(crate::preferences::DisplayPrefs {
            link_previews: false,
            ..Default::default()
        });
        host.update(cx, |_, cx| cx.notify());
        let _ = window.draw(cx);
    });
    assert!(
        vcx.debug_bounds("bk-att-card-0").is_none(),
        "YouTube unfurl must hide when link_previews is false"
    );
    assert!(
        vcx.debug_bounds("bk-att-card-1").is_none(),
        "Vimeo unfurl must hide when link_previews is false"
    );
    assert!(
        vcx.debug_bounds("bk-att-card-2").is_some()
            && vcx
                .debug_bounds("bk-1700021400.000100-att-2-thumb")
                .is_some(),
        "colored bot card with fields + thumb_url must remain visible when link_previews is false"
    );

    // 4. Re-enabling link_previews restores the YouTube unfurl; clicking dismiss hides only it.
    vcx.update(|window, cx| {
        cx.set_global(crate::preferences::DisplayPrefs {
            link_previews: true,
            ..Default::default()
        });
        host.update(cx, |_, cx| cx.notify());
        let _ = window.draw(cx);
    });
    let dismiss_pt = vcx
        .debug_bounds("bk-1700021400.000100-unfurl-0-dismiss")
        .expect("YouTube unfurl dismiss button")
        .center();
    vcx.simulate_click(dismiss_pt, Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        host.update(cx, |_, cx| cx.notify());
        let _ = window.draw(cx);
        assert!(
            kit.read(cx)
                .dismissed_unfurls
                .contains("1700021400.000100-unfurl-0"),
            "clicking dismiss on colored unfurl must record key in dismissed_unfurls"
        );
        cache.update(cx, |c, cx| c.clear(Some(window), cx));
    });
    assert!(
        vcx.debug_bounds("bk-att-card-0").is_none(),
        "dismissed colored YouTube unfurl must no longer render"
    );
    assert!(
        vcx.debug_bounds("bk-att-card-1").is_some(),
        "sibling colored Vimeo unfurl must remain visible"
    );
    assert!(
        vcx.debug_bounds("bk-att-card-2").is_some(),
        "bot card must remain visible after dismissing unfurl"
    );
}

#[gpui::test]
fn prepare_inputs_walks_attachment_blocks_and_nested_containers_with_depth_guard(
    cx: &mut gpui::TestAppContext,
) {
    use gpui::{Context, Render, Window};

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });

    // Static nested containers without inputs or external selects do NOT require prepare_inputs.
    let static_nested = Message {
        ts: Ts::from("1700022000.000001"),
        blocks: vec![
            Block::Unknown {
                r#type: "callout".into(),
                raw: json!({
                    "type": "callout",
                    "blocks": [
                        { "type": "section", "text": { "type": "mrkdwn", "text": "Static note" } }
                    ]
                }),
            },
            Block::Unknown {
                r#type: "container".into(),
                raw: json!({
                    "type": "container",
                    "blocks": [{
                        "type": "card",
                        "blocks": [
                            { "type": "divider" }
                        ]
                    }]
                }),
            },
        ],
        attachments: vec![Attachment {
            blocks: vec![Block::Unknown {
                r#type: "section".into(),
                raw: json!({
                    "type": "section",
                    "text": { "type": "mrkdwn", "text": "Attachment note" }
                }),
            }],
            ..Default::default()
        }],
        ..Default::default()
    };
    assert!(
        !needs_prepare_inputs(&static_nested),
        "static nested containers and attachment blocks must not trigger prepare_inputs"
    );

    // Each nested surface individually flips needs_prepare_inputs to true.
    let att_only = Message {
        ts: Ts::from("1700022000.000002"),
        attachments: vec![Attachment {
            blocks: vec![Block::Unknown {
                r#type: "input".into(),
                raw: json!({
                    "type": "input",
                    "block_id": "att_in",
                    "label": { "type": "plain_text", "text": "Attachment Note" },
                    "element": { "type": "plain_text_input", "action_id": "a_att" }
                }),
            }],
            ..Default::default()
        }],
        ..Default::default()
    };
    assert!(needs_prepare_inputs(&att_only));

    for container_kind in ["alert", "callout", "card", "container"] {
        let nested_msg = Message {
            ts: Ts::from("1700022000.000003"),
            blocks: vec![Block::Unknown {
                r#type: container_kind.into(),
                raw: json!({
                    "type": container_kind,
                    "blocks": [{
                        "type": "input",
                        "block_id": "nested_in",
                        "label": { "type": "plain_text", "text": "Field" },
                        "element": { "type": "plain_text_input", "action_id": "a_nested" }
                    }]
                }),
            }],
            ..Default::default()
        };
        assert!(
            needs_prepare_inputs(&nested_msg),
            "needs_prepare_inputs must find input nested inside {container_kind}"
        );
    }

    // Pathological nesting deeper than MAX_PREPARE_INPUT_DEPTH is bounded safely.
    let mut deep = json!({
        "type": "input",
        "block_id": "too_deep",
        "label": { "type": "plain_text", "text": "Deep" },
        "element": { "type": "plain_text_input", "action_id": "a_deep" }
    });
    for _ in 0..12 {
        deep = json!({ "type": "container", "blocks": [deep] });
    }
    let over_deep_msg = Message {
        ts: Ts::from("1700022000.000004"),
        blocks: vec![Block::Unknown {
            r#type: "container".into(),
            raw: deep,
        }],
        ..Default::default()
    };
    assert!(
        !needs_prepare_inputs(&over_deep_msg),
        "recursion depth guard must stop before pathological nesting depth"
    );

    // Combined message exercising attachment.blocks + callout + card + nested container->card.
    let msg = Message {
        ts: Ts::from("1700022000.000100"),
        blocks: vec![
            Block::Unknown {
                r#type: "callout".into(),
                raw: json!({
                    "type": "callout",
                    "blocks": [{
                        "type": "input",
                        "block_id": "in_callout",
                        "label": { "type": "plain_text", "text": "Callout input" },
                        "element": { "type": "plain_text_input", "action_id": "a_co", "initial_value": "hi" }
                    }]
                }),
            },
            Block::Unknown {
                r#type: "card".into(),
                raw: json!({
                    "type": "card",
                    "block_id": "card_blk",
                    "blocks": [{
                        "type": "input",
                        "block_id": "in_card",
                        "label": { "type": "plain_text", "text": "Card input" },
                        "element": { "type": "plain_text_input", "action_id": "a_card" }
                    }],
                    "actions": [{
                        "type": "external_select",
                        "action_id": "a_card_ext",
                        "placeholder": { "type": "plain_text", "text": "Search card" }
                    }]
                }),
            },
            Block::Unknown {
                r#type: "container".into(),
                raw: json!({
                    "type": "container",
                    "blocks": [{
                        "type": "card",
                        "blocks": [{
                            "type": "input",
                            "block_id": "in_container",
                            "label": { "type": "plain_text", "text": "Container input" },
                            "element": { "type": "plain_text_input", "action_id": "a_cont" }
                        }]
                    }]
                }),
            },
        ],
        attachments: vec![Attachment {
            color: Some("36a64f".into()),
            blocks: vec![
                Block::Unknown {
                    r#type: "input".into(),
                    raw: json!({
                        "type": "input",
                        "block_id": "att_in",
                        "label": { "type": "plain_text", "text": "Attachment input" },
                        "element": { "type": "plain_text_input", "action_id": "a_att" }
                    }),
                },
                Block::Unknown {
                    r#type: "section".into(),
                    raw: json!({
                        "type": "section",
                        "block_id": "att_sec",
                        "text": { "type": "mrkdwn", "text": "Pick" },
                        "accessory": { "type": "external_select", "action_id": "a_ext" }
                    }),
                },
            ],
            ..Default::default()
        }],
        ..Default::default()
    };
    assert!(needs_prepare_inputs(&msg));

    struct NestedPrepHost {
        fixtures: Arc<Fixtures>,
        kit: Entity<BlockKitState>,
        msg: Message,
    }
    impl Render for NestedPrepHost {
        fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let kcx = KitCx::new(&self.fixtures, Some(&self.kit), &self.msg.ts);
            let mut col = v_flex().size_full().p_4().gap_2();
            for (ix, blk) in self.msg.blocks.iter().enumerate() {
                if let Block::Unknown { r#type, raw } = blk
                    && let Some(el) = block(r#type, raw, ix, &kcx, cx)
                {
                    col = col.child(el);
                }
            }
            if let Some(atts) = attachments(&self.msg, &kcx, cx) {
                col = col.child(atts);
            }
            col
        }
    }

    let fixtures = Arc::new(crate::fixtures::load());
    let kit = cx.new(|_| BlockKitState::default());
    let kit_check = kit.clone();
    let msg_for_host = msg.clone();
    let win = cx.open_window(gpui::size(px(800.), px(900.)), move |window, cx| {
        prepare_inputs(&kit, &msg_for_host, window, cx);
        prepare_inputs(&kit, &over_deep_msg, window, cx);
        let host = cx.new(|_| NestedPrepHost {
            fixtures,
            kit,
            msg: msg_for_host,
        });
        gpui_kit::base::Root::new(host, window, cx)
    });
    let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        let st = kit_check.read(cx);
        for expected_input in [
            "1700022000.000100/in_callout/a_co",
            "1700022000.000100/in_card/a_card",
            "1700022000.000100/in_container/a_cont",
            "1700022000.000100-att0/att_in/a_att",
        ] {
            assert!(
                st.inputs.contains_key(expected_input),
                "prepare_inputs must prepare {expected_input}; got keys {:?}",
                st.inputs.keys().collect::<Vec<_>>()
            );
        }
        assert!(
            !st.inputs.contains_key("1700022000.000004/too_deep/a_deep"),
            "depth guard must skip over-deep nested input"
        );
        for expected_query in [
            "1700022000.000100/card_blk/a_card_ext",
            "1700022000.000100-att0/att_sec/a_ext",
        ] {
            assert!(
                st.suggestion_queries.contains_key(expected_query),
                "prepare_inputs must prepare suggestion query {expected_query}; got {:?}",
                st.suggestion_queries.keys().collect::<Vec<_>>()
            );
        }
    });

    // Rendered debug selectors prove prepared keys match what the renderers actually look up.
    for selector in [
        "bk-input-1700022000.000100/in_callout/a_co",
        "bk-input-1700022000.000100/in_card/a_card",
        "bk-input-1700022000.000100/in_container/a_cont",
        "bk-input-1700022000.000100-att0/att_in/a_att",
    ] {
        assert!(
            vcx.debug_bounds(selector).is_some(),
            "rendered input widget must mount for prepared key {selector}"
        );
    }
}

#[gpui::test]
fn block_errors_clear_when_block_id_contains_slashes(cx: &mut gpui::TestAppContext) {
    use gpui::{Context, Modifiers, Render, Window};

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });

    let fixtures = Arc::new(crate::fixtures::load());
    let ts = Ts::from("slash-errs");
    let blocks = vec![
        json!({
            "type": "input",
            "block_id": "form/section/1",
            "label": { "type": "plain_text", "text": "Date" },
            "element": { "type": "datepicker", "action_id": "a_dp", "initial_date": "2026-12-10" }
        }),
        json!({
            "type": "input",
            "block_id": "form/section/2",
            "label": { "type": "plain_text", "text": "Tags" },
            "element": {
                "type": "multi_static_select",
                "action_id": "a_multi",
                "options": [
                    { "text": { "type": "plain_text", "text": "Urgent" }, "value": "urgent" }
                ]
            }
        }),
        json!({
            "type": "input",
            "block_id": "form/section/3",
            "label": { "type": "plain_text", "text": "Priority" },
            "element": {
                "type": "static_select",
                "action_id": "a_sel",
                "options": [
                    { "text": { "type": "plain_text", "text": "High" }, "value": "high" }
                ]
            }
        }),
        json!({
            "type": "input",
            "block_id": "form/section/4",
            "label": { "type": "plain_text", "text": "Confirm" },
            "element": {
                "type": "checkboxes",
                "action_id": "a_chk",
                "options": [
                    { "text": { "type": "plain_text", "text": "Ready" }, "value": "ready" }
                ]
            }
        }),
        json!({
            "type": "input",
            "block_id": "form/section/5",
            "label": { "type": "plain_text", "text": "Mode" },
            "element": {
                "type": "radio_buttons",
                "action_id": "a_rad",
                "options": [
                    { "text": { "type": "plain_text", "text": "Fast" }, "value": "fast" }
                ]
            }
        }),
        json!({
            "type": "input",
            "block_id": "form/section/6",
            "label": { "type": "plain_text", "text": "When" },
            "element": { "type": "datetimepicker", "action_id": "a_dtp" }
        }),
        json!({
            "type": "input",
            "block_id": "form/section/7",
            "label": { "type": "plain_text", "text": "Files" },
            "element": { "type": "file_input", "action_id": "a_file", "max_files": 2 }
        }),
    ];

    let kit = cx.new(|_| {
        let mut st = BlockKitState::default();
        st.set_block_errors(HashMap::from([
            (
                "form".to_owned(),
                "Unrelated sibling block error".to_owned(),
            ),
            ("form/section/1".to_owned(), "Date required".to_owned()),
            ("form/section/2".to_owned(), "Tags required".to_owned()),
            ("form/section/3".to_owned(), "Priority required".to_owned()),
            ("form/section/4".to_owned(), "Check required".to_owned()),
            ("form/section/5".to_owned(), "Mode required".to_owned()),
            ("form/section/6".to_owned(), "When required".to_owned()),
            ("form/section/7".to_owned(), "File required".to_owned()),
        ]));
        st.files.insert(
            "slash-errs/form/section/7/a_file".to_owned(),
            vec!["/tmp/old.txt".to_owned()],
        );
        st
    });

    struct SlashErrHost {
        fixtures: Arc<Fixtures>,
        kit: Entity<BlockKitState>,
        ts: Ts,
        blocks: Vec<Json>,
    }
    impl Render for SlashErrHost {
        fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let kcx = KitCx::new(&self.fixtures, Some(&self.kit), &self.ts);
            div()
                .size_full()
                .p_4()
                .child(render_raw_blocks(&self.blocks, &kcx, cx))
        }
    }

    let kit_check = kit.clone();
    let win = cx.open_window(gpui::size(px(800.), px(1400.)), move |window, cx| {
        let host = cx.new(|_| SlashErrHost {
            fixtures,
            kit,
            ts,
            blocks,
        });
        gpui_kit::base::Root::new(host, window, cx)
    });
    let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });

    // 1. Datepicker with slash block_id.
    let dp_pt = vcx
        .debug_bounds("bk-slash-errs/form/section/1/a_dp")
        .expect("datepicker trigger")
        .center();
    vcx.simulate_click(dp_pt, Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    let day15 = vcx
        .debug_bounds("bk-cal-slash-errs/form/section/1/a_dp-2026-12-15")
        .expect("datepicker day 15")
        .center();
    vcx.simulate_click(day15, Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(kit_check.read(cx).block_error("form/section/1").is_none());
        assert!(kit_check.read(cx).block_error("form").is_some());
    });

    // 2. multi_static_select with slash block_id.
    let multi_pt = vcx
        .debug_bounds("bk-slash-errs/form/section/2/a_multi")
        .expect("multi select trigger")
        .center();
    vcx.simulate_click(multi_pt, Modifiers::default());
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    vcx.simulate_keystrokes("down enter");
    vcx.run_until_parked();
    vcx.simulate_keystrokes("escape");
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(kit_check.read(cx).block_error("form/section/2").is_none());
        assert!(kit_check.read(cx).block_error("form").is_some());
    });

    // 3. static_select (dropdown) with slash block_id.
    let sel_pt = vcx
        .debug_bounds("bk-slash-errs/form/section/3/a_sel")
        .expect("static select trigger")
        .center();
    vcx.simulate_click(sel_pt, Modifiers::default());
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    vcx.simulate_keystrokes("down enter");
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(kit_check.read(cx).block_error("form/section/3").is_none());
        assert!(kit_check.read(cx).block_error("form").is_some());
    });

    // 4. checkboxes with slash block_id.
    let chk_pt = vcx
        .debug_bounds("bk-slash-errs/form/section/4/a_chk-ready")
        .expect("checkbox option")
        .center();
    vcx.simulate_click(chk_pt, Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(kit_check.read(cx).block_error("form/section/4").is_none());
        assert!(kit_check.read(cx).block_error("form").is_some());
    });

    // 5. radio_buttons with slash block_id.
    let rad_pt = vcx
        .debug_bounds("bk-slash-errs/form/section/5/a_rad-fast")
        .expect("radio option")
        .center();
    vcx.simulate_click(rad_pt, Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(kit_check.read(cx).block_error("form/section/5").is_none());
        assert!(kit_check.read(cx).block_error("form").is_some());
    });

    // 6. datetimepicker with slash block_id.
    let dtp_pt = vcx
        .debug_bounds("bk-dtp-slash-errs/form/section/6/a_dtp")
        .expect("datetimepicker trigger")
        .center();
    vcx.simulate_click(dtp_pt, Modifiers::default());
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    vcx.simulate_keystrokes("down enter");
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(kit_check.read(cx).block_error("form/section/6").is_none());
        assert!(kit_check.read(cx).block_error("form").is_some());
    });

    // 7. file_input clear + apply_file_input_selection with slash block_id.
    let clear_pt = vcx
        .debug_bounds("bk-file-clear-slash-errs/form/section/7/a_file")
        .expect("file clear button")
        .center();
    vcx.simulate_click(clear_pt, Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|_, cx| {
        assert!(kit_check.read(cx).block_error("form/section/7").is_none());
        assert!(kit_check.read(cx).block_error("form").is_some());
        kit_check.update(cx, |st, _| {
            st.set_block_errors(HashMap::from([
                ("form".to_owned(), "Still here".to_owned()),
                (
                    "form/section/7".to_owned(),
                    "File required again".to_owned(),
                ),
            ]));
        });
        elements::apply_file_input_selection(
            &kit_check,
            "slash-errs/form/section/7/a_file".to_owned(),
            "form/section/7",
            vec![std::path::PathBuf::from("/tmp/new.pdf")],
            2,
            cx,
        );
        assert!(kit_check.read(cx).block_error("form/section/7").is_none());
        assert!(kit_check.read(cx).block_error("form").is_some());
    });
}

#[test]
fn datetimepicker_tomorrow_9am_computes_local_nine_am_across_zones_and_dst() {
    let at_utc = |y: i64, m: u32, d: u32, h: i64, min: i64, sec: i64| -> i64 {
        slackless_core::types::time::days_from_civil(y, m, d) * 86_400 + h * 3_600 + min * 60 + sec
    };

    // 1. UTC at 14:37:22 -> tomorrow 09:00:00 UTC (NOT now + 86_400).
    let now_utc = at_utc(2026, 6, 15, 14, 37, 22);
    let tomorrow_utc = local_9am_days_ahead_with_offset(now_utc, 1, |_| 0);
    assert_eq!(tomorrow_utc, at_utc(2026, 6, 16, 9, 0, 0));
    assert_ne!(tomorrow_utc, now_utc + 86_400);

    // 2. Negative UTC offset (PDT, UTC-07:00): 2026-06-15 02:00 UTC is 2026-06-14 19:00 local.
    //    Tomorrow 09:00 local = 2026-06-15 09:00 PDT = 2026-06-15 16:00 UTC.
    let base_utc = at_utc(2026, 6, 15, 2, 0, 0);
    let tomorrow_pdt = local_9am_days_ahead_with_offset(base_utc, 1, |_| -7 * 3_600);
    assert_eq!(tomorrow_pdt, at_utc(2026, 6, 15, 16, 0, 0));
    assert_ne!(tomorrow_pdt, base_utc + 86_400);

    // 3. Positive UTC offset (JST, UTC+09:00): 2026-06-15 20:15 UTC is 2026-06-16 05:15 local.
    //    Tomorrow 09:00 local = 2026-06-17 09:00 JST = 2026-06-17 00:00 UTC.
    let late_utc = at_utc(2026, 6, 15, 20, 15, 0);
    let tomorrow_jst = local_9am_days_ahead_with_offset(late_utc, 1, |_| 9 * 3_600);
    assert_eq!(tomorrow_jst, at_utc(2026, 6, 17, 0, 0, 0));

    // 4. Spring-forward DST transition (America/New_York: 2026-03-08 07:00 UTC switches -5h -> -4h).
    //    2026-03-08 01:00 UTC is 2026-03-07 20:00 EST (-5h).
    //    Tomorrow 09:00 local = 2026-03-08 09:00 EDT (-4h) = 2026-03-08 13:00 UTC.
    let dst_transition = at_utc(2026, 3, 8, 7, 0, 0);
    let pre_dst = at_utc(2026, 3, 8, 1, 0, 0);
    let tomorrow_dst = local_9am_days_ahead_with_offset(pre_dst, 1, |ts| {
        if ts < dst_transition {
            -5 * 3_600
        } else {
            -4 * 3_600
        }
    });
    assert_eq!(tomorrow_dst, at_utc(2026, 3, 8, 13, 0, 0));
}

#[gpui::test]
fn datetimepicker_widget_tomorrow_9am_preset_picks_local_9am_next_day(
    cx: &mut gpui::TestAppContext,
) {
    use gpui::{Context, Modifiers, Render, Window};
    use jiff::ToSpan as _;

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });

    let fixtures = Arc::new(crate::fixtures::load());
    let ts = Ts::from("dtp-preset");
    let blocks = vec![json!({
        "type": "input",
        "block_id": "b_dtp",
        "label": { "type": "plain_text", "text": "Schedule" },
        "element": { "type": "datetimepicker", "action_id": "a_dtp" }
    })];
    let kit = cx.new(|_| BlockKitState::default());

    struct DtpHost {
        fixtures: Arc<Fixtures>,
        kit: Entity<BlockKitState>,
        ts: Ts,
        blocks: Vec<Json>,
    }
    impl Render for DtpHost {
        fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let kcx = KitCx::new(&self.fixtures, Some(&self.kit), &self.ts);
            div()
                .size_full()
                .p_4()
                .child(render_raw_blocks(&self.blocks, &kcx, cx))
        }
    }

    let kit_check = kit.clone();
    let before = messages::now_secs();
    let win = cx.open_window(gpui::size(px(640.), px(480.)), move |window, cx| {
        let host = cx.new(|_| DtpHost {
            fixtures,
            kit,
            ts,
            blocks,
        });
        gpui_kit::base::Root::new(host, window, cx)
    });
    let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });

    let dtp_pt = vcx
        .debug_bounds("bk-dtp-dtp-preset/b_dtp/a_dtp")
        .expect("datetimepicker button")
        .center();
    vcx.simulate_click(dtp_pt, Modifiers::default());
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    // Presets are: [0] Now, [1] In 1 hour, [2] Tomorrow, 9:00 AM, [3] Next week.
    vcx.simulate_keystrokes("down down down enter");
    vcx.run_until_parked();
    let after = messages::now_secs();

    vcx.read(|cx| {
        let picked: i64 = kit_check
            .read(cx)
            .choices
            .get("dtp-preset/b_dtp/a_dtp")
            .expect("Tomorrow, 9:00 AM preset stored in choices")
            .parse()
            .expect("numeric unix timestamp");
        let expected_before = local_9am_days_ahead(before, 1);
        let expected_after = local_9am_days_ahead(after, 1);
        assert!(
            picked == expected_before || picked == expected_after,
            "picked {picked} must equal local tomorrow 9:00 AM ({expected_before}..={expected_after})"
        );
        let local_sec_of_day = (picked + messages::local_utc_offset(picked)).rem_euclid(86_400);
        assert_eq!(
            local_sec_of_day,
            9 * 3_600,
            "Tomorrow, 9:00 AM preset must land on exact local 09:00:00"
        );
        assert_eq!(messages::clock(picked, None), "9:00 AM");
        let today = jiff::civil::Date::strptime("%Y-%m-%d", messages::iso_date(before))
            .expect("valid today iso date");
        let picked_date = jiff::civil::Date::strptime("%Y-%m-%d", messages::iso_date(picked))
            .expect("valid picked iso date");
        let next_day = today.checked_add(1.day()).expect("next calendar day");
        let rollover_day = next_day.checked_add(1.day()).expect("rollover calendar day");
        assert!(
            picked_date == next_day || picked_date == rollover_day,
            "picked date {picked_date} must be the next calendar day after {today}"
        );
    });
}

#[test]
fn validate_text_input_hardens_email_and_url_edge_cases() {
    let email = json!({ "type": "email_text_input" });
    for valid in [
        "alice@example.com",
        "alice.smith+tag@sub.example.co.uk",
        "ops@example-1.io",
        "  alice@example.com  ",
    ] {
        assert!(
            validate_text_input(&email, valid).is_none(),
            "expected valid email {valid:?} to pass"
        );
    }
    for invalid in [
        "a@b@c.com",
        "a@.b",
        "a@b.",
        "a@b..c",
        "a@b..com",
        ".a@example.com",
        "a.@example.com",
        "a..b@example.com",
        "@example.com",
        "alice@",
        "alice@localhost",
        "alice@example.c",
        "alice@-example.com",
        "alice@example-.com",
        "alice smith@example.com",
        "alice@exa mple.com",
    ] {
        assert!(
            validate_text_input(&email, invalid).is_some(),
            "expected invalid email {invalid:?} to fail"
        );
    }

    let url = json!({ "type": "url_text_input" });
    for valid in [
        "https://example.com",
        "HTTPS://example.com",
        "HTTP://Example.COM/path?q=1#frag",
        "http://localhost:3000",
        "http://localhost/health",
        "http://127.0.0.1:8080/status",
        "https://[::1]:8443/api",
        "https://sub-1.slack.com/app",
    ] {
        assert!(
            validate_text_input(&url, valid).is_none(),
            "expected valid url {valid:?} to pass"
        );
    }
    for invalid in [
        "https://.",
        "https://..",
        "https://foo..bar",
        "https://.example.com",
        "https://example.com.",
        "https://-example.com",
        "https://notadomain",
        "javascript:alert(1)",
        "ftp://example.com",
        "http:example.com",
        "https://",
        "https:///path",
        "https://example.com/a b",
        "https://exa\tmple.com",
    ] {
        assert!(
            validate_text_input(&url, invalid).is_some(),
            "expected invalid url {invalid:?} to fail"
        );
    }
}
