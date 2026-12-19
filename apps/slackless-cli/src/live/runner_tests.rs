//! In-process `wiremock` & temp-SQLite tests for CLI live runners (`write.rs`, `live/*`)
//! and local archive command payloads (`commands/{browse,maintenance,messages}.rs`).

use std::process::ExitCode;

use slackless_core::auth::Session;
use slackless_core::store::{IntegrityMode, SearchQuery, SearchSort, Store};
use slackless_core::types::{ChannelId, Conversation, Message, TeamId, Ts, User, UserId};
use wiremock::matchers::{body_string_contains, method as http_method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use crate::archive::Archive;
use crate::cli::ExportFormat;
use crate::commands::browse::{revisions_payload, threads_payload, users_payload};
use crate::commands::maintenance::{archive_check_report, build_stats_report, vacuum_store_report};
use crate::commands::messages::{
    SearchAllOpts, SearchCmdOpts, cmd_search_all_in_archives, cmd_search_in_archive,
    search_document,
};
use crate::write::{
    run_delete, run_edit, run_mark_read, run_pin, run_pins, run_react, run_reply, run_schedule,
    run_scheduled, run_send, run_unreact, run_unschedule, run_upload,
};
use crate::{CanvasAccessArg, Ctx, ListReadFormat};

use super::tests::TempDir;
use super::*;

async fn mock_ctx(json: bool) -> (MockServer, Ctx) {
    let server = MockServer::start().await;
    // Team ID intentionally does not match any user archive on disk so `Archive::open` is read-only None.
    let session = Session::new(
        server.uri(),
        "T0CLITESTMOCK",
        "xoxc-test",
        "xoxd-test",
        "U0TEST",
    );
    let ctx = Ctx::with_sessions(json, None, vec![session]);
    (server, ctx)
}

#[tokio::test]
async fn write_runners_verify_guards_params_and_endpoints() {
    let (server, ctx) = mock_ctx(true).await;
    let empty_ctx = Ctx::with_sessions(true, None, Vec::new());

    // Pre-flight guards: not-signed-in, blank text, secret detection, empty upload, bad schedule
    // MUST fail locally without sending any HTTP request.
    assert_eq!(
        run_send(&empty_ctx, None, "C1", "hello".into(), false)
            .await
            .expect("send no session"),
        ExitCode::FAILURE
    );
    assert_eq!(
        run_send(&ctx, None, "C1", "   ".into(), false)
            .await
            .expect("blank send"),
        ExitCode::FAILURE
    );
    let secret = format!("key {}{}", "ghp_", "abcdefghijklmnopqrstuvwxyz1234567890");
    assert_eq!(
        run_send(&ctx, None, "C1", secret.clone(), false)
            .await
            .expect("secret blocked"),
        ExitCode::FAILURE
    );
    assert_eq!(
        run_upload(&ctx, None, "C1", &[], None, None, false)
            .await
            .expect("empty upload"),
        ExitCode::FAILURE
    );
    assert_eq!(
        run_mark_read(&ctx, None, "C1", None)
            .await
            .expect("mark-read missing ts"),
        ExitCode::FAILURE
    );
    assert_eq!(
        run_schedule(&ctx, None, "C1", "later".into(), "bad-time", None, false)
            .await
            .expect("bad schedule"),
        ExitCode::FAILURE
    );
    assert!(
        server
            .received_requests()
            .await
            .expect("requests")
            .is_empty(),
        "local validation guards must not issue HTTP calls"
    );

    // Mount REST endpoints with parameter matchers & exact call counts (no `message` field on
    // post/update so `record_echo` does not touch disk).
    Mock::given(http_method("POST"))
        .and(path("/api/chat.postMessage"))
        .and(body_string_contains("channel=C1"))
        .and(body_string_contains("thread_ts=1700000001.000100"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true, "channel": "C1", "ts": "1700000002.000100"
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(http_method("POST"))
        .and(path("/api/chat.postMessage"))
        .and(body_string_contains("channel=C1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true, "channel": "C1", "ts": "1700000001.000100"
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(http_method("POST"))
        .and(path("/api/chat.update"))
        .and(body_string_contains("ts=1700000001.000100"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true, "channel": "C1", "ts": "1700000001.000100"
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(http_method("POST"))
        .and(path("/api/chat.delete"))
        .and(body_string_contains("ts=1700000001.000100"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({ "ok": true })))
        .expect(1)
        .mount(&server)
        .await;
    for ep in ["reactions.add", "reactions.remove"] {
        Mock::given(http_method("POST"))
            .and(path(format!("/api/{ep}")))
            .and(body_string_contains("name=tada"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({ "ok": true })),
            )
            .expect(1)
            .mount(&server)
            .await;
    }
    Mock::given(http_method("POST"))
        .and(path("/api/conversations.mark"))
        .and(body_string_contains("ts=1700000001.000100"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({ "ok": true })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(http_method("POST"))
        .and(path("/api/pins.list"))
        .and(body_string_contains("channel=C1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "items": [{ "type": "message", "channel": "C1", "message": { "ts": "1700000001.000100", "text": "pinned" } }]
        })))
        .expect(1)
        .mount(&server)
        .await;
    for ep in ["pins.add", "pins.remove"] {
        Mock::given(http_method("POST"))
            .and(path(format!("/api/{ep}")))
            .and(body_string_contains("timestamp=1700000001.000100"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({ "ok": true })),
            )
            .expect(1)
            .mount(&server)
            .await;
    }
    Mock::given(http_method("POST"))
        .and(path("/api/chat.scheduleMessage"))
        .and(body_string_contains("post_at="))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true, "channel": "C1", "scheduled_message_id": "Q1", "post_at": 1999999999
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(http_method("POST"))
        .and(path("/api/chat.scheduledMessages.list"))
        .and(body_string_contains("channel=C1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "scheduled_messages": [{ "id": "Q1", "channel_id": "C1", "post_at": 1999999999, "date_created": 1700000000, "text": "hi" }]
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(http_method("POST"))
        .and(path("/api/chat.deleteScheduledMessage"))
        .and(body_string_contains("scheduled_message_id=Q1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({ "ok": true })))
        .expect(1)
        .mount(&server)
        .await;

    assert_eq!(
        run_send(&ctx, None, "C1", secret, true)
            .await
            .expect("send override"),
        ExitCode::SUCCESS
    );
    assert_eq!(
        run_reply(&ctx, None, "C1", "1700000001.000100", "ack".into(), false)
            .await
            .expect("reply"),
        ExitCode::SUCCESS
    );
    assert_eq!(
        run_react(&ctx, None, "C1", "1700000001.000100", ":tada:")
            .await
            .expect("react"),
        ExitCode::SUCCESS
    );
    assert_eq!(
        run_unreact(&ctx, None, "C1", "1700000001.000100", ":tada:")
            .await
            .expect("unreact"),
        ExitCode::SUCCESS
    );
    assert_eq!(
        run_edit(
            &ctx,
            None,
            "C1",
            "1700000001.000100",
            "updated".into(),
            false
        )
        .await
        .expect("edit"),
        ExitCode::SUCCESS
    );
    assert_eq!(
        run_delete(&ctx, None, "C1", "1700000001.000100")
            .await
            .expect("delete"),
        ExitCode::SUCCESS
    );
    assert_eq!(
        run_mark_read(&ctx, None, "C1", Some("1700000001.000100"))
            .await
            .expect("mark-read"),
        ExitCode::SUCCESS
    );
    assert_eq!(
        run_pins(&ctx, None, "C1").await.expect("pins"),
        ExitCode::SUCCESS
    );
    assert_eq!(
        run_pin(&ctx, None, "C1", "1700000001.000100", false)
            .await
            .expect("pin"),
        ExitCode::SUCCESS
    );
    assert_eq!(
        run_pin(&ctx, None, "C1", "1700000001.000100", true)
            .await
            .expect("unpin"),
        ExitCode::SUCCESS
    );
    assert_eq!(
        run_schedule(&ctx, None, "C1", "later".into(), "+15m", None, false)
            .await
            .expect("schedule"),
        ExitCode::SUCCESS
    );
    assert_eq!(
        run_scheduled(&ctx, None, Some("C1"))
            .await
            .expect("scheduled"),
        ExitCode::SUCCESS
    );
    assert_eq!(
        run_unschedule(&ctx, None, "C1", "Q1")
            .await
            .expect("unschedule"),
        ExitCode::SUCCESS
    );

    // Upload reads file bytes from disk and runs the 3-step external upload flow.
    let tmp = TempDir::new("upload");
    let file_path = tmp.path().join("note.txt");
    std::fs::write(&file_path, b"hello upload").expect("write upload file");
    let slot_url = format!("{}/upload/1", server.uri());
    Mock::given(http_method("POST"))
        .and(path("/api/files.getUploadURLExternal"))
        .and(body_string_contains("filename=note.txt"))
        .and(body_string_contains("length=12"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true, "upload_url": slot_url, "file_id": "F_UP"
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(http_method("POST"))
        .and(path("/upload/1"))
        .respond_with(ResponseTemplate::new(200).set_body_string("OK"))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(http_method("POST"))
        .and(path("/api/files.completeUploadExternal"))
        .and(body_string_contains("channel_id=C1"))
        .and(body_string_contains("thread_ts=1700000001.000100"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true, "files": [{ "id": "F_UP", "name": "note.txt" }]
        })))
        .expect(1)
        .mount(&server)
        .await;
    assert_eq!(
        run_upload(
            &ctx,
            None,
            "C1",
            &[file_path],
            Some("attached".into()),
            Some("1700000001.000100"),
            false,
        )
        .await
        .expect("upload"),
        ExitCode::SUCCESS
    );
}

#[tokio::test]
async fn live_runners_verify_params_and_file_download() {
    let (server, ctx) = mock_ctx(true).await;
    let human_ctx = Ctx::with_sessions(
        false,
        None,
        vec![Session::new(
            server.uri(),
            "T0CLITESTMOCK",
            "xoxc-test",
            "xoxd-test",
            "U0TEST",
        )],
    );

    Mock::given(http_method("POST"))
        .and(path("/api/files.info"))
        .and(body_string_contains("file=F_DOC1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "file": {
                "id": "F_DOC1",
                "title": "Tracker",
                "url_private": format!("{}/files/doc.html", server.uri()),
                "url_private_download": format!("{}/files/raw.txt", server.uri()),
                "name": "raw.txt",
                "list_metadata": {
                    "schema": [{ "id": "Col1", "key": "name", "name": "Task", "type": "text", "is_primary_column": true }]
                }
            }
        })))
        .mount(&server)
        .await;
    Mock::given(http_method("GET"))
        .and(path("/files/doc.html"))
        .respond_with(ResponseTemplate::new(200).set_body_string("<h1>Hello Canvas</h1>"))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(http_method("GET"))
        .and(path("/files/raw.txt"))
        .respond_with(ResponseTemplate::new(200).set_body_string("downloaded body"))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(http_method("POST"))
        .and(path("/api/lists.records.list"))
        .and(body_string_contains("list_id=F_DOC1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "records": [{ "id": "Rec1", "fields": [{ "column_id": "Col1", "text": "Item" }] }]
        })))
        .expect(4)
        .mount(&server)
        .await;
    Mock::given(http_method("POST"))
        .and(path("/api/lists.create"))
        .and(body_string_contains("name=Q4"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({ "ok": true, "list_id": "F_NEWLIST" })),
        )
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(http_method("POST"))
        .and(path("/api/lists.records.create"))
        .and(body_string_contains("Col1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(
            serde_json::json!({ "ok": true, "record": { "id": "Rec2", "fields": [] } }),
        ))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(http_method("POST"))
        .and(path("/api/lists.records.delete"))
        .and(body_string_contains("id=Rec1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({ "ok": true })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(http_method("POST"))
        .and(path("/api/lists.addToList"))
        .and(body_string_contains("message_ts=1700000001.000100"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({ "ok": true, "record": { "id": "RecMsg" } })),
        )
        .expect(1)
        .mount(&server)
        .await;

    // mark-thread unread sends cursor ts=0; saved done vs delete hit distinct endpoints/marks.
    Mock::given(http_method("POST"))
        .and(path("/api/subscriptions.thread.mark"))
        .and(body_string_contains("ts=0"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({ "ok": true })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(http_method("POST"))
        .and(path("/api/saved.list"))
        .and(body_string_contains("filter=saved"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true, "saved_items": [{ "item_id": "C1", "item_type": "message", "ts": "1.0" }]
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(http_method("POST"))
        .and(path("/api/saved.add"))
        .and(body_string_contains("date_due=1900000000"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({ "ok": true })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(http_method("POST"))
        .and(path("/api/saved.update"))
        .and(body_string_contains("mark=completed"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({ "ok": true })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(http_method("POST"))
        .and(path("/api/saved.delete"))
        .and(body_string_contains("ts=1700000001.000100"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({ "ok": true })))
        .expect(1)
        .mount(&server)
        .await;

    // Status, unread, files
    Mock::given(http_method("POST"))
        .and(path("/api/users.profile.get"))
        .and(body_string_contains("user=U0TEST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true, "profile": { "status_text": "Coding", "status_emoji": ":computer:" }
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(http_method("POST"))
        .and(path("/api/users.profile.set"))
        .and(body_string_contains("headphones"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true, "profile": { "status_text": "Focus", "status_emoji": ":headphones:" }
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(http_method("POST"))
        .and(path("/api/users.profile.set"))
        .and(body_string_contains("status_expiration"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({ "ok": true, "profile": {} })),
        )
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(http_method("POST"))
        .and(path("/api/client.counts"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true, "channels": [{ "id": "C1", "has_unreads": true, "mention_count": 1 }]
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(http_method("POST"))
        .and(path("/api/files.list"))
        .and(body_string_contains("channel=C1"))
        .and(body_string_contains("types=text"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true, "files": [{ "id": "F_DOC1", "name": "raw.txt", "size": 15 }]
        })))
        .expect(1)
        .mount(&server)
        .await;

    // Canvas & huddle endpoints with distinguishing param matchers
    Mock::given(http_method("POST"))
        .and(path("/api/canvases.getContent"))
        .and(body_string_contains("canvas_id=F_DOC1"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({ "ok": true, "content": "# Hello Canvas" })),
        )
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(http_method("POST"))
        .and(path("/api/canvases.create"))
        .and(body_string_contains("title=New"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({ "ok": true, "canvas_id": "F_CANNEW" })),
        )
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(http_method("POST"))
        .and(path("/api/canvases.edit"))
        .and(body_string_contains("insert_at_end"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({ "ok": true })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(http_method("POST"))
        .and(path("/api/canvases.access.set"))
        .and(body_string_contains("access_level=write"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({ "ok": true })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(http_method("POST"))
        .and(path("/api/canvases.access.delete"))
        .and(body_string_contains("canvas_id=F_DOC1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({ "ok": true })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(http_method("POST"))
        .and(path("/api/conversations.history"))
        .and(body_string_contains("channel=C_DOC1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true, "messages": [{ "ts": "1700000001.000100", "user": "U1", "text": "Comment" }]
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(http_method("POST"))
        .and(path("/api/chat.postMessage"))
        .and(body_string_contains("channel=C_DOC1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true, "channel": "C_DOC1", "ts": "1700000002.000100"
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(http_method("POST"))
        .and(path("/api/quip.thread.archive"))
        .and(body_string_contains("thread_ts=1700000001.000100"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({ "ok": true })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(http_method("POST"))
        .and(path("/api/quip.thread.archiveAll"))
        .and(body_string_contains("channel_id=C_DOC1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({ "ok": true })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(http_method("POST"))
        .and(path("/api/canvases.delete"))
        .and(body_string_contains("canvas_id=F_DOC1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({ "ok": true })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(http_method("POST"))
        .and(path("/api/rooms.getLink"))
        .and(body_string_contains("channel_id=C1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true, "link": "https://app.slack.com/huddle/T1/C1"
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(http_method("POST"))
        .and(path("/api/rooms.notifyMember"))
        .and(body_string_contains("channel_id=C1"))
        .and(body_string_contains("user_id=U2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({ "ok": true })))
        .expect(1)
        .mount(&server)
        .await;

    // List runners
    assert_eq!(
        run_list_read(&ctx, None, "F_DOC1", ListReadFormat::Json)
            .await
            .expect("list read json"),
        ExitCode::SUCCESS
    );
    assert_eq!(
        run_list_read(&human_ctx, None, "F_DOC1", ListReadFormat::Csv)
            .await
            .expect("list read csv"),
        ExitCode::SUCCESS
    );
    assert_eq!(
        run_list_read(&human_ctx, None, "F_DOC1", ListReadFormat::Table)
            .await
            .expect("list read table"),
        ExitCode::SUCCESS
    );
    assert_eq!(
        run_list_create(&ctx, None, "Q4", Some("Desc"), Some("C1"))
            .await
            .expect("list create"),
        ExitCode::SUCCESS
    );
    assert_eq!(
        run_list_add_item(&ctx, None, "F_DOC1", "Ship".into(), None)
            .await
            .expect("list add item auto col"),
        ExitCode::SUCCESS
    );
    assert_eq!(
        run_list_delete_item(&ctx, None, "F_DOC1", "Rec1")
            .await
            .expect("list del"),
        ExitCode::SUCCESS
    );
    assert_eq!(
        run_list_add_message(&ctx, None, "F_DOC1", "C1", "1700000001.000100")
            .await
            .expect("list add msg"),
        ExitCode::SUCCESS
    );

    // Saved & mark-thread runners
    assert_eq!(
        run_mark_thread(&ctx, None, "C1", "1700000001.000100", None, true)
            .await
            .expect("mark unread"),
        ExitCode::SUCCESS
    );
    assert_eq!(
        run_saved_list(&ctx, None, "saved", 10)
            .await
            .expect("saved list"),
        ExitCode::SUCCESS
    );
    assert_eq!(
        run_saved_add(&ctx, None, "C1", "1700000001.000100", Some(1_900_000_000))
            .await
            .expect("saved add"),
        ExitCode::SUCCESS
    );
    assert_eq!(
        run_saved_done(&ctx, None, "C1", "1700000001.000100")
            .await
            .expect("saved done"),
        ExitCode::SUCCESS
    );
    assert_eq!(
        run_saved_delete(&ctx, None, "C1", "1700000001.000100")
            .await
            .expect("saved del"),
        ExitCode::SUCCESS
    );

    // Status & unread
    assert_eq!(
        run_status_show(&ctx, None).await.expect("status show"),
        ExitCode::SUCCESS
    );
    assert_eq!(
        run_status_set(
            &ctx,
            None,
            "Focus".into(),
            Some("headphones".into()),
            Some(60)
        )
        .await
        .expect("status set"),
        ExitCode::SUCCESS
    );
    assert_eq!(
        run_status_clear(&ctx, None).await.expect("status clear"),
        ExitCode::SUCCESS
    );
    assert_eq!(
        run_unread(&ctx, None).await.expect("unread"),
        ExitCode::SUCCESS
    );

    // Files list & download
    assert_eq!(
        run_files(&ctx, None, Some("C1"), Some("text".into()), 20)
            .await
            .expect("files list"),
        ExitCode::SUCCESS
    );
    let tmp = TempDir::new("download");
    let out_file = tmp.path().join("saved.txt");
    assert_eq!(
        run_download(&ctx, None, "F_DOC1", Some(&out_file))
            .await
            .expect("download"),
        ExitCode::SUCCESS
    );
    assert_eq!(
        std::fs::read_to_string(&out_file).expect("read downloaded"),
        "downloaded body"
    );

    // Canvas & huddle runners
    assert_eq!(
        run_canvas_read(&ctx, None, "F_DOC1", false)
            .await
            .expect("canvas read md"),
        ExitCode::SUCCESS
    );
    assert_eq!(
        run_canvas_read(&human_ctx, None, "F_DOC1", true)
            .await
            .expect("canvas read html"),
        ExitCode::SUCCESS
    );
    assert_eq!(
        run_canvas_create(&ctx, None, "New", Some("# Body".into()), Some("C1"))
            .await
            .expect("canvas create"),
        ExitCode::SUCCESS
    );
    assert_eq!(
        run_canvas_edit(&ctx, None, "F_DOC1", "More".into(), None, true)
            .await
            .expect("canvas edit"),
        ExitCode::SUCCESS
    );
    assert_eq!(
        run_canvas_info(&ctx, None, "F_DOC1")
            .await
            .expect("canvas info"),
        ExitCode::SUCCESS
    );
    assert_eq!(
        run_canvas_share(
            &ctx,
            None,
            "F_DOC1",
            CanvasAccessArg::Write,
            &["C1".into()],
            &[],
            false,
        )
        .await
        .expect("canvas share"),
        ExitCode::SUCCESS
    );
    assert_eq!(
        run_canvas_unshare(&ctx, None, "F_DOC1", &["C1".into()], &[])
            .await
            .expect("canvas unshare"),
        ExitCode::SUCCESS
    );
    assert_eq!(
        run_canvas_comments(&ctx, None, "F_DOC1", false, true)
            .await
            .expect("canvas comments"),
        ExitCode::SUCCESS
    );
    assert_eq!(
        run_canvas_comment(&ctx, None, "F_DOC1", "Looks good".into(), None, false)
            .await
            .expect("canvas comment"),
        ExitCode::SUCCESS
    );
    assert_eq!(
        run_canvas_resolve(
            &ctx,
            None,
            "F_DOC1",
            Some("1700000001.000100".into()),
            false,
            false,
        )
        .await
        .expect("canvas resolve"),
        ExitCode::SUCCESS
    );
    assert_eq!(
        run_canvas_resolve(&ctx, None, "F_DOC1", None, true, false)
            .await
            .expect("canvas resolve all"),
        ExitCode::SUCCESS
    );
    assert_eq!(
        run_canvas_delete(&ctx, None, "F_DOC1")
            .await
            .expect("canvas delete"),
        ExitCode::SUCCESS
    );
    assert_eq!(
        run_huddle_link(&ctx, None, "C1")
            .await
            .expect("huddle link"),
        ExitCode::SUCCESS
    );
    assert_eq!(
        run_huddle_invite(&ctx, None, "C1", "U2")
            .await
            .expect("huddle invite"),
        ExitCode::SUCCESS
    );
}

#[test]
fn local_browse_maintenance_and_search_export_work_on_temp_archive() {
    let tmp = TempDir::new("local-cmds");
    let db_path = tmp.path().join("T1.sqlite");
    let ws = TeamId::from("T1");
    let ch = ChannelId::from("C1");

    {
        let mut store = Store::open(&db_path).expect("open store");
        store
            .upsert_conversation(
                &ws,
                &Conversation {
                    id: ch.clone(),
                    name: Some("engineering".into()),
                    is_channel: true,
                    is_member: true,
                    ..Default::default()
                },
            )
            .expect("conv");
        store
            .upsert_user(
                &ws,
                &User {
                    id: UserId::from("U1"),
                    name: "ada".into(),
                    real_name: Some("Ada Lovelace".into()),
                    is_bot: false,
                    deleted: false,
                    ..Default::default()
                },
            )
            .expect("user1");
        store
            .upsert_user(
                &ws,
                &User {
                    id: UserId::from("U2"),
                    name: "oldbot".into(),
                    is_bot: true,
                    deleted: true,
                    ..Default::default()
                },
            )
            .expect("user2");
        let root_ts = Ts::from("1700000001.000100");
        store
            .upsert_message(
                &ws,
                &ch,
                &Message {
                    ts: root_ts.clone(),
                    user: Some(UserId::from("U1")),
                    text: "Release checklist deployed".into(),
                    reply_count: Some(1),
                    ..Default::default()
                },
            )
            .expect("root msg");
        store
            .upsert_message(
                &ws,
                &ch,
                &Message {
                    ts: root_ts.clone(),
                    user: Some(UserId::from("U1")),
                    text: "Release checklist deployed v2".into(),
                    reply_count: Some(1),
                    edited: Some(slackless_core::types::Edited {
                        user: Some(UserId::from("U1")),
                        ts: Ts::from("1700000005.000100"),
                    }),
                    ..Default::default()
                },
            )
            .expect("edit");
        store
            .upsert_message(
                &ws,
                &ch,
                &Message {
                    ts: Ts::from("1700000002.000100"),
                    thread_ts: Some(root_ts),
                    user: Some(UserId::from("U1")),
                    text: "All checks green".into(),
                    ..Default::default()
                },
            )
            .expect("reply");
    }

    let archive = Archive::open_path(&db_path)
        .expect("open ro")
        .expect("archive exists");

    let (u_active, u_human) =
        users_payload(&ws, Some(&archive), Some("ada"), false).expect("users");
    assert_eq!(u_active["count"], 1);
    assert!(u_human.contains("@ada"));
    let (u_all, u_all_human) = users_payload(&ws, Some(&archive), None, true).expect("all users");
    assert_eq!(u_all["count"], 2);
    assert!(u_all_human.contains("(bot, deleted)"));

    let (th_json, th_human) =
        threads_payload(&ws, Some(&archive), Some("#engineering"), 10).expect("threads");
    assert_eq!(th_json["count"], 1);
    assert!(th_human.contains("1 replies"));

    let (rev_json, rev_human) =
        revisions_payload(&ws, Some(&archive), "C1", "1700000001.000100").expect("revs");
    assert_eq!(rev_json["count"], 2);
    assert!(rev_human.contains("original") && rev_human.contains("edited"));

    let (stats_json, stats_human) =
        build_stats_report(&ws, Some(&db_path), &archive, true).expect("stats");
    assert_eq!(stats_json["messages"], 2);
    assert!(stats_json["tables"].is_array());
    assert!(stats_human.contains("Top channels"));

    drop(archive);
    let mut rw_archive = Archive::open_rw_path(&db_path)
        .expect("open rw")
        .expect("rw exists");
    let (vac_json, vac_human) = vacuum_store_report(&ws, rw_archive.store_mut()).expect("vacuum");
    assert_eq!(vac_json["ok"], true);
    assert!(vac_human.contains("Compacted T1"));
    drop(rw_archive);

    let (chk_json, chk_human, chk_ok) = archive_check_report(&ws, &db_path, IntegrityMode::Full);
    assert!(chk_ok);
    assert_eq!(chk_json["ok"], true);
    assert!(chk_human.contains("ok"));

    let corrupt_path = tmp.path().join("corrupt.sqlite");
    std::fs::write(&corrupt_path, b"not a sqlite file").expect("write corrupt");
    let (_, _, corrupt_ok) = archive_check_report(&ws, &corrupt_path, IntegrityMode::Quick);
    assert!(!corrupt_ok);

    let (_, _, missing_ok) =
        archive_check_report(&ws, &tmp.path().join("nope.sqlite"), IntegrityMode::Quick);
    assert!(!missing_ok);

    let archive = Archive::open_path(&db_path)
        .expect("reopen")
        .expect("exists");
    let parsed = SearchQuery::parse("deployed");
    let ((search_json, _), rows) = search_document(
        &ws,
        Some(&archive),
        "deployed",
        &parsed,
        SearchSort::Recent,
        10,
    )
    .expect("search doc");
    assert_eq!(search_json["count"], 1);
    assert_eq!(rows.len(), 1);

    let ctx = Ctx::with_sessions(false, None, Vec::new());
    let md_out = tmp.path().join("search.md");
    assert_eq!(
        cmd_search_in_archive(
            &ctx,
            &ws,
            Some(&archive),
            "deployed",
            SearchCmdOpts {
                limit: 10,
                sort: SearchSort::Recent,
                format: Some(ExportFormat::Md),
                out: Some(&md_out),
                include_deleted: false,
            },
        )
        .expect("search export md"),
        ExitCode::SUCCESS
    );
    let md_text = std::fs::read_to_string(&md_out).expect("read md");
    assert!(md_text.contains("# Search: deployed"));
    assert!(md_text.contains("Release checklist deployed v2"));

    let all_json_out = tmp.path().join("all-search.json");
    assert_eq!(
        cmd_search_all_in_archives(
            &ctx,
            &[(ws, db_path)],
            "deployed",
            SearchAllOpts {
                limit: 10,
                sort: SearchSort::Relevant,
                format: Some(ExportFormat::Json),
                out: Some(&all_json_out),
                include_deleted: false,
            },
        )
        .expect("all search export json"),
        ExitCode::SUCCESS
    );
    let all_val: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&all_json_out).expect("read json"))
            .expect("valid json");
    assert_eq!(all_val["count"], 1);
    assert_eq!(all_val["all_workspaces"], true);
}

#[tokio::test]
async fn saved_list_hydrates_messages_files_and_falls_back_to_local_archive() {
    let server = MockServer::start().await;
    let ws = TeamId::from("T0SAVEDHYDRATE");

    // Seed an isolated temp archive (never the shared process test data dir) with a message that
    // `messages.list` will omit so fallback is verified without polluting sibling tests.
    let tmp = TempDir::new("saved-hydrate");
    let db_path = tmp.path().join("T0SAVEDHYDRATE.sqlite");
    {
        let mut archive = Archive::open_rw_or_create_path(&db_path).expect("open scratch archive");
        archive
            .store_mut()
            .upsert_message(
                &ws,
                &ChannelId::from("C2"),
                &Message {
                    ts: Ts::from("1700000002.000100"),
                    text: "Local archive fallback".to_owned(),
                    ..Message::default()
                },
            )
            .expect("seed local fallback message");
    }

    Mock::given(http_method("POST"))
        .and(path("/api/saved.list"))
        .and(body_string_contains("filter=saved"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "saved_items": [
                { "item_id": "C1", "item_type": "message", "ts": "1700000001.000100" },
                { "item_id": "C2", "item_type": "message", "ts": "1700000002.000100" },
                { "item_id": "F_PLAN", "item_type": "file", "ts": "" },
                { "item_id": "C3", "item_type": "message", "ts": "1700000003.000100" }
            ]
        })))
        .expect(2)
        .mount(&server)
        .await;
    Mock::given(http_method("POST"))
        .and(path("/api/messages.list"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "messages_data": {
                "C1": {
                    "messages": [
                        { "ts": "1700000001.000100", "text": "Ship release v2" }
                    ]
                }
            }
        })))
        .expect(2)
        .mount(&server)
        .await;
    Mock::given(http_method("POST"))
        .and(path("/api/files.info"))
        .and(body_string_contains("file=F_PLAN"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "file": { "id": "F_PLAN", "title": "Q4 Launch Plan", "name": "q4.pdf" }
        })))
        .expect(2)
        .mount(&server)
        .await;

    let session = Session::new(
        server.uri(),
        ws.as_str(),
        "xoxc-test",
        "xoxd-test",
        "U0TEST",
    );
    let ctx = Ctx::with_sessions(true, None, vec![session]);

    // 1. End-to-end `run_saved_list` succeeds and invokes saved.list + messages.list + files.info.
    assert_eq!(
        run_saved_list(&ctx, None, "saved", 20)
            .await
            .expect("run_saved_list"),
        ExitCode::SUCCESS
    );

    // 2. Verify exact hydrated JSON and human output previews across all 4 cases.
    let api = slackless_core::api::SlackApi::new(
        &format!("{}/api/", server.uri()),
        "xoxc-test",
        "xoxd-test",
    )
    .expect("api");
    let mut items = api.saved_list("saved", 20).await.expect("saved_list");
    let archive = Archive::open_path(&db_path)
        .expect("open archive")
        .expect("archive exists");
    hydrate_saved_items(&api, Some(&archive), &ws, &mut items).await;
    let (json, human) = format_saved_list("saved", &items);

    assert_eq!(json["count"], 4);
    assert_eq!(json["items"][0]["text"], "Ship release v2");
    assert_eq!(json["items"][1]["text"], "Local archive fallback");
    assert_eq!(json["items"][2]["text"], "Q4 Launch Plan");
    assert_eq!(json["items"][3]["text"], serde_json::Value::Null);
    assert!(human.contains("C1\t1700000001.000100\tInProgress\tShip release v2\n"));
    assert!(human.contains("C2\t1700000002.000100\tInProgress\tLocal archive fallback\n"));
    assert!(human.contains("F_PLAN\t\tInProgress\tQ4 Launch Plan\n"));
    assert!(human.contains("C3\t1700000003.000100\tInProgress\t(no preview)\n"));

    // 3. When `messages.list` fails (unmounted server), hydration still falls back gracefully to
    //    local archive without failing.
    let failing_server = MockServer::start().await;
    let failing_api = slackless_core::api::SlackApi::new(
        &format!("{}/api/", failing_server.uri()),
        "xoxc-test",
        "xoxd-test",
    )
    .expect("failing api");
    let mut fallback_items = vec![slackless_core::api::SavedItem {
        channel: ChannelId::from("C2"),
        ts: Ts::from("1700000002.000100"),
        state: slackless_core::api::SavedItemState::InProgress,
        date_due: None,
        date_created: None,
        message: None,
        file: None,
    }];
    hydrate_saved_items(&failing_api, Some(&archive), &ws, &mut fallback_items).await;
    let (fallback_json, _) = format_saved_list("saved", &fallback_items);
    assert_eq!(fallback_json["items"][0]["text"], "Local archive fallback");
}

fn sha1_rfc6455(data: &[u8]) -> [u8; 20] {
    let mut h0: u32 = 0x6745_2301;
    let mut h1: u32 = 0xEFCD_AB89;
    let mut h2: u32 = 0x98BA_DCFE;
    let mut h3: u32 = 0x1032_5476;
    let mut h4: u32 = 0xC3D2_E1F0;

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in msg.as_chunks::<64>().0 {
        let mut w = [0u32; 80];
        for (i, word) in chunk.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes(*word);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let (mut a, mut b, mut c, mut d, mut e) = (h0, h1, h2, h3, h4);
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A82_7999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1u32),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                _ => (b ^ c ^ d, 0xCA62_C1D6),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h0 = h0.wrapping_add(a);
        h1 = h1.wrapping_add(b);
        h2 = h2.wrapping_add(c);
        h3 = h3.wrapping_add(d);
        h4 = h4.wrapping_add(e);
    }

    let mut out = [0u8; 20];
    for (i, h) in [h0, h1, h2, h3, h4].into_iter().enumerate() {
        out[i * 4..(i + 1) * 4].copy_from_slice(&h.to_be_bytes());
    }
    out
}

fn base64_encode_rfc6455(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = if chunk.len() > 1 {
            u32::from(chunk[1])
        } else {
            0
        };
        let b2 = if chunk.len() > 2 {
            u32::from(chunk[2])
        } else {
            0
        };
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3F) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((triple >> 6) & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(triple & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

fn ws_accept_key(client_key: &str) -> String {
    let mut input = Vec::with_capacity(client_key.len() + 36);
    input.extend_from_slice(client_key.trim().as_bytes());
    input.extend_from_slice(b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11");
    base64_encode_rfc6455(&sha1_rfc6455(&input))
}

fn ws_text_frame(payload: &str) -> Vec<u8> {
    let bytes = payload.as_bytes();
    let mut frame = Vec::with_capacity(bytes.len() + 4);
    frame.push(0x81);
    if bytes.len() < 126 {
        frame.push(bytes.len() as u8);
    } else {
        frame.push(126);
        frame.extend_from_slice(&(bytes.len() as u16).to_be_bytes());
    }
    frame.extend_from_slice(bytes);
    frame
}

#[tokio::test]
async fn run_watch_clean_count_exit_sends_close_and_unexpected_stream_drop_fails() {
    use std::io::{Read as _, Write as _};
    use std::num::NonZeroUsize;
    use std::time::Duration;

    // Verify RFC 6455 section 4.2.2 test vector for our mock WS handshake helper.
    assert_eq!(
        ws_accept_key("dGhlIHNhbXBsZSBub25jZQ=="),
        "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
    );

    // 1. Clean `--count 1` exit against mock WS server: returns SUCCESS and sends WS Close frame.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind ws mock");
    let addr = listener.local_addr().expect("ws mock addr");
    let (close_tx, close_rx) = tokio::sync::oneshot::channel::<bool>();

    let server_thread = std::thread::spawn(move || {
        let (mut sock, _) = listener.accept().expect("accept");
        sock.set_read_timeout(Some(Duration::from_secs(3)))
            .expect("set_read_timeout");
        let mut req = Vec::new();
        let mut buf = [0u8; 512];
        while !req.windows(4).any(|w| w == b"\r\n\r\n") {
            let n = sock.read(&mut buf).expect("read ws upgrade");
            assert!(n > 0, "unexpected EOF reading upgrade headers");
            req.extend_from_slice(&buf[..n]);
        }
        let req_str = String::from_utf8_lossy(&req);
        let key = req_str
            .lines()
            .find_map(|line| {
                let (name, val) = line.split_once(':')?;
                name.eq_ignore_ascii_case("sec-websocket-key")
                    .then(|| val.trim().to_owned())
            })
            .expect("Sec-WebSocket-Key header");
        let accept = ws_accept_key(&key);
        let resp = format!(
            "HTTP/1.1 101 Switching Protocols\r\n\
             Upgrade: websocket\r\n\
             Connection: Upgrade\r\n\
             Sec-WebSocket-Accept: {accept}\r\n\r\n"
        );
        sock.write_all(resp.as_bytes()).expect("write 101");
        sock.write_all(&ws_text_frame(r#"{"type":"hello"}"#))
            .expect("write hello");
        sock.write_all(&ws_text_frame(
            r#"{"type":"message","channel":"C1","ts":"1700000001.000100","user":"U1","text":"watch live"}"#,
        ))
        .expect("write message");
        sock.flush().expect("flush");

        let mut head = [0u8; 2];
        let got_close = sock.read_exact(&mut head).is_ok() && (head[0] & 0x0f) == 0x08;
        let _ = close_tx.send(got_close);
    });

    let ws_url = format!("ws://{addr}/link/");
    let session = Session::new(
        "https://acme.slack.com/",
        "T0WATCHMOCK",
        "xoxc-test",
        "xoxd-test",
        "U0TEST",
    );
    let ctx = Ctx::with_sessions(true, None, vec![session]);

    let exit = run_watch_on(&ctx, None, Some("C1"), NonZeroUsize::new(1), Some(&ws_url))
        .await
        .expect("run_watch_on");
    assert_eq!(exit, ExitCode::SUCCESS);
    let saw_close_frame = tokio::time::timeout(Duration::from_secs(3), close_rx)
        .await
        .expect("timed out waiting for close frame")
        .expect("close_rx");
    assert!(
        saw_close_frame,
        "clean --count exit must close RTM gracefully and transmit a WebSocket Close frame"
    );
    server_thread.join().expect("server thread join");

    // 2. Unexpected stream drop (`rx.recv()` returns `None` without `Disconnected` or reaching
    //    `--count`) must return ExitCode::FAILURE.
    let (rtm, _unused_rx, _unspawned_driver) = slackless_core::rtm::RtmClient::new(
        slackless_core::rtm::RtmConfig::new(slackless_core::rtm::ConnectParams::new("xoxc-test")),
    )
    .expect("rtm client");
    let (tx, rx) = tokio::sync::mpsc::channel(4);
    let driver_task = tokio::spawn(async move {
        drop(tx);
    });
    let drop_exit = drive_watch(
        &ctx,
        &TeamId::from("T0WATCHMOCK"),
        None,
        None,
        NonZeroUsize::new(1),
        WatchStream {
            rtm,
            rx,
            driver_task,
        },
    )
    .await;
    assert_eq!(
        drop_exit,
        ExitCode::FAILURE,
        "unexpected realtime stream drop must fail with non-zero exit code"
    );

    // 3. Fatal 401 rejection from server emits ConnectionState::Disconnected -> ExitCode::FAILURE.
    let auth_listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind 401 mock");
    let auth_addr = auth_listener.local_addr().expect("401 addr");
    let auth_thread = std::thread::spawn(move || {
        let (mut sock, _) = auth_listener.accept().expect("accept 401");
        let mut buf = [0u8; 512];
        let _ = sock.read(&mut buf);
        let _ = sock.write_all(b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\n\r\n");
    });
    let auth_ws_url = format!("ws://{auth_addr}/link/");
    let auth_exit = run_watch_on(&ctx, None, None, NonZeroUsize::new(1), Some(&auth_ws_url))
        .await
        .expect("run_watch_on 401");
    assert_eq!(auth_exit, ExitCode::FAILURE);
    auth_thread.join().expect("auth thread join");
}
