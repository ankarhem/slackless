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
