//! Behavior-bearing `wiremock` tests for `SlackApi` methods: pagination, cursor cycle stops,
//! endpoint fallbacks, request parameter invariants, and input validation.

use wiremock::matchers::{body_string_contains, method as http_method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::*;

async fn mock_api() -> (MockServer, SlackApi) {
    let server = MockServer::start().await;
    let api = SlackApi::new(&format!("{}/api/", server.uri()), "xoxc-test", "xoxd-test")
        .expect("api")
        .with_edge_base(&format!("{}/cache/", server.uri()))
        .expect("edge base");
    (server, api)
}

async fn mount_post(server: &MockServer, endpoint: &str, body: Value) {
    Mock::given(http_method("POST"))
        .and(path(format!("/api/{endpoint}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(body))
        .mount(server)
        .await;
}

#[tokio::test]
async fn pagination_filtering_batching_and_request_param_invariants() {
    let (server, api) = mock_api().await;
    let ch = ChannelId::from("C1");
    let ts = Ts::from("1700000001.000100");

    // 1. channel_managers filters only CHANNEL_MANAGER_ROLE and stops on repeated cursor.
    Mock::given(http_method("POST"))
        .and(path("/api/admin.roles.entity.listAssignments"))
        .and(body_string_contains("cursor=r2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "role_assignments": [
                { "role_id": "Rl0A", "users": ["U2"] },
                { "role_id": "RlOther", "users": ["U99"] }
            ],
            "response_metadata": { "next_cursor": "r2" }
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(http_method("POST"))
        .and(path("/api/admin.roles.entity.listAssignments"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "role_assignments": [{ "role_id": "Rl0A", "users": ["U1"] }],
            "response_metadata": { "next_cursor": "r2" }
        })))
        .expect(1)
        .mount(&server)
        .await;
    let mgrs = tokio::time::timeout(std::time::Duration::from_secs(5), api.channel_managers(&ch))
        .await
        .expect("cursor cycle must terminate")
        .expect("managers");
    assert_eq!(mgrs, vec![UserId::from("U1"), UserId::from("U2")]);

    // 2. client_dms_all sets is_im / is_mpim across pages.
    Mock::given(http_method("POST"))
        .and(path("/api/client.dms"))
        .and(body_string_contains("cursor=d2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "ims": [],
            "mpims": [{ "id": "G1", "latest": "2.0" }]
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(http_method("POST"))
        .and(path("/api/client.dms"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "ims": [{ "id": "D1", "latest": "1.0" }],
            "mpims": [],
            "response_metadata": { "next_cursor": "d2" }
        })))
        .expect(1)
        .mount(&server)
        .await;
    let dms = api.client_dms_all().await.expect("dms");
    assert_eq!(dms.len(), 2);
    assert!(dms[0].is_im && !dms[0].is_mpim);
    assert!(dms[1].is_mpim && !dms[1].is_im);

    // 3. users.channelSections.list merges same section across top-level cursor pages.
    Mock::given(http_method("POST"))
        .and(path("/api/users.channelSections.list"))
        .and(body_string_contains("cursor=s2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "channel_sections": [{ "channel_section_id": "L1", "name": "Starred", "channel_ids_page": { "channel_ids": ["C2"] } }]
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(http_method("POST"))
        .and(path("/api/users.channelSections.list"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "cursor": "s2",
            "channel_sections": [{ "channel_section_id": "L1", "name": "Starred", "channel_ids_page": { "channel_ids": ["C1"] } }]
        })))
        .expect(1)
        .mount(&server)
        .await;
    let sections = api.users_channel_sections_list().await.expect("sections");
    assert_eq!(sections.len(), 1);
    assert_eq!(
        sections[0].channel_ids,
        vec![ChannelId::from("C1"), ChannelId::from("C2")]
    );

    // 4. reactions trim surrounding colons; messages_list batches > 8 channels in 2 requests.
    for ep in [method::REACTIONS_ADD, method::REACTIONS_REMOVE] {
        Mock::given(http_method("POST"))
            .and(path(format!("/api/{ep}")))
            .and(body_string_contains("name=thumbsup"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({ "ok": true })),
            )
            .expect(1)
            .mount(&server)
            .await;
    }
    api.reactions_add(&ch, &ts, ":thumbsup:")
        .await
        .expect("add");
    api.reactions_remove(&ch, &ts, "::thumbsup::")
        .await
        .expect("rm");

    Mock::given(http_method("POST"))
        .and(path("/api/messages.list"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "messages_data": { "C0": { "messages": [{ "ts": "1.0", "text": "m" }] } }
        })))
        .expect(2)
        .mount(&server)
        .await;
    let ids: Vec<(ChannelId, Vec<Ts>)> = (0..12)
        .map(|i| (ChannelId::from(format!("C{i}")), vec![Ts::from("1.0")]))
        .collect();
    let _ = api.messages_list(&ids).await.expect("batched");

    // 5. saved_list enforces `limit` cap across pages; team_profile_get drops blank labels.
    Mock::given(http_method("POST"))
        .and(path("/api/saved.list"))
        .and(body_string_contains("cursor=sv2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "saved_items": [
                { "item_id": "C2", "item_type": "message", "ts": "2.0" },
                { "item_id": "C3", "item_type": "message", "ts": "3.0" }
            ]
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(http_method("POST"))
        .and(path("/api/saved.list"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "saved_items": [{ "item_id": "C1", "item_type": "message", "ts": "1.0" }],
            "response_metadata": { "next_cursor": "sv2" }
        })))
        .expect(1)
        .mount(&server)
        .await;
    assert_eq!(api.saved_list("saved", 2).await.expect("saved").len(), 2);

    mount_post(
        &server,
        method::TEAM_PROFILE_GET,
        serde_json::json!({ "ok": true, "profile": { "fields": [{ "id": "Xf1", "label": "Role" }, { "id": "Xf2", "label": "" }] } }),
    )
    .await;
    let fields = api.team_profile_get().await.expect("team profile");
    assert_eq!(fields.len(), 1);
    assert_eq!(fields.get("Xf1").map(String::as_str), Some("Role"));

    // 6. Edge channels search marks `member_channels` as `is_member = true`.
    Mock::given(http_method("POST"))
        .and(path("/cache/T1/channels/search"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "results": [{ "id": "C1", "name": "eng", "is_member": false }, { "id": "C2", "name": "ops", "is_member": false }],
            "member_channels": ["C1"]
        })))
        .expect(1)
        .mount(&server)
        .await;
    let edge_ch = api
        .edge_channels_search(&TeamId::from("T1"), "e", 10)
        .await
        .expect("edge channels");
    assert!(edge_ch[0].is_member && !edge_ch[1].is_member);

    // 7. Validation guards: untrusted workflow URL, upload_files empty / empty-bytes, access XOR.
    assert!(matches!(
        api.workflows_triggers_trip("https://evil.example/shortcuts/Ft1", &serde_json::json!({}))
            .await,
        Err(ApiError::UntrustedUrl(_))
    ));
    assert!(
        api.upload_files(&ch, None, None, &[])
            .await
            .expect("empty upload")
            .is_empty()
    );
    assert!(matches!(
        api.upload_files(
            &ch,
            None,
            None,
            &[UploadFile {
                filename: "empty.txt".into(),
                bytes: bytes::Bytes::new(),
            }],
        )
        .await,
        Err(ApiError::Slack(ref c)) if c == "empty_file"
    ));
    for (chs, us) in [
        (&[][..], &[][..]),
        (std::slice::from_ref(&ch), &[UserId::from("U1")][..]),
    ] {
        assert!(matches!(
            api.canvases_access_set("F1", CanvasAccessLevel::Read, chs, us)
                .await,
            Err(ApiError::Slack(ref c)) if c == "invalid_parameters"
        ));
    }

    // 8. files_favorites_list reverses order; files_recently_deleted filters empty id & defaults title.
    mount_post(
        &server,
        method::FILES_FAVORITES_LIST,
        serde_json::json!({ "ok": true, "file_ids": ["F1", "F2"] }),
    )
    .await;
    assert_eq!(
        api.files_favorites_list().await.expect("favs"),
        vec!["F2", "F1"]
    );
    mount_post(
        &server,
        method::FILES_RECENTLY_DELETED,
        serde_json::json!({ "ok": true, "files": [{ "id": "", "title": "Skip" }, { "id": "F9", "title": "" }] }),
    )
    .await;
    let del = api.files_recently_deleted().await.expect("deleted");
    assert_eq!(del.len(), 1);
    assert_eq!(
        (del[0].id.as_str(), del[0].title.as_str()),
        ("F9", "Untitled")
    );
}

#[tokio::test]
async fn fallbacks_draft_token_recovery_and_list_record_threads() {
    let (server, api) = mock_api().await;
    let ch = ChannelId::from("C1");
    let ts = Ts::from("1700000001.000100");

    // 1. Empty `last_updated_ts` on DraftHandle triggers `drafts.list` lookup and sends padded token.
    Mock::given(http_method("POST"))
        .and(path("/api/drafts.list"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "drafts": [{
                "id": "Dr1",
                "date_last_updated": 100,
                "destinations": [{ "channel_id": "C1" }],
                "blocks": [{ "elements": [{ "elements": [{ "text": "hello" }] }] }]
            }]
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(http_method("POST"))
        .and(path("/api/drafts.update"))
        .and(body_string_contains("client_last_updated_ts=100.0000000"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "draft": { "id": "Dr1", "last_updated_ts": "101.0000000" }
        })))
        .expect(1)
        .mount(&server)
        .await;
    let updated = api
        .drafts_update(
            &DraftHandle {
                id: "Dr1".into(),
                last_updated_ts: Some(String::new()),
            },
            &ch,
            "edited",
        )
        .await
        .expect("drafts_update with empty token fallback");
    assert_eq!(updated.last_updated_ts.as_deref(), Some("101.0000000"));

    // 2. chat.scheduleMessage -> drafts.create on not_allowed_token_type flips sticky fallback flag.
    mount_post(
        &server,
        method::CHAT_SCHEDULE_MESSAGE,
        serde_json::json!({ "ok": false, "error": "not_allowed_token_type" }),
    )
    .await;
    mount_post(
        &server,
        method::DRAFTS_CREATE,
        serde_json::json!({ "ok": true, "draft": { "id": "DrSched1", "date_scheduled": 1800000000 } }),
    )
    .await;
    let sched = api
        .chat_schedule_message(
            &ch,
            1_800_000_000,
            &MessageContent::plain("later"),
            Some(&ts),
        )
        .await
        .expect("schedule fallback");
    assert_eq!(sched.scheduled_message_id, "DrSched1");
    assert!(api.uses_drafts_schedule());

    // 3. lists_add_to_list falls back to `item.id` even when `record` is `{}` without an `id`.
    mount_post(
        &server,
        method::LISTS_ADD_TO_LIST,
        serde_json::json!({ "ok": true, "record": {}, "item": { "id": "RecFromItem" } }),
    )
    .await;
    assert_eq!(
        api.lists_add_to_list("F_L1", &ch, &ts)
            .await
            .expect("add_to_list item fallback"),
        "RecFromItem"
    );

    // 4. lists_get_threads_for_record falls back to conversations.replies on derived comment channel + synthetic ts.
    mount_post(
        &server,
        method::LISTS_GET_THREADS_FOR_RECORD,
        serde_json::json!({ "ok": false, "error": "unknown_method" }),
    )
    .await;
    let derived_ch = list_comment_channel_id("F_L1");
    Mock::given(http_method("POST"))
        .and(path("/api/conversations.replies"))
        .and(body_string_contains(format!(
            "channel={}",
            derived_ch.as_str()
        )))
        .and(body_string_contains("ts=F_L1-Rec1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "messages": [{ "ts": "1700000001.000100", "text": "comment" }]
        })))
        .expect(1)
        .mount(&server)
        .await;
    let msgs = api
        .lists_get_threads_for_record("F_L1", "Rec1")
        .await
        .expect("record threads fallback");
    assert_eq!(msgs.len(), 1);
    assert_eq!(msgs[0].text, "comment");

    // 5. canvases.create / canvases.delete / fetch_canvas_html fallbacks.
    mount_post(
        &server,
        method::CANVASES_CREATE,
        serde_json::json!({ "ok": false, "error": "not_allowed_token_type" }),
    )
    .await;
    mount_post(
        &server,
        method::FILES_CREATE_CANVAS,
        serde_json::json!({ "ok": true, "file_id": "F_CAN_FB" }),
    )
    .await;
    assert_eq!(
        api.canvases_create(Some("Title"), Some("# Hi"), Some(&ch))
            .await
            .expect("canvas create fallback")
            .canvas_id,
        "F_CAN_FB"
    );
    mount_post(
        &server,
        method::CANVASES_DELETE,
        serde_json::json!({ "ok": false, "error": "not_allowed_token_type" }),
    )
    .await;
    Mock::given(http_method("POST"))
        .and(path("/api/files.delete"))
        .and(body_string_contains("file=F_CAN_FB"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({ "ok": true })))
        .expect(1)
        .mount(&server)
        .await;
    api.canvases_delete("F_CAN_FB")
        .await
        .expect("canvas delete fallback");

    mount_post(
        &server,
        method::FILES_INFO,
        serde_json::json!({ "ok": true, "file": { "id": "F_FB", "title": "Fallback" } }),
    )
    .await;
    mount_post(
        &server,
        method::CANVASES_GET_CONTENT,
        serde_json::json!({ "ok": true, "content": "<p>From getContent</p>" }),
    )
    .await;
    let (title, html) = api
        .fetch_canvas_html("F_FB")
        .await
        .expect("getContent fallback");
    assert_eq!(
        (title.as_str(), html.as_str()),
        ("Fallback", "<p>From getContent</p>")
    );

    // 6. chat.attachmentAction sends service_id + JSON payload with string attachment_id.
    Mock::given(http_method("POST"))
        .and(path("/api/chat.attachmentAction"))
        .and(body_string_contains("service_id=B0OPS"))
        .and(body_string_contains("client_token="))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({ "ok": true })))
        .expect(1)
        .mount(&server)
        .await;
    api.chat_attachment_action(
        &BotId::from("B0OPS"),
        &AttachmentActionPayload {
            channel: ch.clone(),
            message_ts: Ts::from("1700000001.000100"),
            attachment_id: "1".into(),
            callback_id: "alert_65557".into(),
            is_ephemeral: false,
            action: serde_json::json!({
                "id": "2",
                "name": "close",
                "text": "Close",
                "type": "button",
                "value": "65557",
                "style": "primary",
            }),
        },
    )
    .await
    .expect("chat.attachmentAction");
    let reqs = server.received_requests().await.expect("requests");
    let att_req = reqs
        .iter()
        .find(|r| r.url.path() == "/api/chat.attachmentAction")
        .expect("chat.attachmentAction request");
    let form: std::collections::HashMap<String, String> =
        url::form_urlencoded::parse(&att_req.body)
            .into_owned()
            .collect();
    assert_eq!(form.get("service_id").map(String::as_str), Some("B0OPS"));
    let payload: serde_json::Value =
        serde_json::from_str(form.get("payload").expect("payload param")).expect("json payload");
    assert_eq!(payload["attachment_id"], "1");
    assert_eq!(payload["callback_id"], "alert_65557");
    assert_eq!(payload["channel_id"], "C1");
    assert_eq!(payload["message_ts"], "1700000001.000100");
    assert_eq!(payload["is_ephemeral"], false);
    assert_eq!(payload["prompt_app_install"], false);
    assert_eq!(payload["actions"][0]["name"], "close");
    assert_eq!(payload["actions"][0]["style"], "primary");
}

#[tokio::test]
async fn list_load_fallback_meta_pagination_threads_fallback_photo_mimes_and_dialog_errors() {
    use wiremock::matchers::{header_exists, method as http_method, path};

    let (server, api) = mock_api().await;

    // 1. slack_list_load merges fallback meta from `lists.records.list`'s `list` object and paginates.
    Mock::given(http_method("POST"))
        .and(path("/api/files.info"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "file": { "id": "F_LIST1", "title": "Sprint Board" }
        })))
        .mount(&server)
        .await;
    Mock::given(http_method("POST"))
        .and(path("/api/slackLists.items.list"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": false,
            "error": "unknown_method"
        })))
        .mount(&server)
        .await;
    Mock::given(http_method("POST"))
        .and(path("/api/lists.records.list"))
        .and(body_string_contains("cursor=page2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "records": [{ "id": "Rec2", "fields": [] }],
            "response_metadata": { "next_cursor": "" }
        })))
        .mount(&server)
        .await;
    Mock::given(http_method("POST"))
        .and(path("/api/lists.records.list"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "list": {
                "title": "Sprint Board Live",
                "permalink": "https://acme.slack.com/lists/T1/F_LIST1",
                "editable": true,
                "access": "write",
                "org_or_workspace_access": "read",
                "user": "U_OWN",
                "editors": ["U_ED1"],
                "channels": ["C_SHARE"],
                "list_metadata": {
                    "schema": [{ "id": "Col1", "key": "name", "name": "Task", "type": "text" }],
                    "description": "Q4 tasks"
                },
                "list_limits": {
                    "row_count": 2,
                    "row_count_limit": 5000,
                    "archived_row_count": 1,
                    "over_row_maximum": true
                }
            },
            "records": [{ "id": "Rec1", "fields": [] }],
            "response_metadata": { "next_cursor": "page2" }
        })))
        .mount(&server)
        .await;

    let (loaded, meta) = api
        .fetch_list_with_meta("F_LIST1")
        .await
        .expect("fetch_list_with_meta");
    assert_eq!(loaded.title, "Sprint Board Live");
    assert_eq!(loaded.description, "Q4 tasks");
    assert_eq!(loaded.rows.len(), 2);
    assert!(meta.editable);
    assert_eq!(
        meta.permalink.as_deref(),
        Some("https://acme.slack.com/lists/T1/F_LIST1")
    );
    assert_eq!(meta.owner_id.as_ref().map(|u| u.as_str()), Some("U_OWN"));
    assert_eq!(meta.row_count, Some(2));
    assert!(meta.over_row_maximum);

    // 2. lists_get_threads_for_record falls back to conversations.replies on synthetic file channel.
    Mock::given(http_method("POST"))
        .and(path("/api/lists.getThreadsForRecord"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": false,
            "error": "unknown_method"
        })))
        .mount(&server)
        .await;
    Mock::given(http_method("POST"))
        .and(path("/api/conversations.replies"))
        .and(body_string_contains("ts=F_LIST1-Rec1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "messages": [{ "ts": "1700000010.000100", "text": "Comment on Rec1" }]
        })))
        .mount(&server)
        .await;
    let replies = api
        .lists_get_threads_for_record("F_LIST1", "Rec1")
        .await
        .expect("threads fallback");
    assert_eq!(replies.len(), 1);
    assert_eq!(replies[0].text, "Comment on Rec1");

    // 3. users_set_photo picks image MIME type by filename extension.
    Mock::given(http_method("POST"))
        .and(path("/api/users.setPhoto"))
        .and(header_exists("content-type"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({ "ok": true })))
        .mount(&server)
        .await;
    for name in ["a.jpg", "b.gif", "c.webp", "d.png"] {
        api.users_set_photo(name, bytes::Bytes::from_static(b"img"))
            .await
            .unwrap_or_else(|e| panic!("users_set_photo({name}) failed: {e}"));
    }

    // 4. dialog_submit parses all Slack validation error shapes (array, map, messages map, fatal code).
    let cases = [
        (
            "errors array",
            serde_json::json!({
                "ok": false,
                "errors": [{ "name": "title", "error": "Too short" }]
            }),
            Some(("title", "Too short")),
        ),
        (
            "errors map",
            serde_json::json!({
                "ok": false,
                "errors": { "owner": "Required" }
            }),
            Some(("owner", "Required")),
        ),
        (
            "messages map",
            serde_json::json!({
                "ok": false,
                "messages": { "due": "Past date" },
                "error_message": "Fix fields"
            }),
            Some(("due", "Past date")),
        ),
        (
            "fatal slack error",
            serde_json::json!({
                "ok": false,
                "error": "trigger_expired"
            }),
            None,
        ),
    ];
    for (label, body, expected_field) in cases {
        let (s, c) = mock_api().await;
        Mock::given(http_method("POST"))
            .and(path("/api/dialog.submit"))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(&s)
            .await;
        let res = c.dialog_submit("D1", &serde_json::json!({})).await;
        match expected_field {
            Some((fname, fmsg)) => match res.expect(label) {
                DialogSubmitResponse::ValidationErrors { errors, .. } => {
                    assert!(
                        errors.iter().any(|e| e.name == fname && e.error == fmsg),
                        "{label}: missing ({fname}, {fmsg}) in {errors:?}"
                    );
                }
                other => panic!("{label}: expected ValidationErrors, got {other:?}"),
            },
            None => {
                let err = res.expect_err(label);
                assert!(
                    matches!(err, crate::ApiError::Slack(ref code) if code == "trigger_expired"),
                    "{label}: expected Slack(trigger_expired), got {err:?}"
                );
            }
        }
    }
}

/// The signed-in user's do-not-disturb read asks `dnd.info` with no `user`, so Slack reports
/// the caller (it works before the user is known), and returns Slack's snooze.
#[tokio::test]
async fn self_dnd_info_asks_for_the_caller_and_returns_the_snooze() {
    let (server, api) = mock_api().await;
    mount_post(
        &server,
        "dnd.info",
        serde_json::json!({
            "ok": true,
            "dnd_enabled": true,
            "snooze_enabled": true,
            "snooze_endtime": 1_900_000_000,
            "snooze_remaining": 600
        }),
    )
    .await;
    let status = api.self_dnd_info().await.expect("dnd.info");
    assert!(status.snooze_enabled);
    assert_eq!(status.snooze_remaining, Some(600));
    let requests = server.received_requests().await.expect("recorded requests");
    let body = String::from_utf8_lossy(&requests[0].body);
    assert!(
        !body.split('&').any(|param| param.starts_with("user=")),
        "no user, so Slack reports the caller: {body}"
    );
}
