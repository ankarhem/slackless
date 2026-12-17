//! Wire-level tests for `slackless-core`'s real `SlackApi` backend trait implementations
//! (`backend/slack_api.rs` and `backend/slack_api_helpers.rs`) against local `wiremock` servers.
//!
//! Covers multi-step adapter logic that `FakeBackend` unit tests never exercise:
//! - `open_dm` CSV formatting & `move_channel` section bulk updates
//! - `set_pinned` (`pins.add` vs `pins.remove`), `latest_message`, `recent_history`, `files` page sizing
//! - `load_app_home` tolerating non-auth `dispatchOpenEvent` failures while propagating `AuthExpired`
//! - `rooms_get_link` returning Slack's link or falling back to canonical `huddle_fallback_url`
//! - `channel_memberships` filtering and `create_canvas` ID extraction

#![allow(clippy::unwrap_used)]

use serde_json::json;
use slackless_core::api::{FilesFilter, SlackApi};
use slackless_core::types::{Block, ChannelId, RichTextBlock, TeamId, Ts, UserId};
use slackless_core::{
    ChannelsBackend, CollabBackend, FilesBackend, HuddleBackend, MessagingBackend, WorkspaceBackend,
};
use wiremock::matchers::{body_string_contains, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

async fn mock_api() -> (MockServer, SlackApi) {
    slackless_core::huddle::install_default_crypto_provider();
    let server = MockServer::start().await;
    let api = SlackApi::new(&format!("{}/api/", server.uri()), "xoxc-test", "xoxd-test").unwrap();
    (server, api)
}

#[tokio::test]
async fn channels_and_messaging_backend_adapters_format_wire_params_accurately() {
    let (server, api) = mock_api().await;

    // 1. `open_dm` joins multiple user IDs as comma-separated `users`.
    Mock::given(method("POST"))
        .and(path("/api/conversations.open"))
        .and(body_string_contains("users=U1%2CU2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok": true,
            "channel": { "id": "G0MPIM", "is_mpim": true }
        })))
        .expect(1)
        .mount(&server)
        .await;
    let dm = api
        .open_dm(vec![UserId::from("U1"), UserId::from("U2")])
        .await
        .unwrap();
    assert_eq!(dm.id.as_str(), "G0MPIM");

    // 2. `set_pinned(true)` hits `pins.add`; `set_pinned(false)` hits `pins.remove`.
    Mock::given(method("POST"))
        .and(path("/api/pins.add"))
        .and(body_string_contains("channel=C1"))
        .and(body_string_contains("timestamp=1700000001.000100"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"ok": true})))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/pins.remove"))
        .and(body_string_contains("channel=C1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"ok": true})))
        .expect(1)
        .mount(&server)
        .await;
    api.set_pinned(ChannelId::from("C1"), Ts::from("1700000001.000100"), true)
        .await
        .unwrap();
    api.set_pinned(ChannelId::from("C1"), Ts::from("1700000001.000100"), false)
        .await
        .unwrap();

    // 3. `latest_message` requests `limit=1` and returns the first message (or None on empty).
    Mock::given(method("POST"))
        .and(path("/api/conversations.history"))
        .and(body_string_contains("limit=1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok": true,
            "messages": [
                { "type": "message", "user": "U1", "text": "Newest", "ts": "1700000009.000100" }
            ]
        })))
        .expect(1)
        .mount(&server)
        .await;
    let latest = api
        .latest_message(ChannelId::from("C1"))
        .await
        .unwrap()
        .expect("latest message");
    assert_eq!(latest.text, "Newest");

    // 4. `files` picks per-channel page size (100) vs workspace-wide page size (200).
    Mock::given(method("POST"))
        .and(path("/api/files.list"))
        .and(body_string_contains("count=100"))
        .and(body_string_contains("channel=C1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok": true,
            "files": [{ "id": "F1", "name": "spec.pdf" }]
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/files.list"))
        .and(body_string_contains("count=200"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok": true,
            "files": [{ "id": "F2", "name": "all.png" }]
        })))
        .expect(1)
        .mount(&server)
        .await;
    let ch_files = api
        .files(FilesFilter {
            channel: Some(ChannelId::from("C1")),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(ch_files.len(), 1);
    assert_eq!(ch_files[0].id.as_str(), "F1");
    let ws_files = api.files(FilesFilter::default()).await.unwrap();
    assert_eq!(ws_files.len(), 1);
    assert_eq!(ws_files[0].id.as_str(), "F2");

    // 5. `channel_memberships` requests public+private and excludes archived.
    Mock::given(method("POST"))
        .and(path("/api/users.conversations"))
        .and(body_string_contains("exclude_archived=true"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok": true,
            "channels": [{ "id": "C1", "name": "eng", "is_channel": true, "is_member": true }],
            "response_metadata": { "next_cursor": "" }
        })))
        .expect(1)
        .mount(&server)
        .await;
    let memberships = api.channel_memberships().await.unwrap();
    assert_eq!(memberships.len(), 1);
}

#[tokio::test]
async fn load_app_home_and_rooms_get_link_handle_fallbacks_and_auth_expiry() {
    let (server, api) = mock_api().await;

    // 1. `rooms_get_link`: falls back to canonical Slack huddle URL when API omits `link`.
    Mock::given(method("POST"))
        .and(path("/api/rooms.getLink"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"ok": true})))
        .up_to_n_times(1)
        .expect(1)
        .mount(&server)
        .await;
    let fallback =
        HuddleBackend::rooms_get_link(&api, TeamId::from("T0TEAM"), ChannelId::from("C0ENG"))
            .await
            .unwrap();
    assert!(
        fallback.contains("T0TEAM") && fallback.contains("C0ENG"),
        "expected canonical fallback huddle URL, got: {fallback}"
    );

    // Explicit `link` returned by Slack is preserved verbatim.
    Mock::given(method("POST"))
        .and(path("/api/rooms.getLink"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok": true,
            "link": "https://app.slack.com/huddle/T0TEAM/C0ENG?custom=1"
        })))
        .expect(1)
        .mount(&server)
        .await;
    let explicit =
        HuddleBackend::rooms_get_link(&api, TeamId::from("T0TEAM"), ChannelId::from("C0ENG"))
            .await
            .unwrap();
    assert_eq!(
        explicit,
        "https://app.slack.com/huddle/T0TEAM/C0ENG?custom=1"
    );

    // 2. `load_app_home`: ignores non-auth failure on `apps.home.dispatchOpenEvent`.
    Mock::given(method("POST"))
        .and(path("/api/conversations.info"))
        .and(body_string_contains("return_app_home=true"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok": true,
            "channel": { "id": "D0APP", "is_im": true },
            "app_home": { "home_tab_enabled": true, "messages_tab_enabled": true }
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/apps.home.dispatchOpenEvent"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok": false,
            "error": "not_allowed"
        })))
        .up_to_n_times(1)
        .expect(1)
        .mount(&server)
        .await;
    let home = api.load_app_home(ChannelId::from("D0APP")).await.unwrap();
    assert!(home.home_tab_enabled, "home_tab_enabled must parse as true");
    assert!(
        home.messages_tab_enabled,
        "messages_tab_enabled must parse as true"
    );

    // 3. `load_app_home`: MUST propagate `AuthExpired` from `apps.home.dispatchOpenEvent`!
    Mock::given(method("POST"))
        .and(path("/api/apps.home.dispatchOpenEvent"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok": false,
            "error": "token_revoked"
        })))
        .expect(1)
        .mount(&server)
        .await;
    let err = api
        .load_app_home(ChannelId::from("D0APP"))
        .await
        .unwrap_err();
    assert!(err.is_auth_expired(), "expected AuthExpired, got {err:?}");

    // 4. `create_canvas` extracts canvas_id.
    Mock::given(method("POST"))
        .and(path("/api/conversations.canvases.create"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok": true,
            "canvas_id": "F0CANVAS99"
        })))
        .expect(1)
        .mount(&server)
        .await;
    let cid = api.create_canvas(ChannelId::from("C0ENG")).await.unwrap();
    assert_eq!(cid, "F0CANVAS99");

    // 5. `history_page`, `replies_page`, `recent_history`, and `move_channel`.
    Mock::given(method("POST"))
        .and(path("/api/conversations.history"))
        .and(body_string_contains("limit=200"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok": true,
            "messages": [{ "type": "message", "user": "U1", "text": "page1", "ts": "1700000002.000100" }],
            "response_metadata": { "next_cursor": "cur-next" }
        })))
        .expect(1)
        .mount(&server)
        .await;
    let page = api
        .history_page(ChannelId::from("C0ENG"), None, None)
        .await
        .unwrap();
    assert_eq!(page.items.len(), 1);
    assert_eq!(page.next_cursor.as_deref(), Some("cur-next"));

    Mock::given(method("POST"))
        .and(path("/api/conversations.history"))
        .and(body_string_contains("limit=15"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok": true,
            "messages": [{ "type": "message", "user": "U1", "text": "recent", "ts": "1700000003.000100" }]
        })))
        .expect(1)
        .mount(&server)
        .await;
    let recent = api
        .recent_history(ChannelId::from("C0ENG"), 15)
        .await
        .unwrap();
    assert_eq!(recent.len(), 1);

    Mock::given(method("POST"))
        .and(path("/api/conversations.replies"))
        .and(body_string_contains("ts=1700000002.000100"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok": true,
            "messages": [{ "type": "message", "user": "U2", "text": "reply", "ts": "1700000004.000100" }]
        })))
        .expect(1)
        .mount(&server)
        .await;
    let replies = api
        .replies_page(
            ChannelId::from("C0ENG"),
            Ts::from("1700000002.000100"),
            None,
        )
        .await
        .unwrap();
    assert_eq!(replies.items.len(), 1);

    Mock::given(method("POST"))
        .and(path("/api/users.channelSections.channels.bulkUpdate"))
        .and(body_string_contains("L0NEW"))
        .and(body_string_contains("L0OLD"))
        .and(body_string_contains("C0ENG"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"ok": true})))
        .expect(1)
        .mount(&server)
        .await;
    api.move_channel(
        Some(("L0NEW".into(), ChannelId::from("C0ENG"))),
        Some(("L0OLD".into(), ChannelId::from("C0ENG"))),
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn edge_search_handles_full_partial_both_fail_and_auth_expired() {
    let team = TeamId::from("T0EDGE");

    // 1. Both users/search and channels/search succeed.
    let (server, api) = mock_api().await;
    let api = api
        .with_edge_base(&format!("{}/cache/", server.uri()))
        .unwrap();
    Mock::given(method("POST"))
        .and(path("/cache/T0EDGE/users/search"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok": true,
            "results": [{ "id": "U0ALICE", "name": "alice" }]
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/cache/T0EDGE/channels/search"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok": true,
            "results": [{ "id": "C0ENG", "name": "engineering", "is_channel": true }]
        })))
        .expect(1)
        .mount(&server)
        .await;
    let both = api.edge_search(team.clone(), "eng".into()).await.unwrap();
    assert_eq!(both.users.len(), 1);
    assert_eq!(both.channels.len(), 1);

    // 2. Partial failure (users 500, channels 200) -> tolerates and returns channels.
    let (server, api) = mock_api().await;
    let api = api
        .with_edge_base(&format!("{}/cache/", server.uri()))
        .unwrap();
    Mock::given(method("POST"))
        .and(path("/cache/T0EDGE/users/search"))
        .respond_with(ResponseTemplate::new(500).set_body_string("boom"))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/cache/T0EDGE/channels/search"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok": true,
            "results": [{ "id": "C0ENG", "name": "engineering", "is_channel": true }]
        })))
        .mount(&server)
        .await;
    let partial_u = api.edge_search(team.clone(), "eng".into()).await.unwrap();
    assert!(partial_u.users.is_empty());
    assert_eq!(partial_u.channels.len(), 1);

    // 3. Partial failure (users 200, channels 500) -> tolerates and returns users.
    let (server, api) = mock_api().await;
    let api = api
        .with_edge_base(&format!("{}/cache/", server.uri()))
        .unwrap();
    Mock::given(method("POST"))
        .and(path("/cache/T0EDGE/users/search"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok": true,
            "results": [{ "id": "U0ALICE", "name": "alice" }]
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/cache/T0EDGE/channels/search"))
        .respond_with(ResponseTemplate::new(500).set_body_string("boom"))
        .mount(&server)
        .await;
    let partial_c = api.edge_search(team.clone(), "eng".into()).await.unwrap();
    assert_eq!(partial_c.users.len(), 1);
    assert!(partial_c.channels.is_empty());

    // 4. Both fail -> returns Err.
    let (server, api) = mock_api().await;
    let api = api
        .with_edge_base(&format!("{}/cache/", server.uri()))
        .unwrap();
    Mock::given(method("POST"))
        .and(path("/cache/T0EDGE/users/search"))
        .respond_with(ResponseTemplate::new(500).set_body_string("boom"))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/cache/T0EDGE/channels/search"))
        .respond_with(ResponseTemplate::new(500).set_body_string("boom"))
        .mount(&server)
        .await;
    assert!(api.edge_search(team.clone(), "eng".into()).await.is_err());

    // 5. Auth expired on either branch MUST propagate AuthExpired (never swallowed).
    for (users_body, channels_body) in [
        (
            json!({"ok": false, "error": "invalid_auth"}),
            json!({"ok": true, "results": []}),
        ),
        (
            json!({"ok": true, "results": []}),
            json!({"ok": false, "error": "token_revoked"}),
        ),
    ] {
        let (server, api) = mock_api().await;
        let api = api
            .with_edge_base(&format!("{}/cache/", server.uri()))
            .unwrap();
        Mock::given(method("POST"))
            .and(path("/cache/T0EDGE/users/search"))
            .respond_with(ResponseTemplate::new(200).set_body_json(users_body))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/cache/T0EDGE/channels/search"))
            .respond_with(ResponseTemplate::new(200).set_body_json(channels_body))
            .mount(&server)
            .await;
        let err = api
            .edge_search(team.clone(), "eng".into())
            .await
            .unwrap_err();
        assert!(err.is_auth_expired(), "expected AuthExpired, got {err:?}");
    }

    // 6. Dual failure (500 + AuthExpired) MUST prioritize AuthExpired over the 500 error.
    let (server, api) = mock_api().await;
    let api = api
        .with_edge_base(&format!("{}/cache/", server.uri()))
        .unwrap();
    Mock::given(method("POST"))
        .and(path("/cache/T0EDGE/users/search"))
        .respond_with(ResponseTemplate::new(500).set_body_string("upstream error"))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/cache/T0EDGE/channels/search"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok": false,
            "error": "token_revoked"
        })))
        .mount(&server)
        .await;
    let err = api
        .edge_search(team.clone(), "eng".into())
        .await
        .unwrap_err();
    assert!(
        err.is_auth_expired(),
        "AuthExpired on channels must win over 500 on users, got {err:?}"
    );
}

#[tokio::test]
async fn backend_adapters_cover_rooms_link_fallback_canvas_validation_empty_upload_and_draft_auth()
{
    let (server, api) = mock_api().await;

    // 1. `rooms_get_link`: empty `link: ""` must fall through to `huddle_link` (and trim).
    Mock::given(method("POST"))
        .and(path("/api/rooms.getLink"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok": true,
            "link": "",
            "huddle_link": "  https://app.slack.com/huddle/T1/C1  "
        })))
        .up_to_n_times(1)
        .expect(1)
        .mount(&server)
        .await;
    let link = HuddleBackend::rooms_get_link(&api, TeamId::from("T1"), ChannelId::from("C1"))
        .await
        .unwrap();
    assert_eq!(link, "https://app.slack.com/huddle/T1/C1");

    // 2. `rooms_get_link`: non-auth Slack error falls back to canonical URL; AuthExpired propagates.
    Mock::given(method("POST"))
        .and(path("/api/rooms.getLink"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok": false,
            "error": "room_not_found"
        })))
        .up_to_n_times(1)
        .expect(1)
        .mount(&server)
        .await;
    let fallback = HuddleBackend::rooms_get_link(&api, TeamId::from("T1"), ChannelId::from("C2"))
        .await
        .unwrap();
    assert!(fallback.contains("T1") && fallback.contains("C2"));

    Mock::given(method("POST"))
        .and(path("/api/rooms.getLink"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok": false,
            "error": "invalid_auth"
        })))
        .up_to_n_times(1)
        .expect(1)
        .mount(&server)
        .await;
    let err = HuddleBackend::rooms_get_link(&api, TeamId::from("T1"), ChannelId::from("C2"))
        .await
        .unwrap_err();
    assert!(err.is_auth_expired());

    // 3. `load_app_home`: when `home_tab_enabled` is false, does NOT call `apps.home.dispatchOpenEvent`.
    Mock::given(method("POST"))
        .and(path("/api/conversations.info"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok": true,
            "channel": { "id": "D0NOHOME", "is_im": true },
            "app_home": { "home_tab_enabled": false, "messages_tab_enabled": true }
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/apps.home.dispatchOpenEvent"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"ok": true})))
        .expect(0)
        .mount(&server)
        .await;
    let no_home = api
        .load_app_home(ChannelId::from("D0NOHOME"))
        .await
        .unwrap();
    assert!(!no_home.home_tab_enabled);
    assert!(no_home.messages_tab_enabled);

    // 4. `create_canvas`: rejects empty/missing `canvas_id` instead of returning `Ok("")`.
    Mock::given(method("POST"))
        .and(path("/api/conversations.canvases.create"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"ok": true})))
        .expect(1)
        .mount(&server)
        .await;
    let err = api
        .create_canvas(ChannelId::from("C0EMPTY"))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("missing_canvas_id"));

    // 5. `upload_files` with empty slice makes zero HTTP requests and returns empty Vec.
    Mock::given(method("POST"))
        .and(path("/api/files.completeUploadExternal"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"ok": true})))
        .expect(0)
        .mount(&server)
        .await;
    let uploaded = FilesBackend::upload_files(&api, ChannelId::from("C1"), None, None, Vec::new())
        .await
        .unwrap();
    assert!(uploaded.is_empty());

    // 6. `drafts_delete` propagates `AuthExpired` from `draft_token()` lookup (`drafts.list`).
    Mock::given(method("POST"))
        .and(path("/api/drafts.list"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok": false,
            "error": "token_revoked"
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/drafts.delete"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"ok": true})))
        .expect(0)
        .mount(&server)
        .await;
    let err = api
        .drafts_delete(&slackless_core::api::DraftHandle {
            id: "Dr01".into(),
            last_updated_ts: None,
        })
        .await
        .unwrap_err();
    assert!(err.is_auth_expired());

    // 7. `channel_memberships` paginates across cursors and `latest_message` returns None on empty.
    Mock::given(method("POST"))
        .and(path("/api/users.conversations"))
        .and(body_string_contains("cursor=page2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok": true,
            "channels": [{ "id": "C2", "name": "two", "is_channel": true, "is_member": true }],
            "response_metadata": { "next_cursor": "" }
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/users.conversations"))
        .and(body_string_contains("limit=1000"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok": true,
            "channels": [{ "id": "C1", "name": "one", "is_channel": true, "is_member": true }],
            "response_metadata": { "next_cursor": "page2" }
        })))
        .up_to_n_times(1)
        .expect(1)
        .mount(&server)
        .await;
    let all = api.channel_memberships().await.unwrap();
    assert_eq!(all.len(), 2);

    Mock::given(method("POST"))
        .and(path("/api/conversations.history"))
        .and(body_string_contains("channel=C_EMPTY"))
        .and(body_string_contains("limit=1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok": true,
            "messages": []
        })))
        .expect(1)
        .mount(&server)
        .await;
    assert!(
        api.latest_message(ChannelId::from("C_EMPTY"))
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn slack_api_backend_forwards_parameters_and_decodes_responses() {
    use slackless_core::UsersBackend;
    use slackless_core::api::{
        ActionContainer, ActivityEntry, AttachmentActionPayload, AttachmentSuggestionPayload,
        BlockSuggestionsRequest, CanvasAccessLevel, CanvasEditOp, DraftHandle, ListAccessLevel,
        MessageContent, ProfileUpdate, SavedMark, SearchSort,
    };
    use slackless_core::types::{BotId, Presence, UsergroupId};

    let (server, api) = mock_api().await;
    let ch = ChannelId::from("C1");
    let ts = Ts::from("1700000001.000100");
    let team = TeamId::from("T1");
    let u1 = UserId::from("U1");
    let bot = BotId::from("B1");
    let ug = UsergroupId::from("S1");
    let ug_json = json!({"id": "S1", "name": "Eng", "handle": "eng"});
    let ch_json = json!({"ok": true, "channel": {"id": "C1", "name": "eng"}});
    let ok = json!({"ok": true});

    // Mount every endpoint with exact parameter matchers where user arguments matter and
    // `.expect(1..)` so a misrouted endpoint or dropped parameter fails verification on drop.
    let routes: Vec<(&str, &[&str], serde_json::Value)> = vec![
        // Workspace
        (
            "client.userBoot",
            &[],
            json!({"ok": true, "self": {"id": "U1"}, "team": {"id": "T1"}}),
        ),
        (
            "client.counts",
            &[],
            json!({"ok": true, "channels": [{"id": "C1", "has_unreads": true}], "mpims": [], "ims": []}),
        ),
        (
            "users.list",
            &[],
            json!({"ok": true, "members": [{"id": "U1", "name": "ada"}]}),
        ),
        (
            "users.channelSections.list",
            &[],
            json!({"ok": true, "channel_sections": []}),
        ),
        (
            "emoji.list",
            &[],
            json!({"ok": true, "emoji": {"parrot": "https://img/p.gif"}}),
        ),
        ("client.dms", &[], json!({"ok": true, "ims": []})),
        (
            "team.info",
            &["team=T1"],
            json!({"ok": true, "team": {"id": "T1", "name": "Acme"}}),
        ),
        (
            "client.appCommands",
            &[],
            json!({"ok": true, "app_commands": []}),
        ),
        ("auth.revoke", &[], ok.clone()),
        // Channels
        ("conversations.info", &["channel=C1"], ch_json.clone()),
        (
            "conversations.members",
            &["channel=C1"],
            json!({"ok": true, "members": ["U1"]}),
        ),
        ("conversations.leave", &["channel=C1"], ok.clone()),
        ("conversations.join", &["channel=C1"], ch_json.clone()),
        (
            "conversations.setTopic",
            &["channel=C1", "topic=Ship"],
            ch_json.clone(),
        ),
        (
            "conversations.setPurpose",
            &["channel=C1", "purpose=Core"],
            ch_json.clone(),
        ),
        (
            "admin.roles.entity.listAssignments",
            &["entity_id=C1"],
            json!({"ok": true, "role_assignments": []}),
        ),
        (
            "conversations.listPrefs",
            &["channel=C1"],
            json!({"ok": true, "prefs": {"can_thread": {"type": ["everyone"]}}}),
        ),
        (
            "conversations.inviteShared",
            &["channel=C1", "a%40b.com"],
            json!({"ok": true, "invite_id": "I1"}),
        ),
        (
            "conversations.acceptSharedInvite",
            &["invite_id=I1", "channel_name=shared"],
            json!({"ok": true, "invite_id": "I1", "channel_id": "C1"}),
        ),
        (
            "conversations.listConnectInvites",
            &[],
            json!({"ok": true, "invites": []}),
        ),
        (
            "conversations.revokeSharedInvite",
            &["invite_id=I1"],
            ok.clone(),
        ),
        ("conversations.create", &["name=eng"], ch_json.clone()),
        (
            "conversations.rename",
            &["channel=C1", "name=eng2"],
            ch_json.clone(),
        ),
        ("conversations.archive", &["channel=C1"], ok.clone()),
        ("conversations.unarchive", &["channel=C1"], ok.clone()),
        ("admin.conversations.delete", &["channel_id=C1"], ok.clone()),
        (
            "conversations.convertToPrivate",
            &["channel=C1"],
            ch_json.clone(),
        ),
        (
            "conversations.invite",
            &["channel=C1", "users=U1"],
            ch_json.clone(),
        ),
        (
            "users.channelSections.create",
            &["Work"],
            json!({"ok": true, "channel_section_id": "L1"}),
        ),
        ("users.channelSections.set", &["L1", "Work2"], ok.clone()),
        ("users.channelSections.delete", &["L1"], ok.clone()),
        ("conversations.addTab", &["C1", "canvas"], ok.clone()),
        ("conversations.removeTab", &["C1", "T1"], ok.clone()),
        ("conversations.moveTab", &["C1", "T1"], ok.clone()),
        // Messaging
        (
            "chat.postMessage",
            &["C1", "hi"],
            json!({"ok": true, "channel": "C1", "ts": "1700000001.000100"}),
        ),
        (
            "chat.postMessage",
            &["note"],
            json!({"ok": true, "channel": "Fc0CAN", "ts": "1700000001.000100"}),
        ),
        (
            "chat.update",
            &["C1", "1700000001.000100", "hi2"],
            json!({"ok": true, "channel": "C1", "ts": "1700000001.000100"}),
        ),
        (
            "chat.delete",
            &["channel=C1", "ts=1700000001.000100"],
            ok.clone(),
        ),
        ("reactions.add", &["channel=C1", "name=tada"], ok.clone()),
        ("reactions.remove", &["channel=C1", "name=tada"], ok.clone()),
        ("chat.command", &["C1", "shrug"], ok.clone()),
        ("blocks.actions", &["C1", "A1"], ok.clone()),
        ("chat.attachmentAction", &["C1", "cb"], ok.clone()),
        (
            "subscriptions.thread.getView",
            &[],
            json!({"ok": true, "threads": []}),
        ),
        ("activity.feed", &[], json!({"ok": true, "items": []})),
        (
            "messages.list",
            &["C1"],
            json!({"ok": true, "channels": []}),
        ),
        ("activity.markRead", &["k1"], ok.clone()),
        ("activity.markUnread", &["k1"], ok.clone()),
        ("activity.archive", &["k1"], ok.clone()),
        (
            "conversations.mark",
            &["channel=C1", "ts=1700000001.000100"],
            ok.clone(),
        ),
        ("subscriptions.thread.mark", &["channel=C1"], ok.clone()),
        ("users.markAllRead", &[], ok.clone()),
        ("subscriptions.thread.add", &["channel=C1"], ok.clone()),
        ("subscriptions.thread.remove", &["channel=C1"], ok.clone()),
        (
            "pins.list",
            &["channel=C1"],
            json!({"ok": true, "items": []}),
        ),
        (
            "bookmarks.list",
            &["channel=C1"],
            json!({"ok": true, "bookmarks": []}),
        ),
        ("bookmarks.add", &["channel_id=C1", "Docs"], ok.clone()),
        (
            "bookmarks.remove",
            &["channel_id=C1", "bookmark_id=Bk1"],
            ok.clone(),
        ),
        (
            "chat.scheduleMessage",
            &["C1", "later"],
            json!({"ok": true, "channel": "C1", "scheduled_message_id": "Q1", "post_at": 1700009999}),
        ),
        (
            "chat.scheduledMessages.list",
            &[],
            json!({"ok": true, "scheduled_messages": []}),
        ),
        (
            "chat.deleteScheduledMessage",
            &["channel=C1", "scheduled_message_id=Q1"],
            ok.clone(),
        ),
        ("drafts.list", &[], json!({"ok": true, "drafts": []})),
        (
            "drafts.create",
            &["C1"],
            json!({"ok": true, "draft": {"id": "Dr1", "date_created": 1, "last_updated_ts": "1"}}),
        ),
        (
            "drafts.update",
            &["Dr1"],
            json!({"ok": true, "draft": {"id": "Dr1", "last_updated_ts": "2"}}),
        ),
        ("drafts.delete", &["Dr1"], ok.clone()),
        (
            "saved.list",
            &["filter=saved"],
            json!({"ok": true, "saved_items": []}),
        ),
        ("saved.add", &["item_id=C1"], ok.clone()),
        ("saved.add", &["item_id=F1"], ok.clone()),
        ("saved.update", &["item_id=C1"], ok.clone()),
        ("saved.delete", &["item_id=C1"], ok.clone()),
        ("saved.clearCompleted", &[], ok.clone()),
        // Users
        (
            "users.info",
            &["user=U1"],
            json!({"ok": true, "user": {"id": "U1", "name": "ada"}}),
        ),
        (
            "bots.info",
            &["bot=B1"],
            json!({"ok": true, "bot": {"id": "B1", "name": "bot"}}),
        ),
        (
            "users.getPresence",
            &["user=U1"],
            json!({"ok": true, "presence": "active"}),
        ),
        ("presence.set", &["presence=active"], ok.clone()),
        (
            "users.profile.set",
            &[],
            json!({"ok": true, "profile": {"display_name": "Ada"}}),
        ),
        (
            "users.profile.get",
            &["user=U1"],
            json!({"ok": true, "profile": {"display_name": "Ada"}}),
        ),
        (
            "team.profile.get",
            &[],
            json!({"ok": true, "profile": {"fields": [{"id": "Xf1", "label": "Title"}]}}),
        ),
        ("users.setPhoto", &[], ok.clone()),
        ("users.prefs.setNotifications", &[], ok.clone()),
        ("users.prefs.set", &["theme"], ok.clone()),
        (
            "dnd.info",
            &["user=U1"],
            json!({"ok": true, "dnd_enabled": true, "snooze_enabled": false}),
        ),
        (
            "dnd.info",
            &[],
            json!({"ok": true, "dnd_enabled": false, "snooze_enabled": true}),
        ),
        (
            "dnd.setSnooze",
            &["num_minutes=30"],
            json!({"ok": true, "snooze_enabled": true, "snooze_remaining": 1800}),
        ),
        (
            "dnd.endSnooze",
            &[],
            json!({"ok": true, "dnd_enabled": false, "snooze_enabled": false}),
        ),
        (
            "usergroups.create",
            &["name=Eng", "handle=eng"],
            json!({"ok": true, "usergroup": ug_json}),
        ),
        (
            "usergroups.update",
            &["usergroup=S1", "name=Eng"],
            json!({"ok": true, "usergroup": ug_json}),
        ),
        (
            "usergroups.list",
            &[],
            json!({"ok": true, "usergroups": [ug_json]}),
        ),
        (
            "usergroups.disable",
            &["usergroup=S1"],
            json!({"ok": true, "usergroup": ug_json}),
        ),
        (
            "usergroups.enable",
            &["usergroup=S1"],
            json!({"ok": true, "usergroup": ug_json}),
        ),
        (
            "usergroups.users.list",
            &["usergroup=S1"],
            json!({"ok": true, "users": ["U1"]}),
        ),
        (
            "usergroups.users.update",
            &["usergroup=S1", "users=U1"],
            json!({"ok": true, "usergroup": ug_json}),
        ),
        // Files
        ("files.delete", &["file=F1"], ok.clone()),
        ("files.requestPermission", &["F1", "edit"], ok.clone()),
        (
            "files.favorites.list",
            &[],
            json!({"ok": true, "file_ids": ["F1"]}),
        ),
        ("files.favorites.add", &["F1"], ok.clone()),
        (
            "files.collections.list",
            &[],
            json!({"ok": true, "collections": []}),
        ),
        (
            "files.collections.create",
            &["Specs"],
            json!({"ok": true, "collections": []}),
        ),
        ("files.collections.delete", &["Fc1"], ok.clone()),
        (
            "files.recentlyDeleted",
            &[],
            json!({"ok": true, "files": []}),
        ),
        ("files.undelete", &["F1"], ok.clone()),
        // Collab & Huddle
        (
            "search.modules.messages",
            &["query=q"],
            json!({"ok": true, "items": [], "pagination": {"total_count": 0, "page": 1, "page_count": 1}}),
        ),
        (
            "search.modules.files",
            &["query=q"],
            json!({"ok": true, "items": [], "pagination": {"total_count": 0, "page": 1, "page_count": 1}}),
        ),
        ("gif.featured", &[], json!({"ok": true, "gifs": []})),
        ("gif.search", &["cat"], json!({"ok": true, "gifs": []})),
        (
            "canvases.create",
            &["Doc"],
            json!({"ok": true, "canvas_id": "F0CAN"}),
        ),
        ("canvases.edit", &["F0CAN"], ok.clone()),
        ("canvases.delete", &["F0CAN"], ok.clone()),
        ("canvases.access.set", &["F0CAN", "C1"], ok.clone()),
        ("canvases.access.delete", &["F0CAN", "C1"], ok.clone()),
        (
            "conversations.history",
            &["0CAN"],
            json!({"ok": true, "messages": []}),
        ),
        ("quip.thread.archive", &["C1"], ok.clone()),
        ("quip.thread.unarchive", &["C1"], ok.clone()),
        ("quip.thread.archiveAll", &["C1"], ok.clone()),
        (
            "conversations.teamConnections",
            &["C1"],
            json!({"ok": true, "teams": []}),
        ),
        (
            "lists.create",
            &["Tasks"],
            json!({"ok": true, "list_id": "F0LIST"}),
        ),
        (
            "lists.records.list",
            &["F0CAN"],
            json!({"ok": true, "records": []}),
        ),
        (
            "lists.records.create",
            &["F0LIST"],
            json!({"ok": true, "record": {"id": "Rec1", "fields": []}}),
        ),
        ("lists.cells.update", &["F0LIST"], ok.clone()),
        ("lists.records.delete", &["F0LIST", "Rec1"], ok.clone()),
        (
            "lists.addToList",
            &["F0LIST", "C1"],
            json!({"ok": true, "record": {"id": "Rec2"}}),
        ),
        ("lists.records.archive", &["F0LIST", "Rec1"], ok.clone()),
        ("slackLists.access.set", &["F0LIST", "C1"], ok.clone()),
        ("slackLists.access.delete", &["F0LIST", "C1"], ok.clone()),
        (
            "lists.getThreadsForRecord",
            &["F0LIST", "Rec1"],
            json!({"ok": true, "messages": []}),
        ),
        (
            "conversations.replies",
            &["F0LIST-Rec1"],
            json!({"ok": true, "messages": []}),
        ),
        (
            "apps.home.open",
            &["A1"],
            json!({"ok": true, "app_home": {"conversation_id": "D0APP"}}),
        ),
        (
            "workflows.triggers.trip",
            &["Ft1"],
            json!({"ok": true, "is_slow_workflow": false}),
        ),
        (
            "workflows.triggers.info",
            &["Ft1"],
            json!({"ok": true, "trigger": {"id": "Ft1", "name": "Deploy"}}),
        ),
        ("views.submit", &["V1"], ok.clone()),
        ("views.close", &["V1"], ok.clone()),
        (
            "blocks.suggestions",
            &["A1"],
            json!({"ok": true, "options": [{"text": {"type": "plain_text", "text": "One"}, "value": "1"}]}),
        ),
        (
            "chat.attachmentSuggestion",
            &["cb"],
            json!({"ok": true, "options": [{"text": "One", "value": "1"}]}),
        ),
        (
            "dialog.get",
            &["D1"],
            json!({"ok": true, "dialog": {"title": "Confirm", "callback_id": "cb", "elements": []}}),
        ),
        ("dialog.submit", &["D1"], ok.clone()),
        (
            "dialog.selectSuggestion",
            &["D1"],
            json!({"ok": true, "options": [{"label": "One", "value": "1"}]}),
        ),
        ("dialog.notifyCancel", &["D1"], ok.clone()),
        (
            "calls.info",
            &["R1"],
            json!({"ok": true, "call": {"id": "R1", "title": "Standup"}}),
        ),
        ("rooms.notifyMember", &["C1", "U1"], ok.clone()),
        ("screenhero.rooms.rename", &["R1", "Sync"], ok.clone()),
        ("rooms.startTranscription", &["R1"], ok.clone()),
        ("rooms.stopTranscription", &["R1"], ok.clone()),
        ("rooms.inviteResponse", &["C1", "R1", "decline"], ok.clone()),
        ("huddles.update", &["H1", "bg1"], ok.clone()),
    ];
    for (ep, needles, body) in routes {
        let mut mock = Mock::given(method("POST")).and(path(format!("/api/{ep}")));
        for needle in needles {
            mock = mock.and(body_string_contains(*needle));
        }
        mock.respond_with(ResponseTemplate::new(200).set_body_json(body))
            .expect(1..)
            .mount(&server)
            .await;
    }
    Mock::given(method("GET"))
        .and(path("/canvas.html"))
        .respond_with(ResponseTemplate::new(200).set_body_string("<h1>Hello</h1>"))
        .expect(1..)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/files.info"))
        .and(body_string_contains("file=F0CAN"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok": true,
            "file": {
                "id": "F0CAN",
                "title": "Plan",
                "url_private": format!("{}/canvas.html", server.uri()),
                "list_metadata": {"schema": []}
            }
        })))
        .expect(1..)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/rooms.join"))
        .and(body_string_contains("C1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok": true,
            "call": {
                "call_id": "R1",
                "huddle": {"media_backend_type": "free_willy"},
                "free_willy": {
                    "meeting": {"MeetingId": "M1", "MediaPlacement": {"SignalingUrl": "wss://x", "AudioHostUrl": "1.2.3.4:3478", "TurnControlUrl": "https://t"}},
                    "attendee": {"AttendeeId": "A1", "ExternalUserId": "U1", "JoinToken": "J1"}
                }
            }
        })))
        .expect(1)
        .mount(&server)
        .await;

    // Workspace
    assert_eq!(
        WorkspaceBackend::user_boot(&api)
            .await
            .unwrap()
            .team
            .unwrap()
            .id,
        team
    );
    assert_eq!(
        WorkspaceBackend::counts(&api).await.unwrap().channels.len(),
        1
    );
    assert_eq!(WorkspaceBackend::users(&api).await.unwrap().len(), 1);
    assert!(
        WorkspaceBackend::channel_sections(&api)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        WorkspaceBackend::custom_emoji(&api)
            .await
            .unwrap()
            .get("parrot")
            .map(String::as_str),
        Some("https://img/p.gif")
    );
    assert!(WorkspaceBackend::dm_list(&api).await.unwrap().is_empty());
    assert_eq!(
        WorkspaceBackend::team_info(&api, team.clone())
            .await
            .unwrap()
            .name,
        "Acme"
    );
    assert!(
        WorkspaceBackend::app_commands(&api)
            .await
            .unwrap()
            .is_empty()
    );
    WorkspaceBackend::auth_revoke(&api).await.unwrap();

    // Channels
    assert_eq!(
        ChannelsBackend::conversation_info(&api, ch.clone())
            .await
            .unwrap()
            .id,
        ch
    );
    assert_eq!(
        ChannelsBackend::conversation_members(&api, ch.clone())
            .await
            .unwrap(),
        vec![u1.clone()]
    );
    ChannelsBackend::leave_conversation(&api, ch.clone())
        .await
        .unwrap();
    assert_eq!(
        ChannelsBackend::join_conversation(&api, ch.clone())
            .await
            .unwrap()
            .id,
        ch
    );
    assert_eq!(
        ChannelsBackend::set_topic(&api, ch.clone(), "Ship".into())
            .await
            .unwrap()
            .id,
        ch
    );
    assert_eq!(
        ChannelsBackend::set_purpose(&api, ch.clone(), "Core".into())
            .await
            .unwrap()
            .id,
        ch
    );
    assert!(
        ChannelsBackend::channel_managers(&api, ch.clone())
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        ChannelsBackend::channel_prefs(&api, ch.clone())
            .await
            .unwrap()
            .can_thread
            .is_some()
    );
    assert_eq!(
        ChannelsBackend::invite_shared_channel(&api, ch.clone(), "a@b.com".into(), true)
            .await
            .unwrap()
            .invite_id,
        "I1"
    );
    assert_eq!(
        ChannelsBackend::accept_shared_invite(&api, "I1".into(), "shared".into(), false)
            .await
            .unwrap()
            .channel_id,
        Some(ch.clone())
    );
    assert!(
        ChannelsBackend::list_connect_invites(&api, 10)
            .await
            .unwrap()
            .is_empty()
    );
    ChannelsBackend::revoke_shared_invite(&api, "I1".into())
        .await
        .unwrap();
    assert_eq!(
        ChannelsBackend::create_channel(&api, "eng".into(), false)
            .await
            .unwrap()
            .id,
        ch
    );
    assert_eq!(
        ChannelsBackend::rename_channel(&api, ch.clone(), "eng2".into())
            .await
            .unwrap()
            .id,
        ch
    );
    ChannelsBackend::archive_channel(&api, ch.clone())
        .await
        .unwrap();
    ChannelsBackend::unarchive_channel(&api, ch.clone())
        .await
        .unwrap();
    ChannelsBackend::delete_channel(&api, ch.clone())
        .await
        .unwrap();
    assert_eq!(
        ChannelsBackend::convert_channel_to_private(&api, ch.clone())
            .await
            .unwrap()
            .id,
        ch
    );
    assert_eq!(
        ChannelsBackend::invite_to_channel(&api, ch.clone(), vec![u1.clone()])
            .await
            .unwrap()
            .id,
        ch
    );
    assert_eq!(
        ChannelsBackend::invite_to_channel_force(&api, ch.clone(), vec![u1.clone()], true)
            .await
            .unwrap()
            .id,
        ch
    );
    assert_eq!(
        ChannelsBackend::create_section(&api, "Work".into())
            .await
            .unwrap()
            .channel_section_id,
        "L1"
    );
    ChannelsBackend::rename_section(&api, "L1".into(), "Work2".into(), "".into())
        .await
        .unwrap();
    ChannelsBackend::delete_section(&api, "L1".into())
        .await
        .unwrap();
    ChannelsBackend::add_conversation_tab(&api, ch.clone(), "canvas".into(), Some("Notes".into()))
        .await
        .unwrap();
    ChannelsBackend::remove_conversation_tab(&api, ch.clone(), "T1".into())
        .await
        .unwrap();
    ChannelsBackend::move_conversation_tab(&api, ch.clone(), "T1".into(), None)
        .await
        .unwrap();

    // Messaging
    let container = ActionContainer {
        channel: ch.clone(),
        message_ts: ts.clone(),
        attachment_id: None,
        is_ephemeral: false,
        view_id: None,
    };
    let att_payload = AttachmentActionPayload {
        channel: ch.clone(),
        message_ts: ts.clone(),
        attachment_id: "1".into(),
        callback_id: "cb".into(),
        is_ephemeral: false,
        action: json!({"name": "ok", "type": "button"}),
    };
    let entry = ActivityEntry {
        feed_ts: ts.clone(),
        kind: "mention".into(),
        key: "k1".into(),
    };
    assert_eq!(
        MessagingBackend::post_message(
            &api,
            ch.clone(),
            MessageContent::plain("hi"),
            None,
            false,
            None
        )
        .await
        .unwrap()
        .ts,
        ts
    );
    assert_eq!(
        MessagingBackend::update_message(
            &api,
            ch.clone(),
            ts.clone(),
            MessageContent::plain("hi2")
        )
        .await
        .unwrap()
        .ts,
        ts
    );
    MessagingBackend::delete_message(&api, ch.clone(), ts.clone())
        .await
        .unwrap();
    MessagingBackend::add_reaction(&api, ch.clone(), ts.clone(), "tada".into())
        .await
        .unwrap();
    MessagingBackend::remove_reaction(&api, ch.clone(), ts.clone(), "tada".into())
        .await
        .unwrap();
    MessagingBackend::run_command(
        &api,
        ch.clone(),
        "/shrug".into(),
        "".into(),
        None,
        team.clone(),
    )
    .await
    .unwrap();
    assert!(
        MessagingBackend::run_command_for_app(
            &api,
            ch.clone(),
            "/shrug".into(),
            "".into(),
            None,
            team.clone(),
            None
        )
        .await
        .unwrap()
        .text
        .is_none()
    );
    assert!(
        MessagingBackend::run_command_with_token(
            &api,
            (ch.clone(), None, team.clone()),
            ("/shrug".into(), "".into(), None),
            "tok".into()
        )
        .await
        .unwrap()
        .text
        .is_none()
    );
    MessagingBackend::block_action(
        &api,
        bot.clone(),
        "A1".into(),
        team.clone(),
        json!({"action_id": "a"}),
        container.clone(),
    )
    .await
    .unwrap();
    MessagingBackend::block_action_with_token(
        &api,
        bot.clone(),
        "A1".into(),
        team.clone(),
        json!({"action_id": "a"}),
        container.clone(),
        "tok".into(),
    )
    .await
    .unwrap();
    MessagingBackend::attachment_action(&api, bot.clone(), att_payload.clone())
        .await
        .unwrap();
    MessagingBackend::attachment_action_with_token(&api, bot.clone(), att_payload, "tok".into())
        .await
        .unwrap();
    assert!(
        MessagingBackend::threads_view(&api)
            .await
            .unwrap()
            .threads
            .is_empty()
    );
    assert!(
        MessagingBackend::activity_feed(&api, None, slackless_api::ActivityFeedFilter::default())
            .await
            .unwrap()
            .items
            .is_empty()
    );
    assert!(
        MessagingBackend::messages_list(&api, vec![(ch.clone(), vec![ts.clone()])])
            .await
            .unwrap()
            .is_empty()
    );
    MessagingBackend::activity_mark_read(&api, vec![entry.clone()])
        .await
        .unwrap();
    MessagingBackend::activity_mark_unread(&api, vec![entry.clone()])
        .await
        .unwrap();
    MessagingBackend::activity_archive(&api, vec![entry])
        .await
        .unwrap();
    MessagingBackend::mark_read(&api, ch.clone(), ts.clone())
        .await
        .unwrap();
    MessagingBackend::mark_thread_read(&api, ch.clone(), ts.clone(), ts.clone())
        .await
        .unwrap();
    MessagingBackend::mark_all_read(&api).await.unwrap();
    MessagingBackend::set_thread_subscribed(&api, ch.clone(), ts.clone(), ts.clone(), true)
        .await
        .unwrap();
    MessagingBackend::set_thread_subscribed(&api, ch.clone(), ts.clone(), ts.clone(), false)
        .await
        .unwrap();
    assert!(
        MessagingBackend::pins(&api, ch.clone())
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        MessagingBackend::bookmarks(&api, ch.clone())
            .await
            .unwrap()
            .is_empty()
    );
    MessagingBackend::add_bookmark(
        &api,
        ch.clone(),
        "Docs".into(),
        "https://example.com".into(),
    )
    .await
    .unwrap();
    MessagingBackend::add_bookmark_in_folder(
        &api,
        ch.clone(),
        "Docs".into(),
        "https://example.com".into(),
        "BkF1".into(),
    )
    .await
    .unwrap();
    MessagingBackend::remove_bookmark(&api, ch.clone(), "Bk1".into())
        .await
        .unwrap();
    assert_eq!(
        MessagingBackend::schedule_message(
            &api,
            ch.clone(),
            1700009999,
            MessageContent::plain("later"),
            None
        )
        .await
        .unwrap()
        .scheduled_message_id,
        "Q1"
    );
    assert!(
        MessagingBackend::scheduled_messages(&api)
            .await
            .unwrap()
            .is_empty()
    );
    MessagingBackend::delete_scheduled_message(&api, ch.clone(), "Q1".into())
        .await
        .unwrap();
    assert!(
        MessagingBackend::drafts_list(&api)
            .await
            .unwrap()
            .is_empty()
    );
    let created_draft = MessagingBackend::drafts_create(
        &api,
        ch.clone(),
        vec![Block::from(RichTextBlock::plain_text("hi"))],
    )
    .await
    .unwrap()
    .expect("draft");
    assert_eq!(
        MessagingBackend::drafts_update(
            &api,
            created_draft,
            ch.clone(),
            vec![Block::from(RichTextBlock::plain_text("hi2"))],
        )
        .await
        .unwrap()
        .id,
        "Dr1"
    );
    MessagingBackend::drafts_delete(
        &api,
        DraftHandle {
            id: "Dr1".into(),
            last_updated_ts: Some("2".into()),
        },
    )
    .await
    .unwrap();
    assert!(
        MessagingBackend::saved_list(&api, "saved")
            .await
            .unwrap()
            .is_empty()
    );
    MessagingBackend::saved_add(&api, ch.clone(), ts.clone(), None)
        .await
        .unwrap();
    MessagingBackend::saved_update(
        &api,
        ch.clone(),
        ts.clone(),
        Some(SavedMark::Completed),
        None,
    )
    .await
    .unwrap();
    MessagingBackend::saved_delete(&api, ch.clone(), ts.clone())
        .await
        .unwrap();
    MessagingBackend::saved_clear_completed(&api).await.unwrap();
    MessagingBackend::save_file(&api, "F1".into(), None)
        .await
        .unwrap();

    // Users
    assert_eq!(
        UsersBackend::user_info(&api, u1.clone()).await.unwrap().id,
        u1
    );
    assert_eq!(
        UsersBackend::bot_info(&api, bot.clone())
            .await
            .unwrap()
            .name,
        "bot"
    );
    assert_eq!(
        UsersBackend::user_presence(&api, u1.clone())
            .await
            .unwrap()
            .presence,
        Presence::Active
    );
    UsersBackend::set_presence(&api, false).await.unwrap();
    assert_eq!(
        UsersBackend::update_profile(&api, ProfileUpdate::default())
            .await
            .unwrap()
            .display_name
            .as_deref(),
        Some("Ada")
    );
    assert_eq!(
        UsersBackend::user_profile(&api, u1.clone())
            .await
            .unwrap()
            .display_name
            .as_deref(),
        Some("Ada")
    );
    assert_eq!(
        UsersBackend::team_profile_fields(&api)
            .await
            .unwrap()
            .get("Xf1")
            .map(String::as_str),
        Some("Title")
    );
    assert_eq!(
        UsersBackend::team_profile_field_defs(&api)
            .await
            .unwrap()
            .len(),
        1
    );
    UsersBackend::users_set_photo(&api, "a.png".into(), vec![0x89, 0x50])
        .await
        .unwrap();
    UsersBackend::set_notification_pref(&api, ch.clone(), "muted", "true")
        .await
        .unwrap();
    UsersBackend::set_global_notification_pref(
        &api,
        "all_notifications".into(),
        "true".into(),
        true,
    )
    .await
    .unwrap();
    UsersBackend::set_user_pref(&api, "theme".into(), "dark".into())
        .await
        .unwrap();
    assert!(
        UsersBackend::dnd_info(&api, u1.clone())
            .await
            .unwrap()
            .dnd_enabled
    );
    assert!(
        UsersBackend::self_dnd_info(&api)
            .await
            .unwrap()
            .snooze_enabled
    );
    assert!(
        UsersBackend::set_dnd_snooze(&api, 30)
            .await
            .unwrap()
            .snooze_enabled
    );
    assert!(
        !UsersBackend::end_dnd_snooze(&api)
            .await
            .unwrap()
            .snooze_enabled
    );
    assert_eq!(
        UsersBackend::create_usergroup(&api, "Eng".into(), "eng".into(), "".into(), vec![])
            .await
            .unwrap()
            .handle,
        "eng"
    );
    assert_eq!(
        UsersBackend::update_usergroup(
            &api,
            "S1".into(),
            "Eng".into(),
            "eng".into(),
            "".into(),
            None
        )
        .await
        .unwrap()
        .handle,
        "eng"
    );
    assert_eq!(UsersBackend::usergroups(&api).await.unwrap().len(), 1);
    assert_eq!(
        UsersBackend::disable_usergroup(&api, ug.clone())
            .await
            .unwrap()
            .id,
        ug
    );
    assert_eq!(
        UsersBackend::enable_usergroup(&api, ug.clone())
            .await
            .unwrap()
            .id,
        ug
    );
    assert_eq!(
        UsersBackend::usergroup_users(&api, ug.clone())
            .await
            .unwrap(),
        vec![u1.clone()]
    );
    assert_eq!(
        UsersBackend::update_usergroup_users(&api, ug, vec![u1.clone()])
            .await
            .unwrap()
            .handle,
        "eng"
    );

    // Files
    FilesBackend::delete_file(&api, "F1".into()).await.unwrap();
    FilesBackend::files_request_permission(&api, "F1".into(), "edit".into())
        .await
        .unwrap();
    assert_eq!(
        FilesBackend::files_favorites_list(&api).await.unwrap(),
        vec!["F1"]
    );
    FilesBackend::files_favorites_set(&api, "F1".into(), None, true)
        .await
        .unwrap();
    assert!(
        FilesBackend::files_collections_list(&api)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        FilesBackend::files_collections_create(&api, "Specs".into(), None)
            .await
            .unwrap()
            .is_empty()
    );
    FilesBackend::files_collections_delete(&api, "Fc1".into())
        .await
        .unwrap();
    assert!(
        FilesBackend::files_recently_deleted(&api)
            .await
            .unwrap()
            .is_empty()
    );
    FilesBackend::files_undelete(&api, "F1".into())
        .await
        .unwrap();

    // Collab & Huddle
    assert_eq!(
        CollabBackend::search_remote_messages(&api, "q".into(), SearchSort::Score, 1, false)
            .await
            .unwrap()
            .page,
        1
    );
    assert_eq!(
        CollabBackend::search_remote_files(&api, "q".into(), SearchSort::Timestamp, 1)
            .await
            .unwrap()
            .page,
        1
    );
    assert!(
        CollabBackend::gif_featured(&api, 10)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        CollabBackend::gif_search(&api, "cat".into(), 10)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        CollabBackend::fetch_canvas_html(&api, "F0CAN".into())
            .await
            .unwrap()
            .1,
        "<h1>Hello</h1>"
    );
    assert_eq!(
        CollabBackend::fetch_canvas_with_meta(&api, "F0CAN".into())
            .await
            .unwrap()
            .0
            .title,
        "Plan"
    );
    assert_eq!(
        CollabBackend::canvases_create(&api, Some("Doc".into()), None, None)
            .await
            .unwrap()
            .canvas_id,
        "F0CAN"
    );
    CollabBackend::canvases_edit(
        &api,
        "F0CAN".into(),
        CanvasEditOp::InsertAtEnd {
            markdown: "x".into(),
        },
    )
    .await
    .unwrap();
    CollabBackend::canvases_delete(&api, "F0CAN".into())
        .await
        .unwrap();
    CollabBackend::canvases_access_set(
        &api,
        "F0CAN".into(),
        CanvasAccessLevel::Write,
        vec![ch.clone()],
        vec![],
    )
    .await
    .unwrap();
    CollabBackend::canvases_access_delete(&api, "F0CAN".into(), vec![ch.clone()], vec![])
        .await
        .unwrap();
    assert!(
        CollabBackend::canvas_comments_list(&api, "F0CAN".into())
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        CollabBackend::canvas_comment_post(&api, "F0CAN".into(), "note".into(), None)
            .await
            .unwrap()
            .ts,
        ts
    );
    CollabBackend::quip_thread_archive(&api, ch.clone(), ts.clone())
        .await
        .unwrap();
    CollabBackend::quip_thread_unarchive(&api, ch.clone(), ts.clone())
        .await
        .unwrap();
    CollabBackend::quip_thread_archive_all(&api, ch.clone())
        .await
        .unwrap();
    assert_eq!(
        CollabBackend::fetch_list(&api, "F0CAN".into())
            .await
            .unwrap()
            .title,
        "Plan"
    );
    assert_eq!(
        CollabBackend::fetch_list_with_meta(&api, "F0CAN".into())
            .await
            .unwrap()
            .1
            .title,
        "Plan"
    );
    assert!(
        CollabBackend::team_connections(&api, ch.clone())
            .await
            .unwrap()
            .connections
            .is_empty()
    );
    assert_eq!(
        CollabBackend::lists_create(&api, "Tasks".into(), None, None)
            .await
            .unwrap(),
        "F0LIST"
    );
    assert_eq!(
        CollabBackend::lists_records_create(&api, "F0LIST".into(), vec![])
            .await
            .unwrap()
            .id,
        "Rec1"
    );
    CollabBackend::lists_cells_update(&api, "F0LIST".into(), "Rec1".into(), vec![])
        .await
        .unwrap();
    CollabBackend::lists_records_delete(&api, "F0LIST".into(), "Rec1".into())
        .await
        .unwrap();
    assert_eq!(
        CollabBackend::lists_add_to_list(&api, "F0LIST".into(), ch.clone(), ts.clone())
            .await
            .unwrap(),
        "Rec2"
    );
    CollabBackend::lists_records_archive(&api, "F0LIST".into(), "Rec1".into())
        .await
        .unwrap();
    CollabBackend::lists_access_set(
        &api,
        "F0LIST".into(),
        ListAccessLevel::Write,
        vec![ch.clone()],
        vec![],
    )
    .await
    .unwrap();
    CollabBackend::lists_access_delete(&api, "F0LIST".into(), vec![ch.clone()], vec![])
        .await
        .unwrap();
    assert!(
        CollabBackend::lists_get_threads_for_record(&api, "F0LIST".into(), "Rec1".into())
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        CollabBackend::open_app_home(&api, "A1".into(), "T1".into())
            .await
            .unwrap(),
        Some(ChannelId::from("D0APP"))
    );
    assert!(
        !CollabBackend::trip_workflow_trigger(
            &api,
            "https://slack.com/shortcuts/Ft1/abc".into(),
            json!({})
        )
        .await
        .unwrap()
        .is_slow_workflow
    );
    assert_eq!(
        CollabBackend::workflow_trigger_info(&api, "Ft1".into())
            .await
            .unwrap()
            .trigger_id,
        "Ft1"
    );
    assert!(matches!(
        CollabBackend::views_submit(&api, "V1".into(), None, json!({}))
            .await
            .unwrap(),
        slackless_core::api::ViewSubmitResponse::Close
    ));
    CollabBackend::views_close(&api, "V1".into(), None, None)
        .await
        .unwrap();
    assert_eq!(
        CollabBackend::block_suggestions(
            &api,
            BlockSuggestionsRequest {
                bot: &bot,
                app_id: "A1",
                team: &team,
                action_id: "a",
                block_id: "b",
                value: "o",
                container: &container
            }
        )
        .await
        .unwrap(),
        vec![("One".to_owned(), "1".to_owned())]
    );
    assert_eq!(
        CollabBackend::attachment_suggestions(
            &api,
            bot,
            AttachmentSuggestionPayload {
                channel: ch.clone(),
                message_ts: ts,
                attachment_id: "1".into(),
                callback_id: "cb".into(),
                is_ephemeral: false,
                name: "sel".into(),
                value: "o".into()
            }
        )
        .await
        .unwrap(),
        vec![("One".to_owned(), "1".to_owned())]
    );
    assert_eq!(
        CollabBackend::dialog_get(&api, "D1".into())
            .await
            .unwrap()
            .title,
        "Confirm"
    );
    assert!(matches!(
        CollabBackend::dialog_submit(&api, "D1".into(), json!({}))
            .await
            .unwrap(),
        slackless_core::api::DialogSubmitResponse::Accepted
    ));
    assert_eq!(
        CollabBackend::dialog_select_suggestion(&api, "D1".into(), "sel".into(), "o".into())
            .await
            .unwrap(),
        vec![("One".to_owned(), "1".to_owned())]
    );
    CollabBackend::dialog_notify_cancel(&api, "D1".into())
        .await
        .unwrap();
    assert_eq!(
        CollabBackend::calls_info(&api, "R1".into())
            .await
            .unwrap()
            .title
            .as_deref(),
        Some("Standup")
    );
    assert_eq!(
        HuddleBackend::rooms_join(&api, ch.clone())
            .await
            .unwrap()
            .call_id,
        "R1"
    );
    HuddleBackend::rooms_notify_member(&api, ch.clone(), u1)
        .await
        .unwrap();
    HuddleBackend::rooms_rename(&api, "R1".into(), "Sync".into())
        .await
        .unwrap();
    HuddleBackend::rooms_start_transcription(&api, "R1".into())
        .await
        .unwrap();
    HuddleBackend::rooms_stop_transcription(&api, "R1".into())
        .await
        .unwrap();
    HuddleBackend::rooms_invite_response(&api, ch, "R1".into(), "decline".into())
        .await
        .unwrap();
    HuddleBackend::huddles_update_background(&api, "H1".into(), "bg1".into())
        .await
        .unwrap();
}
