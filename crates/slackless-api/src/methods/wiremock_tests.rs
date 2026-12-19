//! Behavior-bearing `wiremock` tests for `SlackApi` methods: pagination, cursor cycle stops,
//! endpoint fallbacks, request parameter invariants, and input validation.

use futures::future::LocalBoxFuture;
use futures::{FutureExt as _, TryFutureExt as _};
use serde_json::json;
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

/// The form fields of the last request `server` received, which must have posted `endpoint`.
async fn last_form(server: &MockServer, endpoint: &str) -> HashMap<String, String> {
    let requests = server.received_requests().await.expect("recorded requests");
    let last = requests.last().expect("a request was sent");
    assert_eq!(last.url.path(), format!("/api/{endpoint}"));
    url::form_urlencoded::parse(&last.body)
        .into_owned()
        .collect()
}

/// One row of a write table: the method the call must post, form fields that request must carry,
/// and the call itself.
type Write<'a> = (
    &'static str,
    &'static [(&'static str, &'static str)],
    LocalBoxFuture<'a, Result<()>>,
);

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
            &[Block::from(RichTextBlock::plain_text("edited"))],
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

/// Every write posts its own method with the fields naming its target, optional ones included
/// when given: a wrapper that skips the call or drops a field fails here.
#[tokio::test]
async fn writes_post_their_method_with_the_fields_naming_their_target() {
    const TS: &str = "1700000001.000100";
    const ENTRIES: &str = r#"[{"type":"at_user","key":"at_user-C1-1700000001.000100","feed_ts":"1700000002.000200"}]"#;
    let (server, api) = mock_api().await;
    Mock::given(http_method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "ok": true })))
        .mount(&server)
        .await;
    let (ch, dm, ts, team, bot, user) = (
        ChannelId::from("C1"),
        ChannelId::from("D1"),
        Ts::from(TS),
        TeamId::from("T1"),
        BotId::from("B1"),
        UserId::from("U2"),
    );
    let entries = [ActivityEntry {
        kind: "at_user".into(),
        key: "at_user-C1-1700000001.000100".into(),
        feed_ts: Ts::from("1700000002.000200"),
    }];
    let container = ActionContainer {
        channel: ch.clone(),
        message_ts: ts.clone(),
        attachment_id: None,
        is_ephemeral: false,
        view_id: None,
    };
    let action = json!({ "type": "button", "action_id": "approve", "block_id": "b1" });
    let edit = CanvasEditOp::InsertAtEnd {
        markdown: "- shipped".into(),
    };

    let writes: Vec<Write<'_>> = vec![
        (method::AUTH_REVOKE, &[], api.auth_revoke().boxed_local()),
        (
            method::CONVERSATIONS_ADD_TAB,
            &[("channel_id", "C1"), ("type", "canvas"), ("label", "Specs")],
            api.conversations_add_tab(&ch, "canvas", Some("Specs"))
                .boxed_local(),
        ),
        (
            method::CONVERSATIONS_REMOVE_TAB,
            &[("channel_id", "C1"), ("id", "Tb2")],
            api.conversations_remove_tab(&ch, "Tb2").boxed_local(),
        ),
        (
            method::CONVERSATIONS_MOVE_TAB,
            &[("channel_id", "C1"), ("id", "Tb2"), ("after", "Tb1")],
            api.conversations_move_tab(&ch, "Tb2", Some("Tb1"))
                .boxed_local(),
        ),
        (
            method::APPS_HOME_DISPATCH_OPEN_EVENT,
            &[("id", "D1"), ("type", "home")],
            api.apps_home_dispatch_open_event(&dm).boxed_local(),
        ),
        (
            method::CONVERSATIONS_LEAVE,
            &[("channel", "C1")],
            api.conversations_leave(&ch).boxed_local(),
        ),
        (
            method::CONVERSATIONS_MARK,
            &[("channel", "C1"), ("ts", TS)],
            api.conversations_mark(&ch, &ts).boxed_local(),
        ),
        (
            method::USERS_MARK_ALL_READ,
            &[],
            api.users_mark_all_read().boxed_local(),
        ),
        (
            method::CONVERSATIONS_ARCHIVE,
            &[("channel", "C1")],
            api.conversations_archive(&ch).boxed_local(),
        ),
        (
            method::CONVERSATIONS_UNARCHIVE,
            &[("channel", "C1")],
            api.conversations_unarchive(&ch).boxed_local(),
        ),
        (
            method::ADMIN_CONVERSATIONS_DELETE,
            &[("channel_id", "C1")],
            api.admin_conversations_delete(&ch).boxed_local(),
        ),
        (
            method::BOOKMARKS_ADD,
            &[
                ("channel_id", "C1"),
                ("link", "https://docs.test"),
                ("parent_id", "Bk0"),
            ],
            api.bookmarks_add_link_in_folder(&ch, "Docs", "https://docs.test", Some("Bk0"))
                .boxed_local(),
        ),
        (
            method::BOOKMARKS_REMOVE,
            &[("channel_id", "C1"), ("bookmark_id", "Bk1")],
            api.bookmarks_remove(&ch, "Bk1").boxed_local(),
        ),
        (
            method::ACTIVITY_MARK_READ,
            &[("entries", ENTRIES)],
            api.activity_mark_read(&entries).boxed_local(),
        ),
        (
            method::ACTIVITY_MARK_UNREAD,
            &[("entries", ENTRIES)],
            api.activity_mark_unread(&entries).boxed_local(),
        ),
        (
            method::ACTIVITY_ARCHIVE,
            &[("entries", ENTRIES)],
            api.activity_archive(&entries).boxed_local(),
        ),
        (
            method::SAVED_ADD,
            &[
                ("item_type", "message"),
                ("item_id", "C1"),
                ("ts", TS),
                ("date_due", "1700003600"),
            ],
            api.saved_add(&ch, &ts, Some(1_700_003_600)).boxed_local(),
        ),
        (
            method::SAVED_ADD,
            &[("item_type", "file"), ("item_id", "F1")],
            api.saved_add_file("F1", None).boxed_local(),
        ),
        (
            method::SAVED_UPDATE,
            &[
                ("item_id", "C1"),
                ("ts", TS),
                ("mark", "completed"),
                ("date_due", "0"),
            ],
            api.saved_update(&ch, &ts, Some(SavedMark::Completed), Some(None))
                .boxed_local(),
        ),
        (
            method::SAVED_DELETE,
            &[("item_id", "C1"), ("ts", TS)],
            api.saved_delete(&ch, &ts).boxed_local(),
        ),
        (
            method::SAVED_CLEAR_COMPLETED,
            &[],
            api.saved_clear_completed().boxed_local(),
        ),
        (
            method::PRESENCE_SET,
            &[("presence", "away")],
            api.presence_set(true).boxed_local(),
        ),
        (
            method::USERS_PREFS_SET,
            &[("name", "time24"), ("value", "true")],
            api.users_prefs_set("time24", "true").boxed_local(),
        ),
        (
            method::USERS_PREFS_SET_NOTIFICATIONS,
            &[
                ("global", "true"),
                ("name", "global_desktop"),
                ("value", "mentions"),
            ],
            api.users_prefs_set_global_notification("global_desktop", "mentions", true)
                .boxed_local(),
        ),
        (
            method::USERS_PREFS_SET_NOTIFICATIONS,
            &[
                ("global", "false"),
                ("channel_id", "C1"),
                ("name", "desktop"),
                ("value", "nothing"),
            ],
            api.users_prefs_set_notifications(&ch, "desktop", "nothing")
                .boxed_local(),
        ),
        (
            method::FILES_FAVORITES_ADD,
            &[("file_id", "F1"), ("collection_id", "Col1")],
            api.files_favorites_set("F1", Some("Col1"), true)
                .boxed_local(),
        ),
        (
            method::FILES_COLLECTIONS_DELETE,
            &[("collection", "Col1")],
            api.files_collections_delete("Col1").boxed_local(),
        ),
        (
            method::FILES_UNDELETE,
            &[("file_id", "F1")],
            api.files_undelete("F1").boxed_local(),
        ),
        (
            method::CANVASES_EDIT,
            &[("canvas_id", "F1")],
            api.canvases_edit("F1", &edit).boxed_local(),
        ),
        (
            method::FILES_REQUEST_PERMISSION,
            &[("file_id", "F1"), ("request_type", "upgrade")],
            api.files_request_permission("F1", "upgrade").boxed_local(),
        ),
        (
            method::ROOMS_NOTIFY_MEMBER,
            &[("channel_id", "C1"), ("user_id", "U2")],
            api.rooms_notify_member(&ch, &user).boxed_local(),
        ),
        (
            method::SCREENHERO_ROOMS_RENAME,
            &[("room", "R1"), ("room_name", "Standup")],
            api.rooms_rename("R1", "Standup").boxed_local(),
        ),
        (
            method::ROOMS_START_TRANSCRIPTION,
            &[("call_id", "R1")],
            api.rooms_start_transcription("R1").boxed_local(),
        ),
        (
            method::ROOMS_STOP_TRANSCRIPTION,
            &[("call_id", "R1")],
            api.rooms_stop_transcription("R1").boxed_local(),
        ),
        (
            method::ROOMS_INVITE_RESPONSE,
            &[
                ("channel_id", "D1"),
                ("room_id", "R1"),
                ("response", "decline"),
            ],
            api.rooms_invite_response(&dm, "R1", "decline")
                .boxed_local(),
        ),
        (
            method::HUDDLES_UPDATE,
            &[("huddle_id", "R1"), ("background_id", "bg2")],
            api.huddles_update_background("R1", "bg2").boxed_local(),
        ),
        (
            method::CHAT_COMMAND,
            &[("command", "/deploy"), ("channel", "C1"), ("team_id", "T1")],
            api.chat_command(&ch, "/deploy", "prod", None, &team)
                .boxed_local(),
        ),
        (
            method::BLOCKS_ACTIONS,
            &[
                ("service_id", "B1"),
                ("app_id", "A1"),
                ("service_team_id", "T1"),
            ],
            api.blocks_actions(&bot, "A1", &team, &action, &container)
                .boxed_local(),
        ),
        (
            method::CHAT_DELETE,
            &[("channel", "C1"), ("ts", TS)],
            api.chat_delete(&ch, &ts).boxed_local(),
        ),
    ];
    let count = writes.len();
    for (endpoint, fields, write) in writes {
        write.await.unwrap_or_else(|e| panic!("{endpoint}: {e}"));
        let form = last_form(&server, endpoint).await;
        for (key, value) in fields {
            assert_eq!(
                form.get(*key).map(String::as_str),
                Some(*value),
                "{endpoint} {key}"
            );
        }
    }
    let sent = server.received_requests().await.expect("requests").len();
    assert_eq!(sent, count, "one request per write");
}

/// Every read hands back Slack's answer, parsed (a wrapper that skips the call or drops the
/// answer returns an empty default, which fails here), and sends the optional fields it is given.
#[tokio::test]
async fn reads_return_slacks_answer_parsed() {
    let (server, api) = mock_api().await;
    let (ch, dm, ts, team, user) = (
        ChannelId::from("C1"),
        ChannelId::from("D1"),
        Ts::from("1700000001.000100"),
        TeamId::from("T1"),
        UserId::from("U1"),
    );

    // Channel changes answer with the channel they changed.
    let invitees = [UserId::from("U2")];
    let changes: Vec<(&str, LocalBoxFuture<'_, Result<Conversation>>)> = vec![
        (
            method::CONVERSATIONS_JOIN,
            api.conversations_join(&ch).boxed_local(),
        ),
        (
            method::CONVERSATIONS_SET_TOPIC,
            api.conversations_set_topic(&ch, "Ship it").boxed_local(),
        ),
        (
            method::CONVERSATIONS_SET_PURPOSE,
            api.conversations_set_purpose(&ch, "Releases").boxed_local(),
        ),
        (
            method::CONVERSATIONS_CREATE,
            api.conversations_create("eng", true).boxed_local(),
        ),
        (
            method::CONVERSATIONS_RENAME,
            api.conversations_rename(&ch, "eng").boxed_local(),
        ),
        (
            method::CONVERSATIONS_CONVERT_TO_PRIVATE,
            api.conversations_convert_to_private(&ch).boxed_local(),
        ),
        (
            method::CONVERSATIONS_INVITE,
            api.conversations_invite(&ch, &invitees).boxed_local(),
        ),
    ];
    for (endpoint, change) in changes {
        let answer = json!({ "ok": true, "channel": { "id": "C1", "name": "eng" } });
        mount_post(&server, endpoint, answer).await;
        let changed = change.await.unwrap_or_else(|e| panic!("{endpoint}: {e}"));
        assert_eq!(
            (changed.id.as_str(), changed.name.as_deref()),
            ("C1", Some("eng")),
            "{endpoint}"
        );
    }

    mount_post(
        &server,
        method::CLIENT_USER_BOOT,
        json!({
            "ok": true,
            "self": { "id": "U1", "name": "grace" },
            "team": { "id": "T1", "name": "Acme" },
            "channels": [{ "id": "C1", "name": "eng" }]
        }),
    )
    .await;
    let boot = api.client_user_boot().await.expect("client.userBoot");
    assert_eq!(boot.self_user.map(|me| me.id), Some(user.clone()));
    assert_eq!(boot.channels.len(), 1);

    mount_post(
        &server,
        method::TEAM_INFO,
        json!({ "ok": true, "team": { "id": "T2", "name": "PartnerCo" } }),
    )
    .await;
    let partner = api.team_info(&TeamId::from("T2")).await.expect("team.info");
    assert_eq!(partner.name, "PartnerCo");

    mount_post(
        &server,
        method::CONVERSATIONS_INFO,
        json!({ "ok": true, "app_home": { "home_tab_enabled": true }, "home_view": { "type": "home" } }),
    )
    .await;
    let home = api.conversations_app_home(&dm).await.expect("app home");
    assert!(home.home_tab_enabled);
    assert_eq!(home.home_view, Some(json!({ "type": "home" })));
    mount_post(
        &server,
        method::APPS_HOME_OPEN,
        json!({ "ok": true, "app_home": { "conversation_id": "D1" } }),
    )
    .await;
    let opened = api
        .apps_home_open("A1", "T1")
        .await
        .expect("apps.home.open");
    assert_eq!(opened, Some(dm.clone()));

    mount_post(
        &server,
        method::USERS_CONVERSATIONS,
        json!({ "ok": true, "channels": [{ "id": "C1" }, { "id": "C2" }] }),
    )
    .await;
    let joined = api
        .users_conversations_all(&ListOpts::default())
        .await
        .expect("users.conversations");
    let joined: Vec<&str> = joined.iter().map(|c| c.id.as_str()).collect();
    assert_eq!(joined, ["C1", "C2"]);
    mount_post(
        &server,
        method::CONVERSATIONS_MEMBERS,
        json!({ "ok": true, "members": ["U1", "U2"] }),
    )
    .await;
    let members = api.conversations_members_all(&ch).await.expect("members");
    assert_eq!(members, [user.clone(), UserId::from("U2")]);

    mount_post(
        &server,
        method::ACTIVITY_FEED,
        json!({
            "ok": true,
            "items": [{
                "is_unread": true,
                "feed_ts": "1700000002.000200",
                "key": "at_user-C1-1700000001.000100",
                "item": {
                    "type": "at_user",
                    "message": { "channel": "C1", "ts": "1700000001.000100", "author_user_id": "U2" }
                }
            }],
            "response_metadata": { "next_cursor": "older" }
        }),
    )
    .await;
    let feed = api
        .activity_feed(20, None, &ActivityFeedFilter::default())
        .await
        .expect("activity.feed");
    assert_eq!(feed.next_cursor.as_deref(), Some("older"));
    let rows: Vec<(ActivityKind, &str)> =
        feed.items.iter().map(|i| (i.kind, i.ts.as_str())).collect();
    assert_eq!(rows, [(ActivityKind::Mention, "1700000001.000100")]);

    let gifs = json!({
        "ok": true,
        "gifs": [{
            "id": "g1",
            "url": "https://giphy.com/gifs/g1",
            "media_formats": { "tinygif": { "url": "https://media.giphy.test/g1.gif" } }
        }]
    });
    mount_post(&server, method::GIF_FEATURED, gifs.clone()).await;
    mount_post(&server, method::GIF_SEARCH, gifs).await;
    for found in [
        api.gif_featured(24).await,
        api.gif_search("party", 24).await,
    ] {
        let ids: Vec<String> = found.expect("gifs").into_iter().map(|gif| gif.id).collect();
        assert_eq!(ids, ["g1"]);
    }

    mount_post(
        &server,
        method::CLIENT_APP_COMMANDS,
        json!({ "ok": true, "commands": [{ "name": "/deploy", "app": "A1", "app_name": "Deployer" }] }),
    )
    .await;
    let commands = api.client_app_commands().await.expect("client.appCommands");
    let names: Vec<&str> = commands.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, ["deploy"]);
    mount_post(
        &server,
        method::SEARCH_MODULES_MESSAGES,
        json!({
            "ok": true,
            "items": [{
                "channel": { "id": "C1", "name": "eng" },
                "messages": [{ "ts": "1700000001.000100", "text": "ship it" }]
            }],
            "pagination": { "total_count": 1, "page": 1, "page_count": 1 }
        }),
    )
    .await;
    let found = api
        .search_modules_messages("ship", SearchSort::Score, 1, false)
        .await
        .expect("search.modules.messages");
    let texts: Vec<&str> = found.hits.iter().map(|h| h.message.text.as_str()).collect();
    assert_eq!(texts, ["ship it"]);

    mount_post(
        &server,
        method::USERS_PROFILE_SET,
        json!({ "ok": true, "profile": { "status_text": "Lunch" } }),
    )
    .await;
    let update = ProfileUpdate {
        status_text: Some("Lunch".into()),
        ..Default::default()
    };
    let saved = api
        .users_profile_set(&update)
        .await
        .expect("users.profile.set");
    assert_eq!(saved.status_text.as_deref(), Some("Lunch"));
    mount_post(
        &server,
        method::USERS_PROFILE_GET,
        json!({ "ok": true, "profile": { "pronouns": "she/her" } }),
    )
    .await;
    let profile = api
        .users_profile_get(&user)
        .await
        .expect("users.profile.get");
    assert_eq!(profile.pronouns.as_deref(), Some("she/her"));
    mount_post(
        &server,
        method::USERS_INFO,
        json!({ "ok": true, "user": { "id": "U1", "name": "grace" } }),
    )
    .await;
    assert_eq!(
        api.users_info(&user).await.expect("users.info").name,
        "grace"
    );
    mount_post(
        &server,
        method::BOTS_INFO,
        json!({ "ok": true, "bot": { "id": "B1", "name": "deploybot" } }),
    )
    .await;
    let bot = api.bots_info(&BotId::from("B1")).await.expect("bots.info");
    assert_eq!(bot.name, "deploybot");
    mount_post(
        &server,
        method::CHAT_UPDATE,
        json!({ "ok": true, "channel": "C1", "ts": "1700000001.000100" }),
    )
    .await;
    let edited = api
        .chat_update(&ch, &ts, &MessageContent::plain("edited"))
        .await
        .expect("chat.update");
    assert_eq!(edited.ts, ts);

    let collections = json!({
        "ok": true,
        "collections": [{ "id": "Col1", "name": "Specs", "emoji": "memo", "files": [{ "id": "F1" }] }]
    });
    let specs = FileCollection {
        id: "Col1".into(),
        name: "Specs".into(),
        emoji: "memo".into(),
        file_ids: vec!["F1".into()],
    };
    mount_post(&server, method::FILES_COLLECTIONS_LIST, collections.clone()).await;
    let listed = api
        .files_collections_list()
        .await
        .expect("collections.list");
    assert_eq!(listed, std::slice::from_ref(&specs));
    mount_post(&server, method::FILES_COLLECTIONS_CREATE, collections).await;
    let created = api
        .files_collections_create("Specs", Some("memo"))
        .await
        .expect("collections.create");
    assert_eq!(created, [specs]);
    let form = last_form(&server, method::FILES_COLLECTIONS_CREATE).await;
    assert_eq!(form.get("emoji").map(String::as_str), Some("memo"));
    mount_post(
        &server,
        method::LISTS_CREATE,
        json!({ "ok": true, "list_id": "F_L9" }),
    )
    .await;
    let list = api
        .lists_create("Sprint", Some("Q4 work"), Some(&ch))
        .await
        .expect("lists.create");
    assert_eq!(list, "F_L9");
    let form = last_form(&server, method::LISTS_CREATE).await;
    assert_eq!(form.get("description").map(String::as_str), Some("Q4 work"));

    // A slash command sends its arguments as blocks and any app id; a bare one sends neither.
    mount_post(
        &server,
        method::CHAT_COMMAND,
        json!({ "ok": true, "response_type": "ephemeral", "text": "Deploying prod" }),
    )
    .await;
    let reply = api
        .chat_command_for_app(&ch, "/deploy", "prod", None, &team, Some("A1"))
        .await
        .expect("chat.command");
    assert_eq!(reply.response_type.as_deref(), Some("ephemeral"));
    let form = last_form(&server, method::CHAT_COMMAND).await;
    assert_eq!(form.get("app_id").map(String::as_str), Some("A1"));
    assert!(form["blocks"].contains(r#""text":"prod""#), "{form:?}");
    api.chat_command_with_token((&ch, None, &team), ("/remind", "", None), "web-1")
        .await
        .expect("bare command");
    let form = last_form(&server, method::CHAT_COMMAND).await;
    assert_eq!(form.get("client_token").map(String::as_str), Some("web-1"));
    assert!(
        !form.contains_key("blocks") && !form.contains_key("app_id"),
        "{form:?}"
    );
}

/// A fallback endpoint is tried only for the error codes it exists for: any other error comes back
/// as Slack sent it, after the one request (every endpoint here answers `internal_error`).
#[tokio::test]
async fn fallbacks_are_tried_only_for_their_trigger_codes() {
    let (server, api) = mock_api().await;
    Mock::given(http_method("POST"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({ "ok": false, "error": "internal_error" })),
        )
        .mount(&server)
        .await;
    let ch = ChannelId::from("C1");
    let later = MessageContent::plain("later");
    let calls: Vec<(&str, LocalBoxFuture<'_, Result<()>>)> = vec![
        (
            method::CHAT_SCHEDULE_MESSAGE,
            api.chat_schedule_message(&ch, 1_800_000_000, &later, None)
                .map_ok(|_| ())
                .boxed_local(),
        ),
        (
            method::CHAT_SCHEDULED_MESSAGES_LIST,
            api.chat_scheduled_messages_list(None)
                .map_ok(|_| ())
                .boxed_local(),
        ),
        (
            method::CHAT_DELETE_SCHEDULED_MESSAGE,
            api.chat_delete_scheduled_message(&ch, "Q1").boxed_local(),
        ),
        (
            method::CANVASES_CREATE,
            api.canvases_create(Some("Plan"), Some("# Plan"), None)
                .map_ok(|_| ())
                .boxed_local(),
        ),
        (
            method::CANVASES_DELETE,
            api.canvases_delete("F1").boxed_local(),
        ),
        (
            method::LISTS_RECORDS_CREATE,
            api.lists_records_create("F_L1", &[], None)
                .map_ok(|_| ())
                .boxed_local(),
        ),
        (
            method::LISTS_RECORDS_DELETE,
            api.lists_records_delete("F_L1", "Rec1").boxed_local(),
        ),
        (
            method::LISTS_GET_THREADS_FOR_RECORD,
            api.lists_get_threads_for_record("F_L1", "Rec1")
                .map_ok(|_| ())
                .boxed_local(),
        ),
        // Only a comment channel that was never created reads as "no comments".
        (
            method::CONVERSATIONS_HISTORY,
            api.canvas_comments_list("F1").map_ok(|_| ()).boxed_local(),
        ),
    ];
    for (sent, (endpoint, call)) in (1..).zip(calls) {
        let err = call.await.expect_err(endpoint);
        assert!(
            matches!(err, ApiError::Slack(ref code) if code == "internal_error"),
            "{endpoint}: {err:?}"
        );
        let requests = server.received_requests().await.expect("requests");
        assert_eq!(requests.len(), sent, "{endpoint} tried a fallback");
        assert_eq!(requests[sent - 1].url.path(), format!("/api/{endpoint}"));
    }
    assert!(!api.uses_drafts_schedule());
}

/// On `not_allowed_token_type`, scheduled messages move to the web client's drafts API for good,
/// and a `Dr`-prefixed id is a draft already. A scheduled draft keeps the time Slack settled on (the asked
/// time when Slack reports none) and carries the text as blocks.
#[tokio::test]
async fn scheduled_messages_move_to_drafts_on_not_allowed_token_type() {
    let ch = ChannelId::from("C1");
    let rejected = json!({ "ok": false, "error": "not_allowed_token_type" });
    let drafts = json!({
        "ok": true,
        "drafts": [{
            "id": "DrQ1",
            "date_scheduled": 1_800_000_060,
            "date_last_updated": 100,
            "destinations": [{ "channel_id": "C1" }]
        }]
    });

    let (server, api) = mock_api().await;
    mount_post(
        &server,
        method::CHAT_SCHEDULED_MESSAGES_LIST,
        rejected.clone(),
    )
    .await;
    mount_post(&server, method::DRAFTS_LIST, drafts.clone()).await;
    let pending = api
        .chat_scheduled_messages_list(None)
        .await
        .expect("listed from drafts");
    let ids: Vec<&str> = pending.iter().map(|m| m.id.as_str()).collect();
    assert_eq!(ids, ["DrQ1"]);
    assert!(api.uses_drafts_schedule());

    let (server, api) = mock_api().await;
    mount_post(
        &server,
        method::CHAT_DELETE_SCHEDULED_MESSAGE,
        rejected.clone(),
    )
    .await;
    mount_post(&server, method::DRAFTS_LIST, drafts.clone()).await;
    mount_post(&server, method::DRAFTS_DELETE, json!({ "ok": true })).await;
    api.chat_delete_scheduled_message(&ch, "Q1")
        .await
        .expect("deleted as a draft");
    let form = last_form(&server, method::DRAFTS_DELETE).await;
    assert_eq!(form.get("draft_id").map(String::as_str), Some("Q1"));
    assert!(api.uses_drafts_schedule());

    let (server, api) = mock_api().await;
    mount_post(&server, method::DRAFTS_LIST, drafts).await;
    mount_post(&server, method::DRAFTS_DELETE, json!({ "ok": true })).await;
    api.chat_delete_scheduled_message(&ch, "DrQ1")
        .await
        .expect("draft id");
    let requests = server.received_requests().await.expect("requests");
    let paths: Vec<&str> = requests.iter().map(|r| r.url.path()).collect();
    assert_eq!(paths, ["/api/drafts.list", "/api/drafts.delete"]);

    let (server, api) = mock_api().await;
    mount_post(&server, method::CHAT_SCHEDULE_MESSAGE, rejected).await;
    for (asked, settled) in [(1_800_000_000_u64, 1_800_000_060_u64), (1_900_000_000, 0)] {
        Mock::given(http_method("POST"))
            .and(path("/api/drafts.create"))
            .and(body_string_contains(format!("date_scheduled={asked}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                json!({ "ok": true, "draft": { "id": "DrNew", "date_scheduled": settled } }),
            ))
            .mount(&server)
            .await;
    }
    let later = MessageContent::plain("later");
    let scheduled = api
        .chat_schedule_message(&ch, 1_800_000_000, &later, None)
        .await
        .expect("scheduled as a draft");
    assert_eq!(
        (scheduled.scheduled_message_id.as_str(), scheduled.post_at),
        ("DrNew", 1_800_000_060)
    );
    let form = last_form(&server, method::DRAFTS_CREATE).await;
    assert!(form["blocks"].contains(r#""text":"later""#), "{form:?}");
    let unreported = api
        .chat_schedule_message(&ch, 1_900_000_000, &later, None)
        .await
        .expect("scheduled again");
    assert_eq!(unreported.post_at, 1_900_000_000);
}

/// Slack's huddle backgrounds parse with the fields the picker shows; an entry without an id
/// (which `huddles.update` could not take) is dropped.
#[tokio::test]
async fn huddle_backgrounds_list_slacks_themes() {
    let (server, api) = mock_api().await;
    let listed = json!({ "ok": true, "backgrounds": [
        { "id": "STAR_GAZING", "name": "Stargazing", "category_name": "Featured",
          "preview_url": "https://a.test/star-preview.jpg", "url": "https://a.test/star.jpg" },
        { "id": "GRADIENT_03", "name": "Midnight", "category_name": "Colors" },
        { "name": "no id" }
    ]});
    mount_post(&server, method::HUDDLES_LIST_BACKGROUNDS, listed).await;
    let backgrounds = api.huddles_list_backgrounds().await.expect("listed");
    let ids: Vec<&str> = backgrounds.iter().map(|b| b.id.as_str()).collect();
    assert_eq!(ids, ["STAR_GAZING", "GRADIENT_03"]);
    assert_eq!(
        (
            backgrounds[0].name.as_str(),
            backgrounds[0].category_name.as_str(),
            backgrounds[0].preview_url.as_str(),
            backgrounds[0].url.as_str()
        ),
        (
            "Stargazing",
            "Featured",
            "https://a.test/star-preview.jpg",
            "https://a.test/star.jpg"
        )
    );
}

/// Starring a conversation posts `stars.add` / `stars.remove` with just its `channel`, as
/// Slack's client does.
#[tokio::test]
async fn starring_a_conversation_posts_stars_add_and_remove_with_its_channel() {
    let (server, api) = mock_api().await;
    for endpoint in [method::STARS_ADD, method::STARS_REMOVE] {
        mount_post(&server, endpoint, json!({ "ok": true })).await;
    }
    let channel = ChannelId::from("C1");
    for (starred, endpoint) in [(true, method::STARS_ADD), (false, method::STARS_REMOVE)] {
        api.set_conversation_starred(&channel, starred)
            .await
            .expect("star");
        let form = last_form(&server, endpoint).await;
        assert_eq!(form.get("channel").map(String::as_str), Some("C1"));
        let mut fields: Vec<&str> = form.keys().map(String::as_str).collect();
        fields.sort_unstable();
        assert_eq!(
            fields,
            ["channel", "token"],
            "{endpoint} carries only the channel (and the session token)"
        );
    }
}

/// A write carries only what it was given: a scheduled draft keeps its blocks' formatting, a file
/// share sends its comment as blocks or else as non-blank text, and a canvas gets only the title
/// and body it was given, on the public API and on the web client's fallback.
#[tokio::test]
async fn writes_carry_only_the_optional_fields_they_were_given() {
    let ch = ChannelId::from("C1");
    let bold: Block = serde_json::from_value(json!({
        "type": "rich_text",
        "elements": [{ "type": "rich_text_section", "elements": [
            { "type": "text", "text": "later", "style": { "bold": true } }
        ]}]
    }))
    .expect("block");
    let formatted = MessageContent {
        text: "later".into(),
        blocks: vec![bold],
        ..MessageContent::plain("")
    };
    let text_only = |text: &str| MessageContent {
        text: text.into(),
        blocks: Vec::new(),
        ..MessageContent::plain("")
    };

    let (server, api) = mock_api().await;
    let rejected = json!({ "ok": false, "error": "not_allowed_token_type" });
    mount_post(&server, method::CHAT_SCHEDULE_MESSAGE, rejected.clone()).await;
    let draft = json!({ "ok": true, "draft": { "id": "DrB", "date_scheduled": 1_800_000_000 } });
    mount_post(&server, method::DRAFTS_CREATE, draft).await;
    api.chat_schedule_message(&ch, 1_800_000_000, &formatted, None)
        .await
        .expect("scheduled");
    let form = last_form(&server, method::DRAFTS_CREATE).await;
    assert!(form["blocks"].contains(r#""bold":true"#), "{form:?}");

    let (server, api) = mock_api().await;
    let shared = json!({ "ok": true, "files": [] });
    mount_post(&server, method::FILES_COMPLETE_UPLOAD_EXTERNAL, shared).await;
    let files = [("F1".to_owned(), "a.txt".to_owned())];
    for (content, blocks, comment) in [
        (formatted.clone(), true, None),
        (text_only("see attached"), false, Some("see attached")),
        (text_only("  "), false, None),
    ] {
        api.files_complete_upload_external(&files, &ch, None, Some(&content))
            .await
            .expect("shared");
        let form = last_form(&server, method::FILES_COMPLETE_UPLOAD_EXTERNAL).await;
        assert_eq!(form.contains_key("blocks"), blocks, "{form:?}");
        assert_eq!(
            form.get("initial_comment").map(String::as_str),
            comment,
            "{form:?}"
        );
    }

    for fallback in [false, true] {
        let (server, api) = mock_api().await;
        let created = json!({ "ok": true, "canvas_id": "F0CANVAS" });
        let (endpoint, body_key) = if fallback {
            mount_post(&server, method::CANVASES_CREATE, rejected.clone()).await;
            mount_post(&server, method::FILES_CREATE_CANVAS, created).await;
            (method::FILES_CREATE_CANVAS, "markdown")
        } else {
            mount_post(&server, method::CANVASES_CREATE, created).await;
            (method::CANVASES_CREATE, "document_content")
        };
        api.canvases_create(Some(""), Some(""), None)
            .await
            .expect("blank canvas");
        let form = last_form(&server, endpoint).await;
        assert!(
            !form.contains_key("title") && !form.contains_key(body_key),
            "{form:?}"
        );
        api.canvases_create(Some("Plan"), Some("# Plan"), None)
            .await
            .expect("canvas");
        let form = last_form(&server, endpoint).await;
        assert_eq!(
            form.get("title").map(String::as_str),
            Some("Plan"),
            "{form:?}"
        );
        assert!(form[body_key].contains("# Plan"), "{form:?}");
    }
}

/// An expired session always surfaces, while other failures of a best-effort lookup degrade: a
/// draft's token lookup, a canvas body without an export URL, a List record's fallback thread.
#[tokio::test]
async fn best_effort_lookups_degrade_on_errors_but_surface_an_expired_session() {
    let draft = DraftHandle {
        id: "Dr1".into(),
        last_updated_ts: None,
    };
    let (server, api) = mock_api().await;
    mount_post(
        &server,
        method::DRAFTS_LIST,
        json!({ "ok": false, "error": "internal_error" }),
    )
    .await;
    mount_post(&server, method::DRAFTS_DELETE, json!({ "ok": true })).await;
    api.drafts_delete(&draft)
        .await
        .expect("deleted without a token");
    let form = last_form(&server, method::DRAFTS_DELETE).await;
    assert!(!form.contains_key("client_last_updated_ts"), "{form:?}");

    let (server, api) = mock_api().await;
    mount_post(
        &server,
        method::DRAFTS_LIST,
        json!({ "ok": false, "error": "invalid_auth" }),
    )
    .await;
    let expired = api
        .drafts_delete(&draft)
        .await
        .expect_err("expired session");
    assert!(expired.is_auth_expired(), "{expired:?}");
    assert_eq!(server.received_requests().await.expect("requests").len(), 1);

    let (server, api) = mock_api().await;
    mount_post(
        &server,
        method::FILES_INFO,
        json!({ "ok": true, "file": { "id": "F1", "title": "Plan" } }),
    )
    .await;
    mount_post(
        &server,
        method::CANVASES_GET_CONTENT,
        json!({ "ok": false, "error": "invalid_auth" }),
    )
    .await;
    let expired = api
        .fetch_canvas_with_meta("F1")
        .await
        .expect_err("expired session");
    assert!(expired.is_auth_expired(), "{expired:?}");

    // A record's thread falls back to its comment channel, where a missing thread is no comments.
    let (server, api) = mock_api().await;
    mount_post(
        &server,
        method::LISTS_GET_THREADS_FOR_RECORD,
        json!({ "ok": false, "error": "unknown_method" }),
    )
    .await;
    for (record, error) in [("Rec1", "thread_not_found"), ("Rec2", "internal_error")] {
        Mock::given(http_method("POST"))
            .and(path("/api/conversations.replies"))
            .and(body_string_contains(format!("ts=F_L1-{record}")))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({ "ok": false, "error": error })),
            )
            .mount(&server)
            .await;
    }
    let none = api
        .lists_get_threads_for_record("F_L1", "Rec1")
        .await
        .expect("no thread yet");
    assert!(none.is_empty());
    let failed = api.lists_get_threads_for_record("F_L1", "Rec2").await;
    assert!(
        matches!(failed, Err(ApiError::Slack(ref code)) if code == "internal_error"),
        "{failed:?}"
    );
}

/// A List's own `files.info` title and flags stand; the records call's `list` object only fills
/// what `files.info` left out, such as a missing title.
#[tokio::test]
async fn list_meta_keeps_its_files_info_title_and_flags() {
    let (server, api) = mock_api().await;
    for (id, file) in [
        ("F_L2", json!({ "id": "F_L2", "title": "Roadmap" })),
        ("F_L3", json!({ "id": "F_L3" })),
    ] {
        Mock::given(http_method("POST"))
            .and(path("/api/files.info"))
            .and(body_string_contains(format!("file={id}")))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({ "ok": true, "file": file })),
            )
            .mount(&server)
            .await;
    }
    mount_post(
        &server,
        method::LISTS_RECORDS_LIST,
        json!({ "ok": true, "list": { "title": "Roadmap (live)" }, "records": [] }),
    )
    .await;

    let (data, meta) = api.fetch_list_with_meta("F_L2").await.expect("titled list");
    assert_eq!(
        (data.title.as_str(), meta.title.as_str()),
        ("Roadmap (live)", "Roadmap")
    );
    assert!(!meta.editable && !meta.over_row_maximum, "{meta:?}");
    let (_, untitled) = api
        .fetch_list_with_meta("F_L3")
        .await
        .expect("untitled list");
    assert_eq!(untitled.title, "Roadmap (live)");
}

/// `conversations.listConnectInvites` follows each new cursor and stops once Slack hands back the
/// cursor it was just asked with.
#[tokio::test]
async fn connect_invites_follow_new_cursors_until_one_repeats() {
    let (server, api) = mock_api().await;
    let page = |id: &str| {
        json!({
            "ok": true,
            "invites": [{ "invite": { "id": id } }],
            "response_metadata": { "next_cursor": "c2" }
        })
    };
    Mock::given(http_method("POST"))
        .and(path("/api/conversations.listConnectInvites"))
        .and(body_string_contains("cursor=c2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(page("I2")))
        .expect(1)
        .mount(&server)
        .await;
    mount_post(
        &server,
        method::CONVERSATIONS_LIST_CONNECT_INVITES,
        page("I1"),
    )
    .await;
    let invites = api
        .conversations_list_connect_invites(50)
        .await
        .expect("invites");
    let ids: Vec<&str> = invites.iter().map(|i| i.id.as_str()).collect();
    assert_eq!(ids, ["I1", "I2"]);
}

/// `drafts.create` and `drafts.update` serialize the structured `Block` slice they are given into
/// the `blocks` form field verbatim instead of flattening into a single plain-text run.
#[tokio::test]
async fn drafts_create_and_update_post_structured_rich_text_blocks() {
    use slackless_types::rich_text::{
        EmojiElement, RichTextContainer, RichTextElement, RichTextSection, TextElement, TextStyle,
        UserElement,
    };

    let (server, api) = mock_api().await;
    let ch = ChannelId::from("C1");

    mount_post(
        &server,
        method::DRAFTS_CREATE,
        json!({ "ok": true, "draft": { "id": "Dr01", "last_updated_ts": "100.0000000" } }),
    )
    .await;
    mount_post(
        &server,
        method::DRAFTS_UPDATE,
        json!({ "ok": true, "draft": { "id": "Dr01", "last_updated_ts": "101.0000000" } }),
    )
    .await;

    let create_blocks = vec![Block::from(RichTextBlock {
        block_id: None,
        elements: vec![RichTextContainer::Section(RichTextSection {
            elements: vec![
                RichTextElement::Text(TextElement {
                    text: "Hey ".into(),
                    style: None,
                }),
                RichTextElement::User(UserElement {
                    user_id: UserId::from("U1"),
                    style: None,
                }),
                RichTextElement::Text(TextElement {
                    text: " ".into(),
                    style: None,
                }),
                RichTextElement::Text(TextElement {
                    text: "ship it".into(),
                    style: Some(TextStyle {
                        bold: true,
                        ..TextStyle::default()
                    }),
                }),
                RichTextElement::Text(TextElement {
                    text: " ".into(),
                    style: None,
                }),
                RichTextElement::Emoji(EmojiElement {
                    name: "rocket".into(),
                    unicode: None,
                    skin_tone: None,
                    style: None,
                }),
            ],
        })],
    })];

    let handle = api
        .drafts_create(&ch, &create_blocks)
        .await
        .expect("drafts_create")
        .expect("draft handle");

    let create_form = last_form(&server, method::DRAFTS_CREATE).await;
    let posted_create: Vec<Block> =
        serde_json::from_str(&create_form["blocks"]).expect("parse posted create blocks");
    assert_eq!(posted_create, create_blocks);
    let create_raw: Value =
        serde_json::from_str(&create_form["blocks"]).expect("parse create blocks JSON");
    let create_elems = create_raw[0]["elements"][0]["elements"]
        .as_array()
        .expect("section elements");
    assert!(
        create_elems
            .iter()
            .any(|el| el["type"] == "user" && el["user_id"] == "U1"),
        "expected user mention element: {create_raw}"
    );
    assert!(
        create_elems
            .iter()
            .any(|el| el["type"] == "emoji" && el["name"] == "rocket"),
        "expected emoji element: {create_raw}"
    );
    assert!(
        create_elems.iter().any(|el| {
            el["type"] == "text" && el["text"] == "ship it" && el["style"]["bold"] == true
        }),
        "expected bold text element: {create_raw}"
    );

    let update_blocks = vec![Block::from(RichTextBlock {
        block_id: None,
        elements: vec![RichTextContainer::Section(RichTextSection {
            elements: vec![
                RichTextElement::User(UserElement {
                    user_id: UserId::from("U2"),
                    style: None,
                }),
                RichTextElement::Text(TextElement {
                    text: " ".into(),
                    style: None,
                }),
                RichTextElement::Text(TextElement {
                    text: "updated".into(),
                    style: Some(TextStyle {
                        underline: true,
                        ..TextStyle::default()
                    }),
                }),
                RichTextElement::Emoji(EmojiElement {
                    name: "tada".into(),
                    unicode: None,
                    skin_tone: None,
                    style: None,
                }),
            ],
        })],
    })];

    let updated = api
        .drafts_update(&handle, &ch, &update_blocks)
        .await
        .expect("drafts_update");
    assert_eq!(updated.last_updated_ts.as_deref(), Some("101.0000000"));

    let update_form = last_form(&server, method::DRAFTS_UPDATE).await;
    assert_eq!(update_form["draft_id"], "Dr01");
    assert_eq!(update_form["client_last_updated_ts"], "100.0000000");
    let posted_update: Vec<Block> =
        serde_json::from_str(&update_form["blocks"]).expect("parse posted update blocks");
    assert_eq!(posted_update, update_blocks);
    let update_raw: Value =
        serde_json::from_str(&update_form["blocks"]).expect("parse update blocks JSON");
    let update_elems = update_raw[0]["elements"][0]["elements"]
        .as_array()
        .expect("section elements");
    assert!(
        update_elems
            .iter()
            .any(|el| el["type"] == "user" && el["user_id"] == "U2"),
        "expected user mention element on update: {update_raw}"
    );
    assert!(
        update_elems.iter().any(|el| {
            el["type"] == "text" && el["text"] == "updated" && el["style"]["underline"] == true
        }),
        "expected underlined text element on update: {update_raw}"
    );
    assert!(
        update_elems
            .iter()
            .any(|el| el["type"] == "emoji" && el["name"] == "tada"),
        "expected emoji element on update: {update_raw}"
    );
}

#[tokio::test]
async fn activity_feed_sends_cursor_and_returns_next_cursor() {
    struct Case {
        name: &'static str,
        req_cursor: Option<&'static str>,
        expected_form_cursor: Option<&'static str>,
        item_ts: &'static str,
        resp_next_cursor: Option<&'static str>,
    }
    let cases = [
        Case {
            name: "page one omits cursor and returns next_cursor",
            req_cursor: None,
            expected_form_cursor: None,
            item_ts: "1700000003.000100",
            resp_next_cursor: Some("cursor_p2"),
        },
        Case {
            name: "empty cursor is omitted like page one",
            req_cursor: Some(""),
            expected_form_cursor: None,
            item_ts: "1700000003.000100",
            resp_next_cursor: Some("cursor_p2"),
        },
        Case {
            name: "continuation sends cursor and returns next_cursor",
            req_cursor: Some("cursor_p2"),
            expected_form_cursor: Some("cursor_p2"),
            item_ts: "1700000002.000100",
            resp_next_cursor: Some("cursor_p3"),
        },
        Case {
            name: "last page sends cursor and returns None on empty next_cursor",
            req_cursor: Some("cursor_p3"),
            expected_form_cursor: Some("cursor_p3"),
            item_ts: "1700000001.000100",
            resp_next_cursor: None,
        },
    ];

    for case in &cases {
        let (server, api) = mock_api().await;
        mount_post(
            &server,
            method::ACTIVITY_FEED,
            json!({
                "ok": true,
                "items": [{
                    "is_unread": false,
                    "feed_ts": case.item_ts,
                    "key": format!("at_user-C1-{}", case.item_ts),
                    "item": {
                        "type": "at_user",
                        "message": { "channel": "C1", "ts": case.item_ts, "author_user_id": "U2" }
                    }
                }],
                "response_metadata": { "next_cursor": case.resp_next_cursor.unwrap_or("") }
            }),
        )
        .await;

        let feed = api
            .activity_feed(
                50,
                case.req_cursor.map(str::to_owned),
                &ActivityFeedFilter::default(),
            )
            .await
            .expect("activity.feed");
        let form = last_form(&server, method::ACTIVITY_FEED).await;
        assert_eq!(
            form.get("cursor").map(String::as_str),
            case.expected_form_cursor,
            "case: {}",
            case.name
        );
        assert_eq!(form.get("limit").map(String::as_str), Some("50"));
        assert_eq!(
            feed.next_cursor.as_deref(),
            case.resp_next_cursor,
            "case: {}",
            case.name
        );
        assert_eq!(feed.items.len(), 1, "case: {}", case.name);
        assert_eq!(
            feed.items[0].ts.as_str(),
            case.item_ts,
            "case: {}",
            case.name
        );
    }
}

#[tokio::test]
async fn activity_feed_sends_filter_params_only_when_non_default() {
    struct Case {
        name: &'static str,
        filter: ActivityFeedFilter,
        expected_archive_only: Option<&'static str>,
        expected_channel_ids: Option<&'static str>,
        expected_section_ids: Option<&'static str>,
    }
    let cases = [
        Case {
            name: "default filter omits all filter params",
            filter: ActivityFeedFilter::default(),
            expected_archive_only: None,
            expected_channel_ids: None,
            expected_section_ids: None,
        },
        Case {
            name: "archive_only sends archive_only=true",
            filter: ActivityFeedFilter {
                archive_only: true,
                ..ActivityFeedFilter::default()
            },
            expected_archive_only: Some("true"),
            expected_channel_ids: None,
            expected_section_ids: None,
        },
        Case {
            name: "channel_ids sends comma-joined non-empty ids",
            filter: ActivityFeedFilter {
                channel_ids: vec![
                    ChannelId::from("C001"),
                    ChannelId::from(""),
                    ChannelId::from("C002"),
                ],
                ..ActivityFeedFilter::default()
            },
            expected_archive_only: None,
            expected_channel_ids: Some("C001,C002"),
            expected_section_ids: None,
        },
        Case {
            name: "channel_section_ids sends comma-joined non-empty section ids",
            filter: ActivityFeedFilter {
                channel_section_ids: vec!["L001".to_owned(), String::new(), "L002".to_owned()],
                ..ActivityFeedFilter::default()
            },
            expected_archive_only: None,
            expected_channel_ids: None,
            expected_section_ids: Some("L001,L002"),
        },
        Case {
            name: "combined archive_only, channel_ids, and channel_section_ids",
            filter: ActivityFeedFilter {
                archive_only: true,
                channel_ids: vec![ChannelId::from("C123")],
                channel_section_ids: vec!["L456".to_owned()],
            },
            expected_archive_only: Some("true"),
            expected_channel_ids: Some("C123"),
            expected_section_ids: Some("L456"),
        },
    ];

    for case in &cases {
        let (server, api) = mock_api().await;
        mount_post(
            &server,
            method::ACTIVITY_FEED,
            json!({
                "ok": true,
                "items": [],
                "response_metadata": { "next_cursor": "" }
            }),
        )
        .await;

        let feed = api
            .activity_feed(50, None, &case.filter)
            .await
            .expect("activity.feed");
        assert!(feed.items.is_empty(), "case: {}", case.name);
        let form = last_form(&server, method::ACTIVITY_FEED).await;
        assert_eq!(
            form.get("archive_only").map(String::as_str),
            case.expected_archive_only,
            "archive_only case: {}",
            case.name
        );
        assert_eq!(
            form.get("channel_ids").map(String::as_str),
            case.expected_channel_ids,
            "channel_ids case: {}",
            case.name
        );
        assert_eq!(
            form.get("channel_section_ids").map(String::as_str),
            case.expected_section_ids,
            "channel_section_ids case: {}",
            case.name
        );
    }
}

#[tokio::test]
async fn chat_update_and_post_message_backfill_missing_inner_ts_and_channel() {
    let (server, api) = mock_api().await;
    mount_post(
        &server,
        method::CHAT_UPDATE,
        json!({
            "ok": true,
            "channel": "C1",
            "ts": "1700000001.000100",
            "message": { "text": "edited", "user": "U1" }
        }),
    )
    .await;
    mount_post(
        &server,
        method::CHAT_POST_MESSAGE,
        json!({
            "ok": true,
            "channel": "C2",
            "ts": "1700000002.000200",
            "message": { "text": "posted", "user": "U2" }
        }),
    )
    .await;

    let updated = api
        .chat_update(
            &ChannelId::from("C1"),
            &Ts::from("1700000001.000100"),
            &MessageContent::plain("edited"),
        )
        .await
        .expect("chat_update");
    let msg = updated
        .message
        .expect("chat_update must preserve inner message without ts");
    assert_eq!(msg.ts, Ts::from("1700000001.000100"));
    assert_eq!(msg.channel, Some(ChannelId::from("C1")));
    assert_eq!(msg.text, "edited");
    assert_eq!(msg.user, Some(UserId::from("U1")));

    let posted = api
        .chat_post_message_with_client_msg_id(
            &ChannelId::from("C2"),
            &MessageContent::plain("posted"),
            None,
            false,
            Some("cmid-1"),
        )
        .await
        .expect("chat_post_message_with_client_msg_id");
    assert_eq!(posted.client_msg_id.as_deref(), Some("cmid-1"));
    let msg = posted
        .message
        .expect("chat_post_message must preserve inner message without ts");
    assert_eq!(msg.ts, Ts::from("1700000002.000200"));
    assert_eq!(msg.channel, Some(ChannelId::from("C2")));
    assert_eq!(msg.text, "posted");
    assert_eq!(msg.user, Some(UserId::from("U2")));
}

#[tokio::test]
async fn drafts_update_in_thread_includes_thread_ts_in_destination() {
    let (server, api) = mock_api().await;
    mount_post(
        &server,
        method::DRAFTS_UPDATE,
        json!({
            "ok": true,
            "draft": { "id": "Dr01", "last_updated_ts": "101.0000000" }
        }),
    )
    .await;

    let handle = DraftHandle {
        id: "Dr01".to_owned(),
        last_updated_ts: Some("100.0000000".to_owned()),
    };
    let ch = ChannelId::from("C1");
    let blocks = vec![Block::from(RichTextBlock::plain_text("reply draft"))];

    api.drafts_update_in_thread(&handle, &ch, Some(&Ts::from("1700000001.000100")), &blocks)
        .await
        .expect("drafts_update_in_thread");
    let form = last_form(&server, method::DRAFTS_UPDATE).await;
    let destinations: Value =
        serde_json::from_str(&form["destinations"]).expect("parse destinations JSON");
    assert_eq!(destinations[0]["channel_id"], "C1");
    assert_eq!(destinations[0]["thread_ts"], "1700000001.000100");

    api.drafts_update(&handle, &ch, &blocks)
        .await
        .expect("drafts_update");
    let form = last_form(&server, method::DRAFTS_UPDATE).await;
    let destinations: Value =
        serde_json::from_str(&form["destinations"]).expect("parse destinations JSON");
    assert_eq!(destinations[0]["channel_id"], "C1");
    assert!(destinations[0].get("thread_ts").is_none());
}

#[tokio::test]
async fn files_list_populates_next_cursor_from_paging_when_more_pages_exist() {
    let ch = ChannelId::from("C1");

    // 1. Page 1 of 3 with no cursor -> next_cursor becomes Some("2").
    {
        let (server, api) = mock_api().await;
        mount_post(
            &server,
            method::FILES_LIST,
            json!({
                "ok": true,
                "files": [{ "id": "F1", "name": "a.txt" }],
                "paging": { "count": 1, "total": 3, "page": 1, "pages": 3 }
            }),
        )
        .await;
        let page = api
            .files_list(&FilesFilter::channel(ch.clone()), 1, 1)
            .await
            .expect("files_list page 1/3");
        assert_eq!(page.items.len(), 1);
        assert_eq!(page.next_cursor.as_deref(), Some("2"));
    }

    // 2. Last page (3 of 3) -> next_cursor is None.
    {
        let (server, api) = mock_api().await;
        mount_post(
            &server,
            method::FILES_LIST,
            json!({
                "ok": true,
                "files": [{ "id": "F3", "name": "c.txt" }],
                "paging": { "count": 1, "total": 3, "page": 3, "pages": 3 }
            }),
        )
        .await;
        let page = api
            .files_list(&FilesFilter::channel(ch.clone()), 1, 3)
            .await
            .expect("files_list page 3/3");
        assert_eq!(page.next_cursor, None);
    }

    // 3. Explicit response_metadata.next_cursor takes precedence over paging.
    {
        let (server, api) = mock_api().await;
        mount_post(
            &server,
            method::FILES_LIST,
            json!({
                "ok": true,
                "files": [],
                "paging": { "page": 1, "pages": 3 },
                "response_metadata": { "next_cursor": "cursor-xyz" }
            }),
        )
        .await;
        let page = api
            .files_list(&FilesFilter::channel(ch.clone()), 1, 1)
            .await
            .expect("files_list with cursor");
        assert_eq!(page.next_cursor.as_deref(), Some("cursor-xyz"));
    }

    // 4. Null paging and malformed page=0 paging are tolerated and leave next_cursor None.
    {
        let (server, api) = mock_api().await;
        mount_post(
            &server,
            method::FILES_LIST,
            json!({
                "ok": true,
                "files": [],
                "paging": null
            }),
        )
        .await;
        let page = api
            .files_list(&FilesFilter::channel(ch.clone()), 1, 1)
            .await
            .expect("files_list with null paging");
        assert_eq!(page.next_cursor, None);
    }
    {
        let (server, api) = mock_api().await;
        mount_post(
            &server,
            method::FILES_LIST,
            json!({
                "ok": true,
                "files": [],
                "paging": { "page": 0, "pages": 3 }
            }),
        )
        .await;
        let page = api
            .files_list(&FilesFilter::channel(ch), 1, 1)
            .await
            .expect("files_list with page=0 paging");
        assert_eq!(page.next_cursor, None);
    }
}
