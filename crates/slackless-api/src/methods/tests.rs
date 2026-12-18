use super::*;
use crate::types::ApiResponse;

/// A captured `activity.feed` answer (personal data replaced): one row per modeled type,
/// an unknown type, and a thread entry without its bundle.
const FEED: &str = r#"{
    "ok": true,
    "items": [
        {
            "is_unread": true,
            "is_bot": false,
            "is_archived": false,
            "version": "v2",
            "feed_ts": "1784892914.789649",
            "key": "thread_v2-C0ENG-1784891984.803759",
            "item": {
                "type": "thread_v2",
                "bundle_info": {
                    "unread_count": 3,
                    "payload": {
                        "thread_entry": {
                            "channel_id": "C0ENG",
                            "thread_ts": "1784891984.803759",
                            "latest_ts": "1784893000.000100",
                            "unread_msg_count": 2
                        }
                    }
                }
            }
        },
        {
            "is_unread": false,
            "is_bot": false,
            "feed_ts": "1784891000.000200",
            "key": "at_user-C0ENG-1784891000.000200",
            "item": {
                "type": "at_user",
                "message": {
                    "ts": "1784891000.000200",
                    "channel": "C0ENG",
                    "author_user_id": "U0AUTHOR",
                    "thread_ts": "1784891984.803759",
                    "is_broadcast": false
                }
            }
        },
        {
            "is_unread": false,
            "feed_ts": "1784890000.000300",
            "key": "at_channel-C0ENG-1784890000.000300",
            "item": {
                "type": "at_channel",
                "message": {
                    "ts": "1784890000.000300",
                    "channel": "C0ENG",
                    "author_user_id": "U0AUTHOR",
                    "is_broadcast": true
                }
            }
        },
        {
            "is_unread": true,
            "feed_ts": "1784889000.000400",
            "key": "message_reaction-C0ENG-1784889000.000400",
            "item": {
                "type": "message_reaction",
                "message": {
                    "ts": "1784800000.000400",
                    "channel": "C0ENG",
                    "author_user_id": "U0ME"
                },
                "reaction": { "user": "U0REACTOR", "name": "eyes" }
            }
        },
        {
            "is_unread": true,
            "feed_ts": "1784888000.000500",
            "key": "dm-D0PEER",
            "item": {
                "type": "dm",
                "bundle_info": {
                    "unread_count": 2,
                    "payload": {
                        "dm_entry": {
                            "latest_message": {
                                "ts": "1784888500.000500",
                                "channel": "D0PEER"
                            }
                        }
                    }
                }
            }
        },
        {
            "is_bot": true,
            "is_unread": false,
            "feed_ts": "1784887000.000600",
            "key": "bot_dm_bundle-D0BOT",
            "item": {
                "type": "bot_dm_bundle",
                "bundle_info": {
                    "unread_count": 0,
                    "payload": {
                        "message": {
                            "ts": "1784887000.000600",
                            "channel": "D0BOT"
                        }
                    }
                }
            }
        },
        {
            "is_unread": false,
            "feed_ts": "1784886000.000700",
            "key": "saved_reminder-X0-1784886000.000700",
            "item": {
                "type": "saved_reminder",
                "saved_reminder_payload": { "item_type": "message" }
            }
        }
    ],
    "response_metadata": { "next_cursor": "abc" }
}"#;

#[test]
fn parses_activity_feed_and_skips_unknown_types() {
    let value: Value = serde_json::from_str(FEED).unwrap();
    let resp: ApiResponse<ActivityFeedWire> = ApiResponse::from_value(value).expect("feed parses");
    let next_cursor = resp.next_cursor().map(str::to_owned);
    let feed = ActivityFeed {
        items: resp.data.items.into_iter().filter_map(row).collect(),
        next_cursor,
    };

    assert_eq!(feed.next_cursor.as_deref(), Some("abc"));
    let items = feed.items;
    assert_eq!(items.len(), 6, "the saved_reminder row is skipped");

    let thread = &items[0];
    assert_eq!(thread.kind, ActivityKind::Thread);
    assert!(thread.unread);
    assert_eq!(thread.channel.as_str(), "C0ENG");
    assert_eq!(
        thread.thread_ts.as_ref().map(|ts| ts.as_str()),
        Some("1784891984.803759")
    );
    // Rows show the message at `feed_ts`: the newest from someone else, which your own later
    // reply (`latest_ts`, `latest_message`) does not replace.
    assert_eq!(thread.ts.as_str(), "1784892914.789649");
    assert_eq!(
        thread.count, 3,
        "the bundle's unread count wins over the entry's"
    );
    assert!(thread.message.is_none(), "thread rows hydrate separately");

    let mention = &items[1];
    assert_eq!(mention.kind, ActivityKind::Mention);
    assert_eq!(mention.actor.as_ref().map(|u| u.as_str()), Some("U0AUTHOR"));
    assert_eq!(
        mention.thread_ts.as_ref().map(|ts| ts.as_str()),
        Some("1784891984.803759")
    );

    // The at_channel alias parses into the same mention shape.
    assert_eq!(items[2].kind, ActivityKind::Mention);
    assert!(items[2].thread_ts.is_none());

    let reaction = &items[3];
    assert_eq!(reaction.kind, ActivityKind::Reaction);
    assert_eq!(
        reaction.actor.as_ref().map(|u| u.as_str()),
        Some("U0REACTOR")
    );
    let reaction = reaction.reaction.as_ref().unwrap();
    assert_eq!(
        (
            reaction.name.as_str(),
            reaction.user.as_ref().map(|u| u.as_str())
        ),
        ("eyes", Some("U0REACTOR"))
    );

    let dm = &items[4];
    assert_eq!(dm.kind, ActivityKind::Dm);
    assert_eq!(dm.channel.as_str(), "D0PEER", "the ref carries the channel");
    assert_eq!(dm.ts.as_str(), "1784888000.000500");
    assert!(
        dm.actor.is_none(),
        "the author comes with the hydrated message"
    );
    assert_eq!(dm.count, 2, "the bundle's unread count becomes the pill");
    assert!(dm.message.is_none(), "a bare ref hydrates separately");

    let app = &items[5];
    assert_eq!(app.kind, ActivityKind::App);
    assert_eq!(app.channel.as_str(), "D0BOT");
    assert!(app.message.is_none());
    assert_eq!(app.count, 0);
}

#[test]
fn team_info_wire_parses_the_connected_org_record() {
    let value: Value = serde_json::from_str(
        r#"{
            "ok": true,
            "team": {
                "id": "T0KLARNA",
                "name": "Klarna",
                "domain": "klarna",
                "email_domain": "klarna.com",
                "icon": {
                    "image_default": true,
                    "image_34": "https://a.slack-edge.com/img/avatars-teams/ava_34.png",
                    "image_68": "https://a.slack-edge.com/img/avatars-teams/ava_68.png"
                },
                "avatar_base_url": "https://ca-slack-atl.com/"
            }
        }"#,
    )
    .unwrap();
    let resp: ApiResponse<TeamWire> = ApiResponse::from_value(value).expect("team parses");
    let team = resp.data.team;
    assert_eq!(team.id.as_str(), "T0KLARNA");
    assert_eq!(team.name, "Klarna");
    assert_eq!(team.domain, "klarna");
    assert_eq!(
        team.icon.as_ref().and_then(|icon| icon.get("image_34")),
        Some(&Value::String(
            "https://a.slack-edge.com/img/avatars-teams/ava_34.png".into()
        )),
        "the icon object survives verbatim for the UI to pick a URL from"
    );
    assert!(team.extra.contains_key("avatar_base_url"));
}

#[test]
fn mark_read_entry_keeps_the_keys_type_prefix() {
    let value: Value = serde_json::from_str(FEED).unwrap();
    let resp: ApiResponse<ActivityFeedWire> = ApiResponse::from_value(value).expect("feed parses");
    let next_cursor = resp.next_cursor().map(str::to_owned);
    let items: Vec<ActivityItem> = resp.data.items.into_iter().filter_map(row).collect();
    assert_eq!(next_cursor.as_deref(), Some("abc"));
    let entries: Vec<ActivityEntry> = items.iter().map(ActivityItem::entry).collect();
    assert_eq!(entries[0].kind, "thread_v2");
    assert_eq!(entries[0].key, "thread_v2-C0ENG-1784891984.803759");
    assert_eq!(entries[0].feed_ts.as_str(), "1784892914.789649");
    // An at_channel mention keeps its own type, not at_user.
    assert_eq!(entries[2].kind, "at_channel");
    assert_eq!(entries[5].kind, "bot_dm_bundle");
    // The wire form is the JSON array Slack expects.
    assert_eq!(
        serde_json::to_string(&entries[0]).unwrap(),
        "{\"type\":\"thread_v2\",\"key\":\"thread_v2-C0ENG-1784891984.803759\",\"feed_ts\":\"1784892914.789649\"}"
    );
}

#[test]
fn messages_list_bodies_parse_by_channel() {
    let wire: MessagesListWire = serde_json::from_str(
        r#"{ "messages_data": {
            "C0ENG": { "messages": [
                { "ts": "1784891000.000200", "user": "U0AUTHOR", "text": "hey <@U0ME>" }
            ] },
            "D0PEER": { "messages": [] }
        } }"#,
    )
    .unwrap();
    let bodies: HashMap<ChannelId, Vec<Message>> = wire
        .messages_data
        .into_iter()
        .map(|(channel, entry)| (ChannelId::from(channel.as_str()), entry.messages))
        .collect();
    let eng = &bodies[&ChannelId::from("C0ENG")];
    assert_eq!((eng.len(), eng[0].text.as_str()), (1, "hey <@U0ME>"));
    assert!(bodies[&ChannelId::from("D0PEER")].is_empty());
}

#[test]
fn client_counts_parses_dm_count_and_clears_cleanly() {
    let mut counts: ClientCounts = serde_json::from_str(
        r#"{
            "ims": [{
                "id": "D0PEER",
                "last_read": "1700000100.000100",
                "latest": "1700000200.000100",
                "dm_count": 3
            }]
        }"#,
    )
    .unwrap();
    let dm = &mut counts.ims[0];
    assert_eq!(dm.dm_count, 3);
    assert_eq!(dm.effective_mentions(), 3);
    assert!(dm.is_unread());
    dm.clear_unreads();
    assert!(!dm.is_unread());
    assert_eq!(dm.effective_mentions(), 0);
}

#[test]
fn rooms_join_wire_parses_chime_free_willy_credentials() {
    let wire: RoomsJoinWire = serde_json::from_str(
        r#"{
            "call": {
                "call_id": "R0123456789",
                "free_willy": {
                    "attendee": {
                        "AttendeeId": "att-1",
                        "ExternalUserId": "T1-R0123456789-U1",
                        "JoinToken": "tok-abc",
                        "Capabilities": { "Audio": "SendReceive", "Video": "SendReceive", "Content": "SendReceive" }
                    },
                    "meeting": {
                        "MeetingId": "mtg-1",
                        "ExternalMeetingId": "T1-R0123456789-U1",
                        "MediaRegion": "eu-central-1",
                        "MediaPlacement": {
                            "SignalingUrl": "wss://signal.chime.aws/control/mtg-1",
                            "AudioHostUrl": "host.chime.aws:3478",
                            "TurnControlUrl": "https://turn.chime.aws/v2/turn_sessions"
                        }
                    }
                },
                "huddle": {
                    "id": "R0123456789",
                    "channels": ["C1"],
                    "has_ended": false,
                    "media_backend_type": "free_willy",
                    "participants": ["U1"],
                    "thread_root_ts": "1700000000.000100",
                    "huddle_link": "https://app.slack.com/huddle/T1/C1"
                },
                "canvas": { "root_thread_ts": "1700000000.000100", "thread_channel_id": "C1" }
            }
        }"#,
    )
    .unwrap();
    let call = wire.call.unwrap();
    assert_eq!(call.call_id, "R0123456789");
    let chime = call.free_willy.unwrap();
    assert_eq!(chime.attendee.join_token, "tok-abc");
    assert_eq!(
        chime.meeting.media_placement.signaling_url,
        "wss://signal.chime.aws/control/mtg-1"
    );
    assert!(call.huddle.is_active());
    assert_eq!(
        call.canvas.unwrap().thread_channel_id,
        Some(ChannelId::from("C1"))
    );
}

/// A one-off probe of the live `activity.feed` answer, printed as raw JSON so the
/// parser is built against the real shape (values carry personal data; the shipped
/// fixture replaces them). Run manually with the signed-in session in the app's store;
/// never in CI:
///
/// ```text
/// SLACKLESS_TEST_DOMAIN=myworkspace \
/// SLACKLESS_TEST_XOXC=xoxc-... \
/// SLACKLESS_TEST_COOKIE=xoxd-... \
/// CARGO_BUILD_JOBS=4 direnv exec . cargo test -p slackless-api activity_feed_live \
///     -- --ignored --nocapture
/// ```
#[test]
#[ignore = "probes the live workspace; run manually (see the test docs)"]
fn activity_feed_live() {
    let domain = std::env::var("SLACKLESS_TEST_DOMAIN")
        .expect("set SLACKLESS_TEST_DOMAIN (workspace subdomain without .slack.com)");
    let xoxc = std::env::var("SLACKLESS_TEST_XOXC").expect("set SLACKLESS_TEST_XOXC");
    let cookie = std::env::var("SLACKLESS_TEST_COOKIE").expect("set SLACKLESS_TEST_COOKIE");
    let api = SlackApi::for_workspace(&domain, &xoxc, &cookie).unwrap();

    // Param bisection: which type lists Slack accepts.
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let params: Vec<(&'static str, String)> = vec![
        ("types", ACTIVITY_TYPES.to_owned()),
        ("mode", "chrono_v1".to_owned()),
        ("limit", "50".to_owned()),
        ("is_activity_inbox", "true".to_owned()),
    ];
    let resp = rt
        .block_on(api.call::<Value>(method::ACTIVITY_FEED, params))
        .unwrap();
    println!("{}", serde_json::to_string_pretty(&resp.data).unwrap());

    // messages.list hydration of the first few rows.
    let feed = rt
        .block_on(api.activity_feed(10, None, &ActivityFeedFilter::default()))
        .unwrap();
    let ids: Vec<(ChannelId, Vec<Ts>)> = feed
        .items
        .iter()
        .take(6)
        .map(|item| (item.channel.clone(), vec![item.ts.clone()]))
        .collect();
    let bodies = rt.block_on(api.messages_list(&ids)).unwrap();
    println!("hydrated {} channels", bodies.len());
    for (channel, messages) in &bodies {
        println!(
            "{channel}: {} messages, first text {} chars",
            messages.len(),
            messages.first().map(|m| m.text.len()).unwrap_or(0)
        );
    }
}

#[test]
fn parses_gif_featured_and_search_wire_payload() {
    let wire: GifListData = serde_json::from_value(serde_json::json!({
        "gifs": [
            {
                "id": "R7m04yMaGWVeE",
                "content_description": "Will Smith Mib GIF",
                "url": "https://giphy.com/gifs/will-smith-R7m04yMaGWVeE",
                "media_formats": {
                    "tinygif": { "url": "https://media2.giphy.com/media/R7m04yMaGWVeE/200w.webp" },
                    "tinygifpreview": { "url": "https://media2.giphy.com/media/R7m04yMaGWVeE/200w_s.gif" },
                    "gif": { "url": "https://media2.giphy.com/media/R7m04yMaGWVeE/giphy.webp" }
                }
            },
            {
                "id": "empty_should_skip",
                "content_description": "",
                "url": "",
                "media_formats": {}
            }
        ]
    }))
    .unwrap();
    let parsed = parse_gif_list(wire);
    assert_eq!(parsed.len(), 1);
    assert_eq!(parsed[0].id, "R7m04yMaGWVeE");
    assert_eq!(parsed[0].title, "Will Smith Mib GIF");
    assert_eq!(
        parsed[0].still_url,
        "https://media2.giphy.com/media/R7m04yMaGWVeE/200w_s.gif"
    );
    assert_eq!(
        parsed[0].preview_url,
        "https://media2.giphy.com/media/R7m04yMaGWVeE/200w.webp"
    );
    assert_eq!(
        parsed[0].url,
        "https://giphy.com/gifs/will-smith-R7m04yMaGWVeE"
    );
    let attachment = parsed[0].to_attachment();
    assert_eq!(
        serde_json::to_value(&attachment).unwrap(),
        serde_json::json!({
            "fallback": "shared a GIF",
            "blocks": [{
                "type": "image",
                "image_url": "https://media2.giphy.com/media/R7m04yMaGWVeE/200w.webp",
                "alt_text": "Will Smith Mib GIF",
                "title": {
                    "type": "plain_text",
                    "text": "GIF",
                    "emoji": true
                }
            }]
        })
    );
}

#[test]
fn parses_saved_list_wire_payload() {
    let wire: SavedListWire = serde_json::from_value(serde_json::json!({
        "saved_items": [
            {
                "item_id": "C01",
                "item_type": "message",
                "ts": "1700000001.000100",
                "date_created": 1700000010,
                "date_due": 1700003600,
                "date_completed": 0,
                "is_archived": false,
                "todo_state": "to_do"
            },
            {
                "item_id": "C02",
                "item_type": "message",
                "ts": "1700000002.000200",
                "date_completed": 1700001000,
                "is_archived": false,
                "todo_state": "completed"
            },
            {
                "item_id": "C03",
                "item_type": "message",
                "ts": "1700000003.000300",
                "is_archived": true
            },
            {
                "item_id": "F04",
                "item_type": "file",
                "ts": ""
            }
        ]
    }))
    .unwrap();
    let parsed = parse_saved_list(wire, "saved");
    assert_eq!(parsed.len(), 4);
    assert_eq!(parsed[0].channel.as_str(), "C01");
    assert_eq!(parsed[0].state, SavedItemState::InProgress);
    assert_eq!(parsed[0].date_due, Some(1700003600));
    assert_eq!(parsed[1].state, SavedItemState::Completed);
    assert_eq!(parsed[1].date_due, None);
    assert_eq!(parsed[2].state, SavedItemState::Archived);
    assert_eq!(parsed[3].channel.as_str(), "F04");
    assert_eq!(parsed[3].ts.as_str(), "");
}

/// Any one archive signal makes a saved item archived and any one completion signal makes it
/// completed: Slack sets different fields depending on the client that changed the item.
#[test]
fn saved_item_state_follows_any_one_archive_or_completion_signal() {
    for (fields, filter, expected) in [
        (
            serde_json::json!({ "state": "archived" }),
            "saved",
            SavedItemState::Archived,
        ),
        (serde_json::json!({}), "archived", SavedItemState::Archived),
        (
            serde_json::json!({ "date_completed": 1_700_001_000 }),
            "saved",
            SavedItemState::Completed,
        ),
        (
            serde_json::json!({ "todo_state": "completed" }),
            "saved",
            SavedItemState::Completed,
        ),
        (serde_json::json!({}), "saved", SavedItemState::InProgress),
    ] {
        let label = format!("{fields} under {filter}");
        let mut item = fields;
        item["item_id"] = "C01".into();
        item["ts"] = "1700000001.000100".into();
        let wire: SavedListWire =
            serde_json::from_value(serde_json::json!({ "saved_items": [item] })).unwrap();
        assert_eq!(parse_saved_list(wire, filter)[0].state, expected, "{label}");
    }
}

#[test]
fn parses_client_app_commands_wire_payload() {
    let wire: AppCommandsWire = serde_json::from_value(serde_json::json!({
        "commands": [
            {
                "name": "/linear",
                "type": "app",
                "app": "AEMQ3Q4F4",
                "app_name": "Linear",
                "desc": "Create new issue on Linear",
                "usage": "issue title (optional) "
            },
            {
                "name": "/giphy",
                "type": "service",
                "service_name": "Giphy",
                "desc": "Post a random gif to channel",
                "usage": "[text]"
            },
            {
                "name": "/dm",
                "alias_of": "/msg",
                "type": "core"
            }
        ]
    }))
    .unwrap();
    let parsed = parse_app_commands(wire);
    assert_eq!(parsed.len(), 3);
    assert_eq!(parsed[0].name, "linear");
    assert_eq!(parsed[0].app_name.as_deref(), Some("Linear"));
    assert_eq!(parsed[0].usage, "issue title (optional)");
    assert_eq!(parsed[1].app_name.as_deref(), Some("Giphy"));
    assert_eq!(parsed[2].description, "Alias for /msg");
}

#[test]
fn parse_app_commands_preserves_duplicates_across_distinct_apps() {
    let wire: AppCommandsWire = serde_json::from_value(serde_json::json!({
        "commands": [
            {
                "name": "/deploy",
                "app": "A0RELEASE",
                "app_name": "ReleaseBot",
                "desc": "Deploy via ReleaseBot",
                "usage": "<env>"
            },
            {
                "name": "/deploy",
                "app": "A0DEPLOYHQ",
                "app_name": "DeployHQ",
                "desc": "Deploy via DeployHQ",
                "usage": "<service>"
            },
            {
                "name": "/deploy",
                "app": "A0RELEASE",
                "app_name": "ReleaseBot",
                "desc": "Exact duplicate ignored"
            },
            { "name": "/status", "app": "A0JIRA" },
            { "name": "/status", "app": "A0LINEAR" }
        ]
    }))
    .expect("valid app commands json");
    let parsed = parse_app_commands(wire);
    assert_eq!(parsed.len(), 4);
    assert_eq!(parsed[0].app_name.as_deref(), Some("ReleaseBot"));
    assert_eq!(parsed[0].app_id.as_deref(), Some("A0RELEASE"));
    assert_eq!(parsed[1].app_name.as_deref(), Some("DeployHQ"));
    assert_eq!(parsed[1].app_id.as_deref(), Some("A0DEPLOYHQ"));
    // Apps known only by id are told apart too.
    let status_apps: Vec<_> = parsed[2..].iter().map(|c| c.app_id.as_deref()).collect();
    assert_eq!(status_apps, [Some("A0JIRA"), Some("A0LINEAR")]);
}

#[test]
fn parses_team_profile_fields_with_scim_and_admin_lock_flags() {
    let wire: TeamProfileWire = serde_json::from_value(serde_json::json!({
        "profile": {
            "fields": [
                {
                    "id": "Xf01",
                    "label": "Title",
                    "field_name": "title",
                    "options": { "is_scim": true }
                },
                {
                    "id": "Xf02",
                    "label": "Department",
                    "permissions": { "ui": false }
                },
                {
                    "id": "Xf03",
                    "label": "Pronouns",
                    "field_name": "pronouns",
                    "is_locked": false
                },
                {
                    "id": "Xf04",
                    "label": "Phone",
                    "field_name": "phone",
                    "options": { "is_protected": true }
                }
            ]
        }
    }))
    .expect("valid team profile wire");
    let fields = parse_team_profile_fields(wire);
    assert_eq!(fields.len(), 4);
    assert!(fields[0].is_locked);
    assert!(
        fields[0]
            .lock_reason
            .as_deref()
            .is_some_and(|r| r.contains("SCIM"))
    );
    assert!(fields[1].is_locked);
    assert!(
        fields[1]
            .lock_reason
            .as_deref()
            .is_some_and(|r| r.contains("admin"))
    );
    assert!(!fields[2].is_locked);
    assert_eq!(fields[2].lock_reason, None);
    assert!(fields[3].is_locked);
    assert_eq!(fields[3].field_name.as_deref(), Some("phone"));
}

#[test]
fn parses_chat_command_inline_response() {
    let empty: CommandResponse =
        serde_json::from_value(serde_json::json!({})).expect("empty response");
    assert_eq!(empty.response_type, None);
    assert_eq!(empty.text, None);

    let inline: CommandResponse = serde_json::from_value(serde_json::json!({
        "response_type": "in_channel",
        "text": "Deployed v1.2.3 to prod"
    }))
    .expect("inline response");
    assert_eq!(inline.response_type.as_deref(), Some("in_channel"));
    assert_eq!(inline.text.as_deref(), Some("Deployed v1.2.3 to prod"));
}

#[test]
fn parses_search_modules_messages_and_files_and_sparse_profile_update() {
    let msg_wire: SearchModulesMessagesWire = serde_json::from_value(serde_json::json!({
        "pagination": { "total_count": 42, "page": 1, "page_count": 3 },
        "items": [
            {
                "channel": { "id": "C01", "name": "general" },
                "messages": [
                    { "ts": "1700000001.000100", "user": "U01", "text": "hello \u{e000}deploy\u{e001} ok" },
                    { "ts": "1700000002.000200", "user": "U01", "text": "rolled back the \u{e000}deploy" }
                ]
            }
        ]
    }))
    .unwrap();
    let page = parse_search_modules_messages(msg_wire);
    assert_eq!(page.total, 42);
    assert_eq!(page.page_count, 3);
    assert_eq!(page.hits.len(), 2);
    assert_eq!(page.hits[0].channel.as_str(), "C01");
    assert_eq!(page.hits[0].channel_name.as_deref(), Some("general"));
    assert_eq!(page.hits[0].message.text, "hello deploy ok");
    // An extract cut off inside a highlight still loses its marker.
    assert_eq!(page.hits[1].message.text, "rolled back the deploy");

    let file_wire: SearchModulesFilesWire = serde_json::from_value(serde_json::json!({
        "pagination": { "total_count": 1, "page": 1, "page_count": 1 },
        "items": [
            { "id": "F01", "name": "plan.pdf", "title": "Q4 Plan", "mimetype": "application/pdf", "size": 1024 }
        ]
    }))
    .unwrap();
    let files = parse_search_modules_files(file_wire);
    assert_eq!(files.total, 1);
    assert_eq!(files.files.len(), 1);
    assert_eq!(files.files[0].id.as_str(), "F01");

    let update = ProfileUpdate {
        status_text: Some("In a meeting".into()),
        status_emoji: Some(":calendar:".into()),
        status_expiration: Some(1_700_003_600),
        ..Default::default()
    };
    let v = serde_json::to_value(&update).unwrap();
    assert_eq!(
        v,
        serde_json::json!({
            "status_text": "In a meeting",
            "status_emoji": ":calendar:",
            "status_expiration": 1_700_003_600
        })
    );
}

#[test]
fn parses_slack_list_schema_and_typed_records() {
    let file_obj = serde_json::json!({
        "title": "Launch tracker",
        "list_metadata": {
            "description": "Q4 tasks",
            "schema": [
                { "id": "Col1", "key": "name", "name": "Task", "type": "text", "is_primary_column": true },
                { "id": "Col2", "key": "assignee", "name": "Owner", "type": "user" },
                {
                    "id": "Col3",
                    "key": "status",
                    "name": "Status",
                    "type": "select",
                    "options": {
                        "choices": [
                            { "value": "OptDone", "label": "Done", "color": "green" },
                            { "value": "OptTodo", "label": "To do", "color": "gray" }
                        ]
                    }
                },
                { "id": "Col4", "key": "done", "name": "Shipped", "type": "checkbox" }
            ]
        }
    });
    let (title, desc, cols) = parse_list_schema(&file_obj);
    assert_eq!(title, "Launch tracker");
    assert_eq!(desc, "Q4 tasks");
    assert_eq!(cols.len(), 4);
    assert_eq!(cols[2].choices.len(), 2);
    assert_eq!(cols[2].choices[0].label, "Done");

    let records = serde_json::json!([
        {
            "id": "Rec1",
            "archived": false,
            "fields": [
                { "column_id": "Col1", "key": "name", "text": "Sign macOS build" },
                { "column_id": "Col2", "key": "assignee", "user": ["U1"] },
                { "column_id": "Col3", "key": "status", "select": ["OptDone"] },
                { "column_id": "Col4", "key": "done", "checkbox": true }
            ]
        },
        {
            "id": "RecArchived",
            "archived": true,
            "fields": []
        }
    ]);
    let rows = parse_list_records(records.as_array().unwrap());
    assert_eq!(rows.len(), 1);
    assert_eq!(
        rows[0].cells.get("Col1"),
        Some(&SlackListCellValue::Text("Sign macOS build".into()))
    );
    assert_eq!(
        rows[0].cells.get("Col2"),
        Some(&SlackListCellValue::Users(vec![UserId::from("U1")]))
    );
    assert_eq!(
        rows[0].cells.get("Col3"),
        Some(&SlackListCellValue::Select(vec!["OptDone".into()]))
    );
    assert_eq!(
        rows[0].cells.get("Col4"),
        Some(&SlackListCellValue::Checkbox(true))
    );
}

#[test]
fn parses_file_collections_and_recently_deleted_wire() {
    let cols_wire: FileCollectionsListWire = serde_json::from_value(serde_json::json!({
        "collections": [
            { "id": "ColA", "name": "Specs", "emoji": ":page_facing_up:", "files": [{ "id": "F1" }, { "id": "F2" }] }
        ]
    }))
    .unwrap();
    let cols: Vec<FileCollection> = cols_wire.collections.into_iter().map(Into::into).collect();
    assert_eq!(cols.len(), 1);
    assert_eq!(cols[0].name, "Specs");
    assert_eq!(cols[0].file_ids, vec!["F1", "F2"]);

    let del_wire: RecentlyDeletedWire = serde_json::from_value(serde_json::json!({
        "files": [
            { "id": "F9", "title": "Old Canvas", "date_delete": 1763540000, "file_type": "quip" }
        ]
    }))
    .unwrap();
    assert_eq!(del_wire.files.len(), 1);
    assert_eq!(del_wire.files[0].id, "F9");
}

#[test]
fn parses_app_home_wire_and_view_action_container() {
    let wire: AppHomeWire = serde_json::from_value(serde_json::json!({
        "app_home": {
            "home_tab_enabled": true,
            "messages_tab_enabled": true
        },
        "home_view": {
            "id": "V0HOME1",
            "type": "home",
            "app_id": "A0APP1",
            "blocks": [
                { "type": "header", "text": { "type": "plain_text", "text": "Dashboard" } }
            ]
        }
    }))
    .unwrap();
    let home = wire.into_response();
    assert!(home.home_tab_enabled);
    assert!(home.messages_tab_enabled);
    assert_eq!(
        home.home_view.as_ref().and_then(|v| v["id"].as_str()),
        Some("V0HOME1")
    );

    let container = ActionContainer {
        channel: ChannelId::from("D0APP"),
        message_ts: Ts::default(),
        attachment_id: None,
        is_ephemeral: false,
        view_id: Some("V0HOME1".into()),
    };
    assert_eq!(
        container.json(),
        serde_json::json!({ "type": "view", "view_id": "V0HOME1" })
    );
}

#[test]
fn serializes_canvas_edit_ops_and_list_cell_inputs() {
    let replace = CanvasEditOp::Replace {
        section_id: Some("temp:C:abc123".into()),
        markdown: "- [x] Done".into(),
    }
    .to_change_json();
    assert_eq!(replace["operation"], "replace");
    assert_eq!(replace["section_id"], "temp:C:abc123");
    assert_eq!(replace["document_content"]["markdown"], "- [x] Done");

    let whole = CanvasEditOp::Replace {
        section_id: None,
        markdown: "# Title".into(),
    }
    .to_change_json();
    assert!(whole.get("section_id").is_none());

    let rename = CanvasEditOp::Rename {
        title: "Q4 Plan".into(),
    }
    .to_change_json();
    assert_eq!(rename["operation"], "rename");
    assert_eq!(rename["title_content"]["markdown"], "Q4 Plan");

    let text_cell = ListCellInput {
        column_id: "Col01".into(),
        value: ListCellInputValue::Text("Ship release".into()),
    }
    .to_json(Some("Rec01"));
    assert_eq!(text_cell["row_id"], "Rec01");
    assert_eq!(text_cell["column_id"], "Col01");
    assert_eq!(
        text_cell["rich_text"][0]["elements"][0]["elements"][0]["text"],
        "Ship release"
    );

    let chk_cell = ListCellInput {
        column_id: "Col02".into(),
        value: ListCellInputValue::Checkbox(true),
    }
    .to_json(Some("Rec01"));
    assert_eq!(chk_cell["checkbox"], true);

    let sel_cell = ListCellInput {
        column_id: "Col03".into(),
        value: ListCellInputValue::Select(vec!["OptDone".into()]),
    }
    .to_json(None);
    assert!(sel_cell.get("row_id").is_none());
    assert_eq!(sel_cell["select"], serde_json::json!(["OptDone"]));

    // Additional ListCellInput variants: link URL text, Users, Date, Number, Link (with/without display), Clear
    let url_text = ListCellInput {
        column_id: "ColUrl".into(),
        value: ListCellInputValue::Text("https://example.com".into()),
    }
    .to_json(None);
    assert_eq!(
        url_text["rich_text"][0]["elements"][0]["elements"][0],
        serde_json::json!({ "type": "link", "url": "https://example.com" })
    );

    let users_cell = ListCellInput {
        column_id: "ColUsers".into(),
        value: ListCellInputValue::Users(vec![UserId::from("U1"), UserId::from("U2")]),
    }
    .to_json(Some("R1"));
    assert_eq!(users_cell["user"], serde_json::json!(["U1", "U2"]));

    let date_cell = ListCellInput {
        column_id: "ColDate".into(),
        value: ListCellInputValue::Date(vec!["2026-11-25".into()]),
    }
    .to_json(None);
    assert_eq!(date_cell["date"], serde_json::json!(["2026-11-25"]));

    let num_cell = ListCellInput {
        column_id: "ColNum".into(),
        value: ListCellInputValue::Number(vec![42.5]),
    }
    .to_json(None);
    assert_eq!(num_cell["number"], serde_json::json!([42.5]));

    let link_named = ListCellInput {
        column_id: "ColLink".into(),
        value: ListCellInputValue::Link {
            url: "https://slack.com".into(),
            display_name: Some("Slack".into()),
        },
    }
    .to_json(None);
    assert_eq!(
        link_named["link"][0],
        serde_json::json!({
            "original_url": "https://slack.com",
            "display_as_url": false,
            "display_name": "Slack"
        })
    );

    let link_bare = ListCellInput {
        column_id: "ColLink".into(),
        value: ListCellInputValue::Link {
            url: "https://slack.com".into(),
            display_name: None,
        },
    }
    .to_json(None);
    assert_eq!(link_bare["link"][0]["display_as_url"], true);
    assert!(link_bare["link"][0].get("display_name").is_none());

    let clear_cell = ListCellInput {
        column_id: "ColClear".into(),
        value: ListCellInputValue::Clear,
    }
    .to_json(Some("R1"));
    assert_eq!(clear_cell["rich_text"], serde_json::json!([]));
}

#[test]
fn parse_list_cell_covers_all_cell_shapes_and_rating_cap() {
    assert_eq!(
        parse_list_cell(&serde_json::json!({ "checkbox": [true] })),
        SlackListCellValue::Checkbox(true)
    );
    assert_eq!(
        parse_list_cell(&serde_json::json!({ "checkbox": [false] })),
        SlackListCellValue::Checkbox(false)
    );
    assert_eq!(
        parse_list_cell(&serde_json::json!({ "date": ["2026-11-25"] })),
        SlackListCellValue::Date("2026-11-25".into())
    );
    assert_eq!(
        parse_list_cell(&serde_json::json!({
            "link": [{ "originalUrl": "https://a.test", "displayName": "Site A" }]
        })),
        SlackListCellValue::Link {
            label: "Site A".into(),
            url: "https://a.test".into()
        }
    );
    assert_eq!(
        parse_list_cell(&serde_json::json!({
            "link": [{ "original_url": "https://b.test" }]
        })),
        SlackListCellValue::Link {
            label: "https://b.test".into(),
            url: "https://b.test".into()
        }
    );
    assert_eq!(
        parse_list_cell(&serde_json::json!({ "number": [42.0] })),
        SlackListCellValue::Number("42".into())
    );
    assert_eq!(
        parse_list_cell(&serde_json::json!({ "number": [3.5] })),
        SlackListCellValue::Number("3.5".into())
    );
    assert_eq!(
        parse_list_cell(&serde_json::json!({ "number": ["99"] })),
        SlackListCellValue::Number("99".into())
    );
    // Whole numbers past i64's range print as the float they are, never clamped to an i64.
    assert_eq!(
        parse_list_cell(&serde_json::json!({ "number": [-1e19] })),
        SlackListCellValue::Number("-10000000000000000000".into())
    );
    assert_eq!(
        parse_list_cell(&serde_json::json!({ "number": [9_223_372_036_854_775_808.0] })),
        SlackListCellValue::Number("9223372036854776000".into())
    );
    assert_eq!(
        parse_list_cell(&serde_json::json!({ "rating": [3] })),
        SlackListCellValue::Text("\u{2605}\u{2605}\u{2605}".into())
    );
    assert_eq!(
        parse_list_cell(&serde_json::json!({ "rating": [25] })),
        SlackListCellValue::Text("\u{2605}".repeat(10))
    );
    assert_eq!(
        parse_list_cell(&serde_json::json!({
            "rich_text": [{
                "type": "rich_text",
                "elements": [{
                    "type": "rich_text_section",
                    "elements": [
                        { "type": "text", "text": "See " },
                        { "type": "link", "url": "https://docs.test" }
                    ]
                }]
            }]
        })),
        SlackListCellValue::Text("See https://docs.test".into())
    );
    assert_eq!(
        parse_list_cell(&serde_json::json!({ "email": ["a@b.com", "c@d.com"] })),
        SlackListCellValue::Text("a@b.com, c@d.com".into())
    );
    assert_eq!(
        parse_list_cell(&serde_json::json!({ "phone": ["+15551234"] })),
        SlackListCellValue::Text("+15551234".into())
    );
    assert_eq!(
        parse_list_cell(&serde_json::json!({ "channel": ["C1", "C2"] })),
        SlackListCellValue::Text("C1, C2".into())
    );
    assert_eq!(
        parse_list_cell(&serde_json::json!({ "value": "  raw  " })),
        SlackListCellValue::Text("raw".into())
    );
    assert_eq!(
        parse_list_cell(&serde_json::json!({})),
        SlackListCellValue::Empty
    );
}

#[test]
fn parse_cloud_drafts_filters_deleted_sent_empty_and_picks_timestamps() {
    let raw = serde_json::json!({
        "drafts": [
            {
                "id": "Dr1",
                "is_deleted": false,
                "is_sent": false,
                "date_created": 100,
                "date_last_updated": 200,
                "destinations": [{ "channel_id": "C1" }],
                "blocks": [{
                    "type": "rich_text",
                    "elements": [{
                        "type": "rich_text_section",
                        "elements": [
                            { "type": "text", "text": "hello " },
                            { "type": "text", "text": "world" }
                        ]
                    }]
                }]
            },
            {
                "id": "Dr2",
                "date_created": 150,
                "destinations": [{ "channel_id": "C2" }],
                "blocks": [{
                    "elements": [{ "elements": [{ "text": "fallback ts" }] }]
                }]
            },
            {
                "id": "DrDeleted",
                "is_deleted": true,
                "destinations": [{ "channel_id": "C1" }],
                "blocks": [{ "elements": [{ "elements": [{ "text": "skip" }] }] }]
            },
            {
                "id": "DrSent",
                "is_sent": true,
                "destinations": [{ "channel_id": "C1" }],
                "blocks": [{ "elements": [{ "elements": [{ "text": "skip" }] }] }]
            },
            {
                "id": "DrWhitespace",
                "destinations": [{ "channel_id": "C1" }],
                "blocks": [{ "elements": [{ "elements": [{ "text": "   \n  " }] }] }]
            },
            {
                "id": "DrNoDest",
                "destinations": [],
                "blocks": [{ "elements": [{ "elements": [{ "text": "orphan" }] }] }]
            }
        ]
    });
    let drafts = parse_cloud_drafts(&raw);
    assert_eq!(drafts.len(), 2);
    assert_eq!(drafts[0].id, "Dr1");
    assert_eq!(drafts[0].channel.as_str(), "C1");
    assert_eq!(drafts[0].text, "hello world");
    assert_eq!(drafts[0].updated_secs, Some(200));
    // The listing carries each draft's conflict token for its next write.
    assert_eq!(
        drafts[0].handle().last_updated_ts.as_deref(),
        Some("200.0000000")
    );
    assert_eq!(drafts[1].id, "Dr2");
    assert_eq!(drafts[1].updated_secs, Some(150));
    assert_eq!(drafts[1].last_updated_ts, None);
}

#[test]
fn dm_wire_into_conversation_fills_missing_id_and_latest() {
    use crate::types::Latest;

    // 1. Nested channel missing id & latest inherits from outer DmWire
    let wire = DmWire {
        id: ChannelId::from("D1"),
        latest: Some(Ts::from("1700000001.000100")),
        channel: Some(Conversation {
            id: ChannelId::from(""),
            is_im: true,
            latest: None,
            ..Default::default()
        }),
    };
    let conv = wire.into_conversation(false);
    assert_eq!(conv.id.as_str(), "D1");
    assert!(conv.is_im);
    assert_eq!(conv.latest, Some(Latest::Ts(Ts::from("1700000001.000100"))));

    // 2. Nested channel with its own id & latest preserves them
    let wire = DmWire {
        id: ChannelId::from("D_OUTER"),
        latest: Some(Ts::from("1.0")),
        channel: Some(Conversation {
            id: ChannelId::from("D_INNER"),
            latest: Some(Latest::Ts(Ts::from("2.0"))),
            ..Default::default()
        }),
    };
    let conv = wire.into_conversation(false);
    assert_eq!(conv.id.as_str(), "D_INNER");
    assert!(conv.is_im);
    assert_eq!(conv.latest, Some(Latest::Ts(Ts::from("2.0"))));

    // 3. No nested channel builds minimal Conversation preserving im vs mpim kind
    let wire = DmWire {
        id: ChannelId::from("D_MIN"),
        latest: Some(Ts::from("3.0")),
        channel: None,
    };
    let conv = wire.into_conversation(false);
    assert_eq!(conv.id.as_str(), "D_MIN");
    assert!(conv.is_im);
    assert!(!conv.is_mpim);
    assert_eq!(conv.latest, Some(Latest::Ts(Ts::from("3.0"))));

    let wire = DmWire {
        id: ChannelId::from("G_MIN"),
        latest: Some(Ts::from("4.0")),
        channel: None,
    };
    let conv = wire.into_conversation(true);
    assert_eq!(conv.id.as_str(), "G_MIN");
    assert!(conv.is_mpim);
    assert!(!conv.is_im);
    assert_eq!(conv.latest, Some(Latest::Ts(Ts::from("4.0"))));
}

#[test]
fn wire_parsers_handle_empty_string_fallbacks_nulls_and_activity_thread_ts() {
    // 1. `parse_workflow_trigger_info` skips empty strings and null workflow arrays.
    let wf = parse_workflow_trigger_info(
        "Ft1",
        &serde_json::json!({
            "trigger": {
                "name": "   ",
                "title": "Deploy Prod",
                "shortcut_url": "",
                "url": "https://slack.com/shortcuts/Ft1",
                "steps": [{ "title": "", "name": "Run tests" }],
                "collaborators": ["", "U1"]
            },
            "workflow": {
                "steps": null,
                "collaborators": null
            }
        }),
    );
    assert_eq!(wf.name, "Deploy Prod");
    assert_eq!(wf.url.as_deref(), Some("https://slack.com/shortcuts/Ft1"));
    assert_eq!(wf.steps.len(), 1);
    assert_eq!(wf.steps[0].title, "Run tests");
    assert_eq!(wf.collaborators, vec!["U1"]);

    // 2. `parse_canvas_comment_threads` skips empty author strings.
    let mut root = Message {
        ts: Ts::from("1700000001.000100"),
        text: "Looks good".into(),
        ..Default::default()
    };
    root.extra.insert(
        "document_comment".into(),
        serde_json::json!({ "authors": ["", "   ", "U123"] }),
    );
    let threads = parse_canvas_comment_threads(&[root], &HashMap::new());
    assert_eq!(threads.len(), 1);
    assert_eq!(threads[0].author, Some(UserId::from("U123")));

    // 3. `parse_draft_handle` falls back past empty `last_updated_ts` and supports float `date_last_updated`.
    let handle_empty = parse_draft_handle(&serde_json::json!({
        "draft": { "id": "Dr1", "last_updated_ts": "", "date_last_updated": 1700000000 }
    }))
    .expect("draft handle");
    assert_eq!(
        handle_empty.last_updated_ts.as_deref(),
        Some("1700000000.0000000")
    );
    let handle_float = parse_draft_handle(&serde_json::json!({
        "draft": { "id": "Dr2", "date_last_updated": 1700000000.5 }
    }))
    .expect("draft handle float");
    assert_eq!(
        handle_float.last_updated_ts.as_deref(),
        Some("1700000000.5000000")
    );

    // 4. `GifListData` tolerates explicit JSON nulls.
    let gif_data: GifListData = serde_json::from_value(serde_json::json!({
        "gifs": [{
            "id": "g1",
            "content_description": null,
            "url": null,
            "media_formats": {
                "tinygif": { "url": "https://cdn.example/1.gif" },
                "gif": { "url": "https://cdn.example/1-full.gif" }
            }
        }]
    }))
    .expect("gif list with nulls");
    let gifs = parse_gif_list(gif_data);
    assert_eq!(gifs.len(), 1);
    assert_eq!(gifs[0].preview_url, "https://cdn.example/1.gif");
    // Without a page URL, the full GIF stands in.
    assert_eq!(gifs[0].url, "https://cdn.example/1-full.gif");

    // 5. `message_row` preserves `thread_ts` from DM/channel activity messages.
    let dm_msg = Message {
        ts: Ts::from("1700000002.000100"),
        thread_ts: Some(Ts::from("1700000001.000100")),
        channel: Some(ChannelId::from("D1")),
        ..Default::default()
    };
    let row_item = message_row(
        ActivityKind::Dm,
        true,
        Ts::from("1700000002.000100"),
        "k1".into(),
        Some(dm_msg),
        1,
    )
    .expect("row");
    assert_eq!(row_item.thread_ts, Some(Ts::from("1700000001.000100")));

    // 6. `parse_list_schema` falls back to `"List"` when both `title` and `name` are empty.
    let (title, _, _) = parse_list_schema(&serde_json::json!({ "title": "", "name": "" }));
    assert_eq!(title, "List");
}

#[tokio::test]
async fn edge_url_encoding_huddle_links_and_usergroup_handle_trimming() {
    use wiremock::matchers::{body_string_contains, method as http_method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    let api = SlackApi::new(&format!("{}/api/", server.uri()), "xoxc-test", "xoxd-test")
        .expect("api")
        .with_edge_base(&format!("{}/cache/", server.uri()))
        .expect("edge base");

    // 1. `call_edge_json` percent-encodes `team_id` so `../` cannot escape `/cache/`.
    Mock::given(http_method("POST"))
        .and(path("/cache/T1%2F..%2F..%2Fother/users/search"))
        .and(query_param("_x_app_name", "client"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({ "ok": true })))
        .mount(&server)
        .await;
    let _: crate::types::ApiResponse<serde_json::Value> = api
        .call_edge_json("T1/../../other", "users/search", serde_json::json!({}))
        .await
        .expect("edge call percent-encoded");

    // 2. `rooms_get_link` falls back `link` -> `huddle_link` -> `url`, skipping blanks.
    Mock::given(http_method("POST"))
        .and(path("/api/rooms.getLink"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "link": "   ",
            "huddle_link": "",
            "url": "https://app.slack.com/huddle/T1/C1"
        })))
        .mount(&server)
        .await;
    assert_eq!(
        api.rooms_get_link(&ChannelId::from("C1"))
            .await
            .expect("link")
            .as_deref(),
        Some("https://app.slack.com/huddle/T1/C1")
    );

    // 3. `usergroups_create` omits `handle` when it consists only of `@` sigils.
    Mock::given(http_method("POST"))
        .and(path("/api/usergroups.create"))
        .and(body_string_contains("name=Infra"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "usergroup": { "id": "S1", "name": "Infra", "handle": "" }
        })))
        .mount(&server)
        .await;
    let ug = api
        .usergroups_create("Infra", "@@@", "", &[])
        .await
        .expect("usergroup create");
    assert_eq!(ug.id.as_str(), "S1");
    let reqs = server.received_requests().await.expect("requests");
    let ug_req = reqs
        .iter()
        .find(|r| r.url.path() == "/api/usergroups.create")
        .expect("ug req");
    let body = String::from_utf8_lossy(&ug_req.body);
    assert!(!body.contains("handle="), "empty handle was sent: {body}");

    // 4. Smoke-test additional huddle & conversation tab methods.
    for ep in [
        "/api/rooms.notifyMember",
        "/api/screenhero.rooms.rename",
        "/api/rooms.startTranscription",
        "/api/rooms.stopTranscription",
        "/api/rooms.inviteResponse",
        "/api/huddles.update",
        "/api/conversations.addTab",
        "/api/conversations.removeTab",
        "/api/conversations.moveTab",
        "/api/auth.revoke",
    ] {
        Mock::given(http_method("POST"))
            .and(path(ep))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({ "ok": true })),
            )
            .mount(&server)
            .await;
    }
    let ch = ChannelId::from("C1");
    api.rooms_notify_member(&ch, &UserId::from("U1"))
        .await
        .expect("notify");
    api.rooms_rename("R1", "Sync").await.expect("rename");
    api.rooms_start_transcription("R1").await.expect("start tx");
    api.rooms_stop_transcription("R1").await.expect("stop tx");
    api.rooms_invite_response(&ch, "R1", "decline")
        .await
        .expect("invite resp");
    api.huddles_update_background("R1", "bg_1")
        .await
        .expect("bg");
    api.conversations_add_tab(&ch, "canvas", Some("Notes"))
        .await
        .expect("add tab");
    api.conversations_remove_tab(&ch, "T1")
        .await
        .expect("rm tab");
    api.conversations_move_tab(&ch, "T1", Some("T0"))
        .await
        .expect("move tab");
    api.auth_revoke().await.expect("revoke");
}

#[tokio::test]
async fn everyday_gaps_endpoints_wire_contracts() {
    use wiremock::matchers::{body_string_contains, method as http_method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    let api =
        SlackApi::new(&format!("{}/api/", server.uri()), "xoxc-test", "xoxd-test").expect("api");
    let ch = ChannelId::from("C1");

    // 1. conversations.listPrefs
    Mock::given(http_method("POST"))
        .and(path("/api/conversations.listPrefs"))
        .and(body_string_contains("channel=C1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "prefs": {
                "can_huddle": true,
                "can_upload_files": false,
                "enable_at_channel": false,
                "who_can_post": { "type": ["admin"], "user": ["U1"] }
            }
        })))
        .expect(1)
        .mount(&server)
        .await;
    let prefs = api.conversations_list_prefs(&ch).await.expect("listPrefs");
    assert_eq!(prefs.enable_at_channel, Some(false));
    assert_eq!(prefs.can_upload_files, Some(false));
    assert_eq!(
        prefs.who_can_post.as_ref().map(|r| r.types.as_slice()),
        Some(&["admin".to_owned()][..])
    );

    // 2. chat.attachmentSuggestion
    Mock::given(http_method("POST"))
        .and(path("/api/chat.attachmentSuggestion"))
        .and(body_string_contains("service_id=B1"))
        .and(body_string_contains("payload="))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "options": [{ "text": "Alice", "value": "u_alice" }],
            "option_groups": [{ "text": "Teams", "options": [{ "text": "SRE", "value": "t_sre" }] }]
        })))
        .expect(1)
        .mount(&server)
        .await;
    let att_opts = api
        .chat_attachment_suggestion(
            &slackless_types::BotId::from("B1"),
            &crate::AttachmentSuggestionPayload {
                channel: ch.clone(),
                message_ts: slackless_types::Ts::new("1700.1"),
                attachment_id: "1".into(),
                callback_id: "alert_1".into(),
                is_ephemeral: false,
                name: "assignee".into(),
                value: "ali".into(),
            },
        )
        .await
        .expect("attachmentSuggestion");
    assert_eq!(
        att_opts,
        vec![
            ("Alice".to_owned(), "u_alice".to_owned()),
            ("SRE".to_owned(), "t_sre".to_owned()),
        ]
    );
    let requests = server.received_requests().await.expect("requests");
    let suggestion_req = requests
        .iter()
        .find(|r| r.url.path() == "/api/chat.attachmentSuggestion")
        .expect("attachmentSuggestion request");
    let suggestion_form: HashMap<String, String> =
        url::form_urlencoded::parse(&suggestion_req.body)
            .into_owned()
            .collect();
    let suggestion_payload: serde_json::Value =
        serde_json::from_str(&suggestion_form["payload"]).expect("json payload");
    assert_eq!(suggestion_payload["name"], "assignee");
    assert_eq!(suggestion_payload["value"], "ali");
    assert_eq!(suggestion_payload["callback_id"], "alert_1");

    // 3. dialog.get, dialog.submit (validation error + accepted), dialog.selectSuggestion, dialog.notifyCancel
    Mock::given(http_method("POST"))
        .and(path("/api/dialog.get"))
        .and(body_string_contains("dialog_id=D_1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "dialog": {
                "title": "Snooze alert",
                "submit_label": "Snooze",
                "notify_on_cancel": true,
                "elements": [
                    { "type": "text", "label": "Reason", "name": "reason", "min_length": 3 }
                ]
            }
        })))
        .expect(1)
        .mount(&server)
        .await;
    let dlg = api.dialog_get("D_1").await.expect("dialog.get");
    assert_eq!(dlg.title, "Snooze alert");
    assert!(dlg.notify_on_cancel);
    assert_eq!(dlg.elements.len(), 1);

    Mock::given(http_method("POST"))
        .and(path("/api/dialog.submit"))
        .and(body_string_contains("dialog_id=D_ERR"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": false,
            "error": "validation_errors",
            "errors": [{ "name": "reason", "error": "Too short" }]
        })))
        .expect(1)
        .mount(&server)
        .await;
    let err_outcome = api
        .dialog_submit("D_ERR", &serde_json::json!({"reason": "no"}))
        .await
        .expect("dialog.submit validation");
    assert!(matches!(
        err_outcome,
        crate::DialogSubmitResponse::ValidationErrors { ref errors, .. }
            if errors.len() == 1 && errors[0].name == "reason" && errors[0].error == "Too short"
    ));

    Mock::given(http_method("POST"))
        .and(path("/api/dialog.submit"))
        .and(body_string_contains("dialog_id=D_OK"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({ "ok": true })))
        .expect(1)
        .mount(&server)
        .await;
    assert_eq!(
        api.dialog_submit("D_OK", &serde_json::json!({"reason": "maintenance"}))
            .await
            .expect("dialog.submit ok"),
        crate::DialogSubmitResponse::Accepted
    );

    // A dialog-level message alone is a validation outcome too, carrying Slack's message.
    Mock::given(http_method("POST"))
        .and(path("/api/dialog.submit"))
        .and(body_string_contains("dialog_id=D_MSG"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": false,
            "error_message": "Pick a later date"
        })))
        .expect(1)
        .mount(&server)
        .await;
    assert_eq!(
        api.dialog_submit("D_MSG", &serde_json::json!({}))
            .await
            .expect("dialog.submit message"),
        crate::DialogSubmitResponse::ValidationErrors {
            error_message: Some("Pick a later date".to_owned()),
            errors: Vec::new(),
        }
    );

    Mock::given(http_method("POST"))
        .and(path("/api/dialog.selectSuggestion"))
        .and(body_string_contains("dialog_id=D_1"))
        .and(body_string_contains("name=owner"))
        .and(body_string_contains("value=bob"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "options": [{ "label": "Bob", "value": "U_BOB" }]
        })))
        .expect(1)
        .mount(&server)
        .await;
    assert_eq!(
        api.dialog_select_suggestion("D_1", "owner", "bob")
            .await
            .expect("dialog.selectSuggestion"),
        vec![("Bob".to_owned(), "U_BOB".to_owned())]
    );

    Mock::given(http_method("POST"))
        .and(path("/api/dialog.notifyCancel"))
        .and(body_string_contains("dialog_id=D_1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({ "ok": true })))
        .expect(1)
        .mount(&server)
        .await;
    api.dialog_notify_cancel("D_1")
        .await
        .expect("dialog.notifyCancel");

    // 4. Slack Connect invitations (inviteShared, acceptSharedInvite, listConnectInvites, revokeSharedInvite)
    Mock::given(http_method("POST"))
        .and(path("/api/conversations.inviteShared"))
        .and(body_string_contains("channel=C1"))
        .and(body_string_contains("external_limited=true"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "invite_id": "I_99",
            "is_legacy_shared_channel": false
        })))
        .expect(1)
        .mount(&server)
        .await;
    let sent = api
        .conversations_invite_shared(&ch, "partner@acme.test", true)
        .await
        .expect("inviteShared");
    assert_eq!(sent.invite_id, "I_99");

    Mock::given(http_method("POST"))
        .and(path("/api/conversations.acceptSharedInvite"))
        .and(body_string_contains("invite_id=I_99"))
        .and(body_string_contains("channel_name=ext-partner"))
        .and(body_string_contains("is_private=true"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "implicit_approval": true,
            "channel_id": "C_EXT",
            "invite_id": "I_99"
        })))
        .expect(1)
        .mount(&server)
        .await;
    let accepted = api
        .conversations_accept_shared_invite("I_99", "ext-partner", true)
        .await
        .expect("acceptSharedInvite");
    assert_eq!(
        accepted.channel_id.as_ref().map(ChannelId::as_str),
        Some("C_EXT")
    );

    Mock::given(http_method("POST"))
        .and(path("/api/conversations.listConnectInvites"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "invites": [{
                "direction": "incoming",
                "status": "pending",
                "invite": {
                    "id": "I_IN",
                    "recipient_email": "me@corp.test",
                    "inviting_team": { "name": "PartnerCo" },
                    "date_created": 1700000000
                },
                "channel": { "id": "C_P", "name": "joint-ops", "is_private": true }
            }]
        })))
        .expect(1)
        .mount(&server)
        .await;
    let invites = api
        .conversations_list_connect_invites(50)
        .await
        .expect("listConnectInvites");
    assert_eq!(invites.len(), 1);
    assert_eq!(invites[0].id, "I_IN");
    assert_eq!(invites[0].inviting_team_name.as_deref(), Some("PartnerCo"));
    assert_eq!(invites[0].channel_name.as_deref(), Some("joint-ops"));
    assert_eq!(invites[0].channel_id, Some(ChannelId::from("C_P")));
    assert_eq!(invites[0].recipient_email.as_deref(), Some("me@corp.test"));

    Mock::given(http_method("POST"))
        .and(path("/api/conversations.revokeSharedInvite"))
        .and(body_string_contains("invite_id=I_99"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({ "ok": true })))
        .expect(1)
        .mount(&server)
        .await;
    api.conversations_revoke_shared_invite("I_99")
        .await
        .expect("revokeSharedInvite");

    // 5. usergroups.create & usergroups.update send default `channels` CSV
    Mock::given(http_method("POST"))
        .and(path("/api/usergroups.create"))
        .and(body_string_contains("channels=C1%2CC2"))
        .and(body_string_contains("description=Pager+rotation"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "usergroup": { "id": "S_CH", "name": "OnCall", "handle": "oncall" }
        })))
        .expect(1)
        .mount(&server)
        .await;
    let created_ug = api
        .usergroups_create(
            "OnCall",
            "oncall",
            "Pager rotation",
            &[ChannelId::from("C1"), ChannelId::from("C2")],
        )
        .await
        .expect("usergroups.create with channels");
    assert_eq!(created_ug.id.as_str(), "S_CH");

    // 6. usergroups.update omits `channels` when None, and conversations_invite_force sends force=true.
    Mock::given(http_method("POST"))
        .and(path("/api/usergroups.update"))
        .and(body_string_contains("usergroup=S_CH"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "usergroup": { "id": "S_CH", "name": "OnCall v2", "handle": "oncall" }
        })))
        .expect(1)
        .mount(&server)
        .await;
    api.usergroups_update("S_CH", "OnCall v2", "oncall", "", None)
        .await
        .expect("usergroups.update without channels");
    let reqs = server.received_requests().await.expect("requests");
    let update_req = reqs
        .iter()
        .find(|r| r.url.path() == "/api/usergroups.update")
        .expect("update req");
    assert!(!String::from_utf8_lossy(&update_req.body).contains("channels="));

    Mock::given(http_method("POST"))
        .and(path("/api/conversations.invite"))
        .and(body_string_contains("force=true"))
        .and(body_string_contains("users=U1%2CU2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "channel": { "id": "C1", "name": "general" }
        })))
        .expect(1)
        .mount(&server)
        .await;
    api.conversations_invite_force(&ch, &[UserId::from("U1"), UserId::from("U2")], true)
        .await
        .expect("invite force=true");
}
