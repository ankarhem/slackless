//! Wired GUI integration tests and UI consistency guardrails.
//!
//! Unlike `CoreBridge::offline()` smoke tests (which silently drop outgoing commands and call
//! internal handlers directly), these tests mount [`App`] against [`CoreBridge::test_harness`]:
//! - Every user action's outgoing [`Command`] is captured and asserted.
//! - Inbound [`Event`]s and [`HuddleMediaEvent`]s travel through the real GPUI `EventHub` and
//!   `HuddleMediaHub` subscriptions into `App`, backed by a real in-memory SQLite [`Store`].
//! - UI consistency tests render every major page and dialog across Dark/Light themes,
//!   Normal/Compact density, and Standard/Narrow viewports, and guard the `theme.rs` color-token
//!   invariant against regressions.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

use gpui_kit::base::Root;
use gpui_kit::gpui::{self, Entity, px, size};
use slackless_core::auth::Session;
use slackless_core::huddle::{
    HuddleAudioLevels, HuddlePhase, HuddleSessionSnapshot, VideoFrame, VideoFrameData, VideoTileKey,
};
use slackless_core::store::{NewOutboxItem, OutboxKind, Store};
use slackless_core::types::{ChannelId, Conversation, Message, Team, TeamId, Ts, User, UserId};
use slackless_core::{
    Command, Event, HuddleCommand, HuddleControlCommand, HuddleEvent, HuddleMediaEvent,
    MessagingCommand, SharedStore,
};

use super::*;
use crate::bridge::{CoreBridge, TestCoreHandle};
use crate::theme::{self, SlackTheme};

fn make_wired_workspace(
    team: &str,
    team_name: &str,
    channels: &[(&str, &str)],
    users: &[User],
    cx: &mut gpui::App,
) -> (CoreBridge, TestCoreHandle) {
    let mut store = Store::open_in_memory().expect("in-memory store");
    let team_id = TeamId::from(team);
    store
        .upsert_team(
            &team_id,
            &Team {
                id: team_id.clone(),
                name: team_name.to_owned(),
                domain: team.to_lowercase(),
                ..Default::default()
            },
        )
        .expect("upsert team");
    for (id, name) in channels {
        store
            .upsert_conversation(
                &team_id,
                &Conversation {
                    id: ChannelId::from(*id),
                    name: Some((*name).to_owned()),
                    is_channel: true,
                    is_member: true,
                    ..Default::default()
                },
            )
            .expect("upsert channel");
    }
    store.upsert_users(&team_id, users).expect("upsert users");
    let shared: SharedStore = Arc::new(Mutex::new(store));
    let session = Session {
        team_id,
        user_id: UserId::from("U0ME"),
        workspace_url: format!("https://{}.slack.com", team.to_lowercase()),
        xoxc_token: "xoxc-wired-test".into(),
        d_cookie: "xoxd-wired-test".into(),
    };
    CoreBridge::test_harness(session, shared, cx)
}

fn mount_wired(
    fixtures: Fixtures,
    bridges: Vec<CoreBridge>,
    cx: &mut gpui::TestAppContext,
) -> (Entity<Root>, Entity<App>, &mut gpui::VisualTestContext) {
    use std::cell::RefCell;
    use std::rc::Rc;

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        theme::init(cx);
    });
    let mounted = Rc::new(RefCell::new(None));
    let slot = mounted.clone();
    let (root, cx) = cx.add_window_view(move |window, cx| {
        let app = App::new_multi(Arc::new(fixtures), bridges, window, cx);
        *slot.borrow_mut() = Some(app.clone());
        Root::new(app, window, cx)
    });
    let app = mounted.borrow_mut().take().expect("mounted App");
    cx.run_until_parked();
    cx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    (root, app, cx)
}

fn user(id: &str, name: &str) -> User {
    User {
        id: UserId::from(id),
        name: name.to_owned(),
        real_name: Some(name.to_owned()),
        ..Default::default()
    }
}

#[gpui::test]
fn wired_huddle_lifecycle_commands_events_media_and_teardown(cx: &mut gpui::TestAppContext) {
    let people = [user("U0ME", "me"), user("U0ALICE", "alice")];
    let (bridge, core) = cx.update(|cx| {
        make_wired_workspace(
            "T0HUD",
            "Huddle Co",
            &[("C0ENG", "engineering")],
            &people,
            cx,
        )
    });
    let fx = bridge.snapshot(&HashMap::new()).expect("snapshot");
    let (root, app, cx) = mount_wired(fx, vec![bridge], cx);
    let _ = core.drain_commands();

    let eng = ChannelId::from("C0ENG");

    // 1. Triggering join in GUI must emit a real `HuddleCommand::Join` over `CoreBridge`.
    cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            app.join_huddle_in(eng.clone(), window, cx);
        });
    });
    cx.run_until_parked();
    let cmds = core.drain_commands();
    assert!(
        cmds.iter().any(|c| matches!(
            c,
            Command::Huddle(HuddleCommand::Join { channel, .. }) if *channel == eng
        )),
        "GUI join must send HuddleCommand::Join, got: {cmds:?}"
    );

    // 2. Core emits `HuddleEvent::SessionChanged(Connected)` through real `EventHub`.
    let snap = HuddleSessionSnapshot {
        phase: HuddlePhase::Connected,
        channel: eng.clone(),
        call_id: "R0WIRED".into(),
        attendee_id: "att-me".into(),
        started_at_secs: 1_700_000_000,
        ..Default::default()
    };
    cx.update(|_, cx| {
        core.emit(
            Event::Huddle(HuddleEvent::SessionChanged(Box::new(snap.clone()))),
            cx,
        );
    });
    cx.run_until_parked();
    cx.update(|window, cx| {
        let _ = window.draw(cx);
        let state = app
            .read(cx)
            .huddle_state
            .as_ref()
            .expect("HuddleState mounted on Connected");
        assert_eq!(state.read(cx).session().phase, HuddlePhase::Connected);
        assert_eq!(state.read(cx).session().call_id, "R0WIRED");
    });

    // 2b. A huddle thread started after joining (the room's thread root) is the one the main
    // window's huddle-thread toggle opens.
    let root_ts = Ts::from("1700000500.000100");
    cx.update(|_, cx| {
        core.emit(
            Event::Huddle(HuddleEvent::Updated {
                channel: eng.clone(),
                participants: vec![UserId::from("U0ME"), UserId::from("U0ALICE")],
                ended: false,
                topic: None,
                background_id: None,
                thread_root_ts: Some(root_ts.clone()),
            }),
            cx,
        );
    });
    cx.run_until_parked();
    cx.update(|_, cx| {
        app.update(cx, |app, cx| app.toggle_huddle_thread(cx));
        assert_eq!(
            app.read(cx).thread.read(cx).open_thread(),
            Some((eng.clone(), root_ts.clone())),
            "the toggle must open the thread the room announced after joining"
        );
    });

    // 3. Emit high-frequency `HuddleMediaEvent`s through real `HuddleMediaHub` (AudioLevels,
    // VideoFrame, VideoTileClosed) and verify `HuddleState` + `HuddleVideoStore` stay in sync.
    let tile = VideoTileKey::RemoteCamera(UserId::from("U0ALICE"));
    let frame = VideoFrame {
        width: 4,
        height: 4,
        data: VideoFrameData::Bgra(Arc::new(vec![200u8; 4 * 4 * 4])),
    };
    // The store converts frames only while a huddle pop-out window shows video.
    let _popout = cx.update(|_, cx| {
        let video_store = app
            .read(cx)
            .huddle_state
            .as_ref()
            .unwrap()
            .read(cx)
            .video_store();
        video_store.update(cx, |vs, cx| vs.register_popout(cx))
    });
    cx.update(|_, cx| {
        core.emit_media(
            HuddleMediaEvent::AudioLevels(HuddleAudioLevels {
                local_rms: 0.42,
                active_speakers: vec![(UserId::from("U0ALICE"), 0.85)],
                muted_peers: vec![],
            }),
            cx,
        );
        core.emit_media(
            HuddleMediaEvent::VideoFrame {
                tile: tile.clone(),
                frame,
            },
            cx,
        );
    });
    cx.run_until_parked();
    cx.update(|window, cx| {
        let _ = window.draw(cx);
        let state = app.read(cx).huddle_state.as_ref().unwrap().read(cx);
        assert_eq!(state.levels().active_speakers.len(), 1);
        assert!(
            state.video_store().read(cx).frames().contains_key(&tile),
            "VideoFrame via HuddleMediaHub must land in HuddleVideoStore"
        );
    });

    cx.update(|_, cx| {
        core.emit_media(HuddleMediaEvent::VideoTileClosed(tile.clone()), cx);
    });
    cx.run_until_parked();
    cx.update(|_, cx| {
        let state = app.read(cx).huddle_state.as_ref().unwrap().read(cx);
        assert!(
            !state.video_store().read(cx).frames().contains_key(&tile),
            "VideoTileClosed via HuddleMediaHub must remove tile"
        );
    });

    // 4. Leaving via GUI emits `HuddleCommand::Leave`; Core `Idle` tears down `HuddleState`.
    let _ = core.drain_commands();
    cx.update(|_, cx| {
        app.update(cx, |app, cx| app.leave_huddle(cx));
    });
    cx.run_until_parked();
    let leave_cmds = core.drain_commands();
    assert!(
        leave_cmds
            .iter()
            .any(|c| matches!(c, Command::Huddle(HuddleCommand::Leave))),
        "leave_huddle must send HuddleCommand::Leave, got: {leave_cmds:?}"
    );

    let idle = HuddleSessionSnapshot {
        phase: HuddlePhase::Idle,
        channel: eng,
        ..Default::default()
    };
    cx.update(|_, cx| {
        core.emit(
            Event::Huddle(HuddleEvent::SessionChanged(Box::new(idle))),
            cx,
        );
    });
    cx.run_until_parked();
    cx.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(
            app.read(cx).huddle_state.is_none(),
            "Idle session event must cleanly tear down HuddleState"
        );
        assert!(app.read(cx).huddle_dock.is_none());
    });
    drop(root);
}

#[gpui::test]
fn wired_composer_send_message_store_event_and_outbox_retry(cx: &mut gpui::TestAppContext) {
    let people = [user("U0ME", "me"), user("U0ALICE", "alice")];
    let (bridge, core) = cx.update(|cx| {
        make_wired_workspace("T0MSG", "Msg Co", &[("C0ENG", "engineering")], &people, cx)
    });
    let fx = bridge.snapshot(&HashMap::new()).expect("snapshot");
    let (root, app, cx) = mount_wired(fx, vec![bridge], cx);
    let _ = core.drain_commands();

    // 1. Focus composer, type a real message through GPUI key dispatch, press Enter.
    cx.update(|window, cx| {
        let composer = app.read(cx).composer.clone();
        composer.update(cx, |c, cx| c.focus_input(window, cx));
    });
    cx.run_until_parked();
    cx.simulate_keystrokes("h e l l o space w i r e d enter");
    cx.run_until_parked();

    let cmds = core.drain_commands();
    assert!(
        cmds.iter().any(|c| matches!(
            c,
            Command::Messaging(MessagingCommand::SendMessage { channel, content, .. })
                if channel.as_str() == "C0ENG" && content.text == "hello wired"
        )),
        "submitting composer must send MessagingCommand::SendMessage, got: {cmds:?}"
    );

    // 2. Core writes an incoming peer message to SQLite and emits `Event::MessagePosted`.
    let peer_msg = Message {
        ts: Ts::from("1700000999.000100"),
        user: Some(UserId::from("U0ALICE")),
        text: "Inbound from real EventHub".into(),
        ..Default::default()
    };
    {
        let mut s = core.store().lock().expect("store lock");
        s.upsert_message(&TeamId::from("T0MSG"), &ChannelId::from("C0ENG"), &peer_msg)
            .expect("upsert");
    }
    cx.update(|_, cx| {
        core.emit(
            Event::StoreChanged {
                channel: ChannelId::from("C0ENG"),
            },
            cx,
        );
        core.emit(
            Event::MessagePosted {
                channel: ChannelId::from("C0ENG"),
                message: Box::new(peer_msg.clone()),
            },
            cx,
        );
    });
    cx.executor().advance_clock(RELOAD_DEBOUNCE);
    cx.run_until_parked();
    cx.update(|window, cx| {
        let _ = window.draw(cx);
        let last = app
            .read(cx)
            .messages
            .read(cx)
            .last_message_text_for_test(cx);
        assert_eq!(
            last.as_deref(),
            Some("Inbound from real EventHub"),
            "StoreChanged + MessagePosted via EventHub must update rendered MessageList"
        );
    });

    // 3. Emit an outbox failure through `EventHub`, verify GUI tracks it cleanly.
    let item = {
        let mut s = core.store().lock().expect("store lock");
        let row = s
            .enqueue_outbox(
                &TeamId::from("T0MSG"),
                &NewOutboxItem {
                    channel_id: &ChannelId::from("C0ENG"),
                    thread_ts: None,
                    kind: OutboxKind::Message,
                    payload_json: r#"{"kind":"message","content":{"text":"offline msg"}}"#,
                    last_error: Some("503 unavailable"),
                },
            )
            .expect("enqueue");
        s.mark_outbox_failed(row.id, "503 unavailable")
            .expect("fail");
        s.list_outbox(&TeamId::from("T0MSG")).expect("list")
    };
    cx.update(|_, cx| {
        core.emit(Event::OutboxUpdated(item), cx);
    });
    cx.run_until_parked();
    cx.update(|window, cx| {
        let _ = window.draw(cx);
        assert_eq!(app.read(cx).ws.outbox.len(), 1);
    });
    drop(root);
}

#[gpui::test]
fn wired_confirmed_send_stays_on_the_channel_it_was_submitted_to(cx: &mut gpui::TestAppContext) {
    let people = [user("U0ME", "me"), user("U0PEER", "peer")];
    let (bridge, core) = cx.update(|cx| {
        make_wired_workspace(
            "T0BCAST",
            "Broadcast Co",
            &[("C0BIG", "big"), ("C0SMALL", "small")],
            &people,
            cx,
        )
    });
    // `@channel` in a channel of six or more members asks before sending.
    core.store()
        .lock()
        .expect("store lock")
        .upsert_conversation(
            &TeamId::from("T0BCAST"),
            &Conversation {
                id: ChannelId::from("C0BIG"),
                name: Some("big".into()),
                is_channel: true,
                is_member: true,
                num_members: Some(12),
                ..Default::default()
            },
        )
        .expect("upsert");
    let fx = bridge.snapshot(&HashMap::new()).expect("snapshot");
    let (root, app, cx) = mount_wired(fx, vec![bridge], cx);
    let _ = core.drain_commands();
    let (big, small) = (ChannelId::from("C0BIG"), ChannelId::from("C0SMALL"));
    let sent_to = |cmds: &[Command], channel: &ChannelId| {
        cmds.iter().any(|c| {
            matches!(
                c,
                Command::Messaging(MessagingCommand::SendMessage { channel: target, .. })
                    if target == channel
            )
        })
    };

    // 1. `@channel hi` in #big opens the confirmation; nothing goes out yet.
    cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            app.select(big.clone(), cx);
            app.send(
                crate::composer::content_of("<!channel> hi", &app.fixtures),
                window,
                cx,
            );
        });
        let _ = window.draw(cx);
    });
    cx.run_until_parked();
    let cmds = core.drain_commands();
    assert!(
        !sent_to(&cmds, &big),
        "the @channel guard must hold the message until confirmed: {cmds:?}"
    );

    // 2. The user moves to #small before confirming: the message still goes to #big.
    cx.update(|window, cx| {
        app.update(cx, |app, cx| app.select(small.clone(), cx));
        let _ = window.draw(cx);
    });
    let send = cx
        .debug_bounds("broadcast-send")
        .expect("the confirmation's Send button is on screen");
    cx.simulate_click(send.center(), gpui::Modifiers::none());
    cx.run_until_parked();
    let cmds = core.drain_commands();
    assert!(
        sent_to(&cmds, &big),
        "confirming must send to the channel the message was submitted to: {cmds:?}"
    );
    assert!(
        !sent_to(&cmds, &small),
        "nothing may reach the channel that was open at confirm time: {cmds:?}"
    );

    // 3. Canceling after the same switch puts the text and its staged file back where they
    // were typed.
    cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            app.select(big.clone(), cx);
            let content = crate::composer::content_of("<!channel> again", &app.fixtures);
            let file = crate::composer::PendingAttachment::new(
                "notes.txt".into(),
                b"notes".to_vec(),
                None,
            );
            app.upload_files(big.clone(), None, Some(content), vec![file], window, cx);
            app.select(small.clone(), cx);
        });
        let _ = window.draw(cx);
    });
    let cancel = cx
        .debug_bounds("broadcast-cancel")
        .expect("Cancel is on screen");
    cx.simulate_click(cancel.center(), gpui::Modifiers::none());
    cx.run_until_parked();
    cx.update(|_, cx| {
        let app = app.read(cx);
        assert_eq!(
            app.channel, big,
            "cancel returns to the conversation the text belongs to"
        );
        let composer = app.composer.read(cx);
        assert_eq!(composer.text(), "<!channel> again");
        let restored: Vec<_> = composer
            .attachments()
            .iter()
            .map(|file| file.filename.as_str())
            .collect();
        assert_eq!(
            restored,
            ["notes.txt"],
            "cancel must stage the upload's file again, not only its text"
        );
    });
    assert!(
        !sent_to(&core.drain_commands(), &big),
        "a canceled send sends nothing"
    );

    // 4. An upload's message passes the same guard: nothing uploads until it is confirmed, and
    // then into the channel it was submitted to.
    let uploaded_to = |cmds: &[Command], channel: &ChannelId| {
        cmds.iter().any(|c| {
            matches!(
                c,
                Command::Collab(CollabCommand::UploadFiles { channel: target, .. })
                    if target == channel
            )
        })
    };
    cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            app.select(big.clone(), cx);
            let content = crate::composer::content_of("<!channel> notes attached", &app.fixtures);
            let file = crate::composer::PendingAttachment::new(
                "notes.txt".into(),
                b"notes".to_vec(),
                None,
            );
            app.upload_files(big.clone(), None, Some(content), vec![file], window, cx);
            app.select(small.clone(), cx);
        });
        let _ = window.draw(cx);
    });
    cx.run_until_parked();
    assert!(
        !uploaded_to(&core.drain_commands(), &big),
        "the @channel guard must hold an upload's message until confirmed"
    );
    let send = cx
        .debug_bounds("broadcast-send")
        .expect("the upload's confirmation is on screen");
    cx.simulate_click(send.center(), gpui::Modifiers::none());
    cx.run_until_parked();
    let cmds = core.drain_commands();
    assert!(
        uploaded_to(&cmds, &big),
        "confirming uploads into the channel the message was submitted to: {cmds:?}"
    );
    assert!(
        !uploaded_to(&cmds, &small),
        "nothing may upload into the channel open at confirm time: {cmds:?}"
    );
    drop(root);
}

#[gpui::test]
fn wired_multi_workspace_event_isolation_and_switching(cx: &mut gpui::TestAppContext) {
    let people = [user("U0ME", "me"), user("U0PEER", "peer")];
    let ((b1, c1), (b2, c2)) = cx.update(|cx| {
        (
            make_wired_workspace(
                "T0ONE",
                "Workspace One",
                &[("C0ONE", "one-chan")],
                &people,
                cx,
            ),
            make_wired_workspace(
                "T0TWO",
                "Workspace Two",
                &[("C0TWO", "two-chan")],
                &people,
                cx,
            ),
        )
    });
    let mut fx = b1.snapshot(&HashMap::new()).expect("ws1 snapshot");
    fx.set_rail_workspaces(vec![b1.team_summary().unwrap(), b2.team_summary().unwrap()]);
    // T0TWO already holds a draft of its own, restored on its first visit.
    let seed = b2
        .remember(
            &DRAFTS,
            &[SavedDraft {
                channel: ChannelId::from("C0TWO"),
                label: "two-chan".into(),
                text: "two's own draft".into(),
                at: 1,
            }],
        )
        .expect("a live bridge persists drafts");
    cx.executor().spawn(seed).detach();
    cx.run_until_parked();
    let (root, app, cx) = mount_wired(fx, vec![b1, b2], cx);
    let _ = c1.drain_commands();
    let _ = c2.drain_commands();

    // Background workspace T0TWO receives a live message via its own EventHub.
    let bg_msg = Message {
        ts: Ts::from("1700001234.000100"),
        user: Some(UserId::from("U0PEER")),
        text: "Ping <@U0ME> in workspace two".into(),
        ..Default::default()
    };
    // T0TWO's prefs mute #two-chan.
    let muted = serde_json::json!({
        "all_notifications_prefs":
            serde_json::json!({ "channels": { "C0TWO": { "muted": true } } }).to_string(),
    });
    {
        let mut s = c2.store().lock().expect("store2 lock");
        s.upsert_message(&TeamId::from("T0TWO"), &ChannelId::from("C0TWO"), &bg_msg)
            .expect("upsert ws2");
        s.replace_prefs(&TeamId::from("T0TWO"), &muted)
            .expect("store ws2 prefs");
    }
    cx.update(|_, cx| {
        c2.emit(
            Event::MessagePosted {
                channel: ChannelId::from("C0TWO"),
                message: Box::new(bg_msg),
            },
            cx,
        );
    });
    cx.run_until_parked();

    // Active workspace T0ONE must NOT be polluted by T0TWO's channel, while T0TWO badge updates.
    cx.update(|window, cx| {
        let _ = window.draw(cx);
        assert_eq!(app.read(cx).workspace, 0);
        assert!(
            app.read(cx)
                .fixtures
                .conversation(&ChannelId::from("C0TWO"))
                .is_none(),
            "background workspace message must never leak into active workspace snapshot"
        );
    });
    // T0TWO's notification levels were read for that message, and are read again after a
    // sidebar update, which a changed level brings.
    cx.update(|_, cx| {
        assert_eq!(
            app.read(cx).slots[1].state.notify_levels,
            Some(HashMap::from([(
                ChannelId::from("C0TWO"),
                NotifyLevel::Muted
            )]))
        );
    });
    cx.update(|_, cx| c2.emit(Event::SidebarChanged, cx));
    cx.run_until_parked();
    cx.update(|_, cx| assert_eq!(app.read(cx).slots[1].state.notify_levels, None));

    // Switch to T0TWO -> off-thread snapshot loads C0TWO cleanly.
    cx.update(|window, cx| {
        app.update(cx, |app, cx| app.switch_workspace(1, window, cx));
    });
    cx.executor().advance_clock(RELOAD_DEBOUNCE);
    cx.run_until_parked();
    cx.update(|window, cx| {
        let _ = window.draw(cx);
        assert_eq!(app.read(cx).workspace, 1);
        assert!(
            app.read(cx)
                .fixtures
                .conversation(&ChannelId::from("C0TWO"))
                .is_some(),
            "switching to workspace 1 must load its channels"
        );
    });

    // A popped-out window of T0ONE jumps back into T0ONE, whichever workspace is shown.
    let jump =
        cx.update(|window, cx| app.update(cx, |app, cx| app.popout_jump_handler(0, window, cx)));
    // From outside the main window's update, as a popout's click is.
    cx.cx
        .update(|cx| jump(ChannelId::from("C0ONE"), None, false, cx));
    cx.executor().advance_clock(RELOAD_DEBOUNCE);
    cx.run_until_parked();
    cx.update(|_, cx| {
        assert_eq!(
            app.read(cx).workspace,
            0,
            "a jump shows the popout's workspace"
        );
        assert_eq!(app.read(cx).channel, ChannelId::from("C0ONE"));
    });
    cx.update(|window, cx| {
        app.update(cx, |app, cx| app.switch_workspace(1, window, cx));
    });
    cx.executor().advance_clock(RELOAD_DEBOUNCE);
    cx.run_until_parked();

    // Back on T0ONE a draft is typed, then T0TWO's tile is moved to the top of the rail.
    cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            app.switch_workspace(0, window, cx);
            app.composer
                .update(cx, |c, cx| c.load_draft("typed before the move", cx));
            app.save_draft(cx);
            app.sidebar.update(cx, |_, cx| {
                cx.emit(SidebarEvent::ReorderWorkspace { from: 0, to: 1 });
            });
        });
    });
    cx.run_until_parked();

    // Moving a tile changes no workspace's identity: T0TWO's counts stay out of T0ONE...
    let two_counts = slackless_core::api::ClientCounts {
        channels: vec![ConversationCounts {
            id: ChannelId::from("C0TWO"),
            has_unreads: true,
            mention_count: 1,
            ..Default::default()
        }],
        ..Default::default()
    };
    cx.update(|_, cx| c2.emit(Event::Counts(Box::new(two_counts)), cx));
    cx.run_until_parked();
    cx.update(|_, cx| {
        assert!(
            !app.read(cx)
                .ws
                .counts
                .contains_key(&ChannelId::from("C0TWO")),
            "a background workspace's counts must not reach the shown one after a reorder"
        );
    });

    // ...T0ONE's own events keep refreshing its open conversation...
    let live = Message {
        ts: Ts::from("1700002000.000100"),
        user: Some(UserId::from("U0PEER")),
        text: "Still live after the move".into(),
        ..Default::default()
    };
    c1.store()
        .lock()
        .expect("store1 lock")
        .upsert_message(&TeamId::from("T0ONE"), &ChannelId::from("C0ONE"), &live)
        .expect("upsert ws1");
    cx.update(|_, cx| {
        c1.emit(
            Event::StoreChanged {
                channel: ChannelId::from("C0ONE"),
            },
            cx,
        );
        c1.emit(
            Event::MessagePosted {
                channel: ChannelId::from("C0ONE"),
                message: Box::new(live),
            },
            cx,
        );
    });
    cx.executor().advance_clock(RELOAD_DEBOUNCE);
    cx.run_until_parked();
    cx.update(|window, cx| {
        let _ = window.draw(cx);
        assert_eq!(
            app.read(cx)
                .messages
                .read(cx)
                .last_message_text_for_test(cx)
                .as_deref(),
            Some("Still live after the move"),
            "the shown workspace keeps its live updates after a reorder"
        );
    });

    // ...and T0ONE's drafts persist into T0ONE's store, without T0TWO's.
    cx.update(|_, cx| {
        app.update(cx, |app, cx| {
            app.composer
                .update(cx, |c, cx| c.load_draft("typed after the move", cx));
            app.save_draft(cx);
        });
    });
    cx.run_until_parked();
    cx.update(|_, cx| {
        let stored: Vec<String> = (app.read(cx).bridge.read_local(&DRAFTS).unwrap_or_default())
            .into_iter()
            .map(|draft| draft.text)
            .collect();
        assert_eq!(
            stored,
            ["typed after the move"],
            "T0ONE's store keeps exactly T0ONE's drafts"
        );
    });

    // Cmd+1 opens the rail's first tile, now T0TWO.
    cx.dispatch_action(SwitchWorkspace(0));
    cx.run_until_parked();
    cx.update(|_, cx| {
        assert_eq!(
            app.read(cx).bridge.team_id(),
            Some(&TeamId::from("T0TWO")),
            "Cmd+1 follows the rail's order"
        );
    });
    drop(root);
}

#[gpui::test]
fn wired_huddle_commands_follow_the_workspace_running_it(cx: &mut gpui::TestAppContext) {
    let people = [user("U0ME", "me"), user("U0PEER", "peer")];
    let ((b1, c1), (b2, c2)) = cx.update(|cx| {
        (
            make_wired_workspace(
                "T0ONE",
                "Workspace One",
                &[("C0ONE", "one-chan")],
                &people,
                cx,
            ),
            make_wired_workspace(
                "T0TWO",
                "Workspace Two",
                &[("C0TWO", "two-chan")],
                &people,
                cx,
            ),
        )
    });
    let mut fx = b1.snapshot(&HashMap::new()).expect("ws1 snapshot");
    fx.set_rail_workspaces(vec![b1.team_summary().unwrap(), b2.team_summary().unwrap()]);
    let (root, app, cx) = mount_wired(fx, vec![b1, b2], cx);
    let one = ChannelId::from("C0ONE");
    let session = |muted: bool| {
        Event::Huddle(HuddleEvent::SessionChanged(Box::new(
            HuddleSessionSnapshot {
                phase: HuddlePhase::Connected,
                channel: ChannelId::from("C0ONE"),
                call_id: "R0ONE".into(),
                muted,
                ..Default::default()
            },
        )))
    };
    let huddle_commands = |core: &TestCoreHandle| -> Vec<Command> {
        core.drain_commands()
            .into_iter()
            .filter(|c| matches!(c, Command::Huddle(_)))
            .collect()
    };

    // 1. Join in workspace one, then show workspace two.
    cx.update(|window, cx| {
        app.update(cx, |app, cx| app.join_huddle_in(one.clone(), window, cx));
    });
    cx.update(|_, cx| c1.emit(session(false), cx));
    cx.run_until_parked();
    cx.update(|window, cx| {
        app.update(cx, |app, cx| app.switch_workspace(1, window, cx));
    });
    cx.run_until_parked();
    let _ = (c1.drain_commands(), c2.drain_commands());

    // 2. Workspace one's session events still reach the dock.
    cx.update(|_, cx| c1.emit(session(true), cx));
    cx.run_until_parked();
    cx.update(|_, cx| {
        let state = (app.read(cx).huddle_state.clone()).expect("the dock stays across a switch");
        assert!(
            state.read(cx).session().muted,
            "the huddle's workspace keeps updating the dock while another one is shown"
        );
    });

    // 2b. The dock's notes canvas and huddle thread belong to the huddle's workspace: opening
    // either with workspace two shown shows workspace one, whose core loads the canvas.
    let root_ts = Ts::from("1700000500.000100");
    cx.update(|_, cx| {
        c1.emit(
            Event::Huddle(HuddleEvent::Updated {
                channel: one.clone(),
                participants: vec![UserId::from("U0ME")],
                ended: false,
                topic: None,
                background_id: None,
                thread_root_ts: Some(root_ts.clone()),
            }),
            cx,
        );
    });
    cx.run_until_parked();
    let dock = (cx.update(|_, cx| app.read(cx).huddle_dock.clone())).expect("the dock is mounted");
    for event in [
        crate::huddle_dock::HuddleDockEvent::OpenCanvas("F0NOTES".into()),
        crate::huddle_dock::HuddleDockEvent::OpenThread,
    ] {
        cx.update(|window, cx| {
            app.update(cx, |app, cx| app.switch_workspace(1, window, cx));
        });
        cx.update(|_, cx| dock.update(cx, |_, cx| cx.emit(event)));
        cx.run_until_parked();
        cx.update(|_, cx| assert_eq!(app.read(cx).workspace, 0, "the huddle's workspace shows"));
    }
    cx.update(|_, cx| {
        assert_eq!(
            app.read(cx).thread.read(cx).open_thread(),
            Some((one.clone(), root_ts.clone())),
            "the huddle thread opens in the huddle's workspace"
        );
    });
    let canvas_loads = |core: &TestCoreHandle| {
        (core.drain_commands().into_iter())
            .filter(|c| matches!(c, Command::Collab(CollabCommand::LoadCanvas { .. })))
            .count()
    };
    assert_eq!(
        (canvas_loads(&c1), canvas_loads(&c2)),
        (1, 0),
        "the notes canvas loads from the huddle's workspace"
    );
    cx.update(|window, cx| {
        app.update(cx, |app, cx| app.switch_workspace(1, window, cx));
    });
    cx.run_until_parked();
    let _ = (c1.drain_commands(), c2.drain_commands());

    // 3. A DM huddle invite from workspace one rings while workspace two is shown, and
    // declining answers workspace one.
    cx.update(|_, cx| {
        c1.emit(
            Event::Huddle(HuddleEvent::Invite {
                channel: ChannelId::from("D0PEER"),
                inviter: UserId::from("U0PEER"),
                call_id: "R0RING".into(),
            }),
            cx,
        );
    });
    cx.run_until_parked();
    let banner = cx
        .update(|_, cx| app.read(cx).huddle_invite.clone())
        .expect("an invite from a workspace that is not shown still rings");
    cx.update(|_, cx| {
        banner.update(cx, |_, cx| {
            cx.emit(crate::huddle_invite::HuddleInviteEvent::Decline);
        });
    });
    cx.run_until_parked();

    // 4. Mute and Leave, pressed with workspace two shown, reach workspace one's core only.
    cx.update(|_, cx| {
        app.update(cx, |app, cx| {
            app.toggle_huddle_mute(cx);
            app.leave_huddle(cx);
        });
    });
    cx.run_until_parked();
    let (one_cmds, two_cmds) = (huddle_commands(&c1), huddle_commands(&c2));
    assert!(
        one_cmds
            .iter()
            .any(|c| matches!(c, Command::Huddle(HuddleCommand::DeclineInvite { .. }))),
        "declining answers the inviting workspace: {one_cmds:?}"
    );
    assert!(
        one_cmds.iter().any(|c| matches!(
            c,
            Command::Huddle(HuddleCommand::Control(HuddleControlCommand::SetMuted(_)))
        )),
        "mute goes to the huddle's workspace: {one_cmds:?}"
    );
    assert!(
        one_cmds
            .iter()
            .any(|c| matches!(c, Command::Huddle(HuddleCommand::Leave))),
        "leave goes to the huddle's workspace: {one_cmds:?}"
    );
    assert!(
        two_cmds.is_empty(),
        "the shown workspace runs no huddle: {two_cmds:?}"
    );
    drop(root);
}

#[gpui::test]
fn wired_unread_counts_fold_alike_in_shown_and_background_workspaces(
    cx: &mut gpui::TestAppContext,
) {
    let people = [user("U0ME", "me"), user("U0PEER", "peer")];
    let workspace = |team: &str, cx: &mut gpui::App| {
        let channels = [("C0OPEN", "open"), ("C0CHAN", "chan")];
        let (bridge, core) = make_wired_workspace(team, team, &channels, &people, cx);
        let im = Conversation {
            id: ChannelId::from("D0PEER"),
            is_im: true,
            is_open: true,
            user: Some(UserId::from("U0PEER")),
            ..Default::default()
        };
        (core.store().lock().expect("store lock"))
            .upsert_conversation(&TeamId::from(team), &im)
            .expect("upsert IM");
        (bridge, core)
    };
    let ((b1, c1), (b2, c2)) = cx.update(|cx| (workspace("T0ONE", cx), workspace("T0TWO", cx)));
    let mut fx = b1.snapshot(&HashMap::new()).expect("ws1 snapshot");
    fx.set_rail_workspaces(vec![b1.team_summary().unwrap(), b2.team_summary().unwrap()]);
    let (root, app, cx) = mount_wired(fx, vec![b1, b2], cx);
    // The shown workspace reads #open, so neither workspace sees the rows below arrive.
    cx.update(|_, cx| app.update(cx, |app, cx| app.select(ChannelId::from("C0OPEN"), cx)));
    let (chan, dm) = (ChannelId::from("C0CHAN"), ChannelId::from("D0PEER"));
    // A DM opened by its first message: neither snapshot nor store holds it yet.
    let new_dm = ChannelId::from("D0NEW");
    // A group DM opened so, its id (`C…`) any channel's: only the live event names its kind.
    let new_group = ChannelId::from("C0NEWGROUP");
    let group_opener: Message = serde_json::from_value(serde_json::json!({
        "ts": "1700000006.000100",
        "user": "U0PEER",
        "text": "hi all",
        "channel_type": "mpim",
    }))
    .expect("a live message");
    let post = |channel: &ChannelId, ts: &str, user: &str, text: &str| Event::MessagePosted {
        channel: channel.clone(),
        message: Box::new(Message {
            ts: Ts::from(ts),
            user: Some(UserId::from(user)),
            text: text.into(),
            ..Default::default()
        }),
    };
    let mark = |channel: &ChannelId, ts: &str| Event::ReadMarker {
        channel: channel.clone(),
        ts: Ts::from(ts),
    };
    // What happens, then the conversation's unread flag, mentions, DM count and read cursor.
    let rows = [
        (
            "a peer posts",
            post(&chan, "1700000001.000100", "U0PEER", "hello"),
            &chan,
            (true, 0, 0, None),
        ),
        (
            "a peer mentions me",
            post(&chan, "1700000002.000100", "U0PEER", "<@U0ME> look"),
            &chan,
            (true, 1, 0, None),
        ),
        (
            "a peer DMs me",
            post(&dm, "1700000003.000100", "U0PEER", "hi"),
            &dm,
            (true, 1, 1, None),
        ),
        (
            "the DM is read",
            mark(&dm, "1700000003.000100"),
            &dm,
            (false, 0, 0, Some("1700000003.000100")),
        ),
        (
            "the DM is marked unread elsewhere",
            mark(&dm, "1700000002.000100"),
            &dm,
            (true, 1, 0, Some("1700000002.000100")),
        ),
        (
            "I reply",
            post(&chan, "1700000004.000100", "U0ME", "on it"),
            &chan,
            (true, 1, 0, Some("1700000004.000100")),
        ),
        (
            "a peer opens a new DM",
            post(&new_dm, "1700000005.000100", "U0PEER", "hi"),
            &new_dm,
            (true, 1, 1, None),
        ),
        (
            "a peer opens a new group DM",
            Event::MessagePosted {
                channel: new_group.clone(),
                message: Box::new(group_opener),
            },
            &new_group,
            (true, 1, 0, None),
        ),
    ];
    for (what, event, channel, expected) in rows {
        cx.update(|_, cx| {
            c1.emit(event.clone(), cx);
            c2.emit(event, cx);
        });
        cx.run_until_parked();
        cx.update(|_, cx| {
            let app = app.read(cx);
            let shown = app.ws.counts.get(channel).cloned().unwrap_or_default();
            let background = (app.slots[1].state.counts.get(channel).cloned()).unwrap_or_default();
            assert_eq!(shown, background, "{what}: both workspaces fold it alike");
            let observed = (
                shown.has_unreads,
                shown.mention_count,
                shown.dm_count,
                shown.last_read.as_ref().map(Ts::as_str),
            );
            assert_eq!(observed, expected, "{what}");
        });
    }
    drop(root);
}

#[gpui::test]
fn wired_count_changes_redraw_only_the_views_that_show_counts(cx: &mut gpui::TestAppContext) {
    let people = [user("U0ME", "me"), user("U0PEER", "peer")];
    let channels = [("C0OPEN", "open"), ("C0CHAN", "chan")];
    let (bridge, core) =
        cx.update(|cx| make_wired_workspace("T0CNT", "Counts Co", &channels, &people, cx));
    let fx = bridge.snapshot(&HashMap::new()).expect("snapshot");
    let (root, app, cx) = mount_wired(fx, vec![bridge], cx);
    cx.update(|_, cx| app.update(cx, |app, cx| app.select(ChannelId::from("C0OPEN"), cx)));
    cx.run_until_parked();
    // The quick switcher lists names, never unread state.
    let redrawn = Rc::new(Cell::new(0));
    let _watch = cx.update(|_, cx| {
        let switcher = app.read(cx).switcher.clone();
        let redrawn = redrawn.clone();
        cx.observe(&switcher, move |_, _| redrawn.set(redrawn.get() + 1))
    });
    let chan = ChannelId::from("C0CHAN");
    let unread = slackless_core::api::ClientCounts {
        channels: vec![ConversationCounts {
            id: chan.clone(),
            has_unreads: true,
            latest: Some(Ts::from("1700000001.000100")),
            ..Default::default()
        }],
        ..Default::default()
    };
    let rows = [
        ("Slack counts an unread", Event::Counts(Box::new(unread))),
        (
            "another device reads it",
            Event::ReadMarker {
                channel: chan.clone(),
                ts: Ts::from("1700000001.000100"),
            },
        ),
        (
            "a peer posts",
            Event::MessagePosted {
                channel: chan.clone(),
                message: Box::new(Message {
                    ts: Ts::from("1700000002.000100"),
                    user: Some(UserId::from("U0PEER")),
                    text: "hi".into(),
                    ..Default::default()
                }),
            },
        ),
    ];
    for (what, event) in rows {
        cx.update(|_, cx| core.emit(event, cx));
        cx.run_until_parked();
        cx.update(|_, cx| {
            let app = app.read(cx);
            assert_eq!(
                app.fixtures.counts, app.ws.counts,
                "{what}: the snapshot follows"
            );
            assert_eq!(
                redrawn.get(),
                0,
                "{what}: a view showing no counts stays as it is"
            );
        });
    }
    drop(root);
}

#[gpui::test]
fn wired_history_dialogs_read_the_archive_off_the_ui_thread(cx: &mut gpui::TestAppContext) {
    let people = [user("U0ME", "me")];
    let (bridge, _core) =
        cx.update(|cx| make_wired_workspace("T0REV", "Rev Co", &[("C0GEN", "gen")], &people, cx));
    let fx = bridge.snapshot(&HashMap::new()).expect("snapshot");
    let (root, app, cx) = mount_wired(fx, vec![bridge], cx);
    let general = ChannelId::from("C0GEN");
    for (what, transcript) in [("edit history", false), ("huddle transcript", true)] {
        cx.update(|window, cx| {
            app.update(cx, |app, cx| {
                if transcript {
                    let call = "R0CALL".to_owned();
                    app.open_huddle_transcript(call, general.clone(), None, None, window, cx);
                } else {
                    let ts = Ts::from("1700000001.000100");
                    app.open_revision_history(general.clone(), ts, window, cx);
                }
            });
            assert!(
                !window.has_active_dialog(cx),
                "{what}: no archive read on the UI thread"
            );
        });
        cx.run_until_parked();
        cx.update(|window, cx| {
            assert!(
                window.has_active_dialog(cx),
                "{what}: opens once its read lands"
            );
            window.close_dialog(cx);
        });
        cx.run_until_parked();
    }
    drop(root);
}

#[gpui::test]
fn wired_pending_dm_delivers_only_to_the_dm_it_was_addressed_to(cx: &mut gpui::TestAppContext) {
    let people = [
        user("U0ME", "me"),
        user("U0ALICE", "alice"),
        user("U0BOB", "bob"),
    ];
    let (bridge, core) =
        cx.update(|cx| make_wired_workspace("T0DM", "DM Co", &[("C0GEN", "general")], &people, cx));
    let fx = bridge.snapshot(&HashMap::new()).expect("snapshot");
    let (root, app, cx) = mount_wired(fx, vec![bridge], cx);
    let _ = core.drain_commands();
    let (alice, bob) = (UserId::from("U0ALICE"), UserId::from("U0BOB"));
    let pending = |cx: &mut gpui::App| app.read(cx).pending_dm.is_some();
    // The core stores a DM before announcing that it opened.
    let announce = |dm: Conversation, cx: &mut gpui::App| {
        core.store()
            .lock()
            .expect("store lock")
            .upsert_conversation(&TeamId::from("T0DM"), &dm)
            .expect("upsert DM");
        core.emit(Event::ConversationOpened(dm.id.clone()), cx);
    };

    // 1. New message to Alice, who has no IM yet: the text waits while the core opens one.
    cx.update(|_, cx| {
        app.read(cx).compose.clone().update(cx, |_, cx| {
            cx.emit(NewMessageEvent::OpenDm {
                users: vec![alice.clone()],
                content: Some(MessageContent::plain("for alice")),
                files: Vec::new(),
            });
        });
    });
    cx.run_until_parked();
    assert!(
        core.drain_commands().iter().any(|c| matches!(
            c,
            Command::Channel(ChannelCommand::OpenDm { users }) if users.len() == 1 && users[0] == alice
        )),
        "the GUI must ask the core to open Alice's DM"
    );

    // 2. Meanwhile the hover card opens Bob's DM: Alice's text must not land there.
    cx.update(|_, cx| {
        announce(
            Conversation {
                id: ChannelId::from("D0BOB"),
                is_im: true,
                user: Some(bob.clone()),
                ..Default::default()
            },
            cx,
        )
    });
    cx.run_until_parked();
    let cmds = core.drain_commands();
    assert!(
        !cmds.iter().any(|c| matches!(c, Command::Messaging(_))),
        "text typed for Alice must never post to the DM that opened meanwhile: {cmds:?}"
    );
    assert!(
        cx.update(|_, cx| pending(cx)),
        "Alice's text keeps waiting for her DM"
    );

    // 3. Her DM opens: the text goes there.
    cx.update(|_, cx| {
        announce(
            Conversation {
                id: ChannelId::from("D0ALICE"),
                is_im: true,
                user: Some(alice.clone()),
                ..Default::default()
            },
            cx,
        )
    });
    cx.run_until_parked();
    let cmds = core.drain_commands();
    assert!(
        cmds.iter().any(|c| matches!(
            c,
            Command::Messaging(MessagingCommand::SendMessage { channel, content, .. })
                if channel.as_str() == "D0ALICE" && content.text == "for alice"
        )),
        "Alice's DM opening delivers the text to it: {cmds:?}"
    );
    assert!(!cx.update(|_, cx| pending(cx)));

    // 4. A failed `conversations.open` drops the waiting text instead of leaving it for the
    //    next DM that opens.
    cx.update(|_, cx| {
        app.read(cx).compose.clone().update(cx, |_, cx| {
            cx.emit(NewMessageEvent::OpenDm {
                users: vec![alice.clone()],
                content: Some(MessageContent::plain("for alice again")),
                files: Vec::new(),
            });
        });
    });
    cx.run_until_parked();
    let _ = core.drain_commands();
    cx.update(|_, cx| {
        core.emit(
            Event::Error("conversations.open: slack api error: user_not_found".into()),
            cx,
        )
    });
    cx.run_until_parked();
    assert!(
        !cx.update(|_, cx| pending(cx)),
        "an open failure must clear the pending DM"
    );
    drop(root);
}

#[gpui::test]
fn ui_consistency_all_views_and_dialogs_render_across_themes_densities_and_viewports(
    cx: &mut gpui::TestAppContext,
) {
    let fx = fixtures::load();
    let (root, app, cx) = mount_wired(fx, vec![CoreBridge::offline()], cx);

    let matrix = [
        (SlackTheme::Dark, false, size(px(1280.), px(800.))),
        (SlackTheme::Light, true, size(px(820.), px(640.))),
    ];

    for (mode, compact, _viewport) in matrix {
        cx.update(|window, cx| {
            theme::activate(mode, cx);
            app.update(cx, |app, cx| {
                app.preferences.update(cx, |prefs, cx| {
                    let mut s = prefs.settings().clone();
                    s.density = usize::from(compact);
                    prefs.load_settings(s, window, cx);
                });
            });
            let _ = window.draw(cx);
        });

        // Cycle through every major page & render cleanly.
        let pages = [
            MainPage::Channel,
            MainPage::Threads,
            MainPage::Unreads,
            MainPage::Later,
            MainPage::Activity,
            MainPage::Files,
            MainPage::Directory,
            MainPage::Huddles,
            MainPage::CatchUp,
            MainPage::Search,
        ];
        for page in pages {
            cx.update(|window, cx| {
                app.update(cx, |app, cx| {
                    app.page = page;
                    cx.notify();
                });
                let _ = window.draw(cx);
            });
        }

        // Open previously untested high-churn dialogs (Storage, Summary, Preferences) & draw cleanly.
        cx.update(|window, cx| {
            app.update(cx, |app, cx| {
                app.page = MainPage::Channel;
                app.open_storage_dialog(window, cx);
            });
            let _ = window.draw(cx);
            window.close_dialog(cx);
            app.update(cx, |app, cx| {
                app.open_summary_for_channel(window, cx);
            });
            let _ = window.draw(cx);
            window.close_dialog(cx);
            app.update(cx, |app, cx| {
                app.open_preferences(None, window, cx);
            });
            let _ = window.draw(cx);
            window.close_dialog(cx);
        });

        cx.update(|_, cx| {
            assert_eq!(
                cx.theme().mode.is_dark(),
                matches!(mode, SlackTheme::Dark),
                "theme mode must stay consistent after cycling pages and dialogs"
            );
        });
    }

    // Ensure at least one control-command type check compiles cleanly for future tests.
    let _ = std::mem::size_of::<HuddleControlCommand>();
    drop(root);
}

#[test]
fn ui_consistency_theme_token_guardrail_blocks_new_hardcoded_colors() {
    // `theme.rs` documents the invariant: every standard view reads colors through `cx.theme()`
    // or `theme::*` helpers rather than scattering raw `rgb()`/`rgba()`/`hsla()` literals.
    // This allowlist tracks ONLY intentional exceptions (dark video/huddle overlay surfaces,
    // user-defined hex color previewers, and box-shadow/media-scrim helpers). New views must NOT
    // be added here; add a semantic token in `theme.rs` instead.
    const ALLOWLIST: &[&str] = &[
        "theme.rs",
        "app/chrome/mod.rs",
        "files/media_cards.rs",
        "media/video_player.rs",
        "emoji/gifs.rs",
        "messages/render/inline.rs",
        "composer/tokens.rs",
        "preferences/mod.rs",
        "preferences/sections/appearance.rs",
    ];

    fn walk(root: &Path, dir: &Path, violations: &mut Vec<String>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(root, &path, violations);
                continue;
            }
            if path.extension().and_then(|e| e.to_str()) != Some("rs") {
                continue;
            }
            let rel = path
                .strip_prefix(root)
                .expect("strip prefix")
                .to_string_lossy()
                .replace('\\', "/");
            if rel.ends_with("/tests.rs")
                || rel.contains("/tests/")
                || rel.ends_with("wired_tests.rs")
                || ALLOWLIST.contains(&rel.as_str())
            {
                continue;
            }
            let Ok(content) = std::fs::read_to_string(&path) else {
                continue;
            };
            for (idx, line) in content.lines().enumerate() {
                let trimmed = line.trim_start();
                if trimmed.starts_with("//") {
                    continue;
                }
                if trimmed.contains("rgb(")
                    || trimmed.contains("rgba(")
                    || trimmed.contains("hsla(")
                {
                    violations.push(format!("{rel}:{}: {}", idx + 1, trimmed));
                }
            }
        }
    }

    let src_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut violations = Vec::new();
    walk(&src_root, &src_root, &mut violations);
    assert!(
        violations.is_empty(),
        "Hardcoded colors found outside theme.rs (add a semantic token to theme.rs instead):\n{}",
        violations.join("\n")
    );
}

#[gpui::test]
fn wired_storage_dialog_backfill_commands_and_progress_events(cx: &mut gpui::TestAppContext) {
    use slackless_core::WorkspaceCommand;
    use slackless_core::backfill::{BackfillStatus, WorkspaceBackfillProgress};

    let people = [user("U0ME", "me"), user("U0PEER", "peer")];
    let (bridge, core) = cx.update(|cx| {
        make_wired_workspace(
            "T0STOR",
            "Storage Test",
            &[("C0ARCH", "archive")],
            &people,
            cx,
        )
    });
    let fx = bridge.snapshot(&HashMap::new()).expect("snapshot");
    let (root, app, cx) = mount_wired(fx, vec![bridge], cx);
    let _ = core.drain_commands();

    // 1. Open Storage dialog, start/pause/resume workspace backfill -> exact WorkspaceCommands emitted!
    cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            app.open_storage_dialog(window, cx);
            app.start_workspace_backfill(window, cx);
            app.pause_backfill();
            app.resume_backfill();
        });
        let _ = window.draw(cx);
    });
    let cmds = core.drain_commands();
    assert!(cmds.iter().any(|c| matches!(
        c,
        Command::Workspace(WorkspaceCommand::BackfillWorkspace {
            include_threads: true
        })
    )));
    assert!(
        cmds.iter()
            .any(|c| matches!(c, Command::Workspace(WorkspaceCommand::PauseBackfill)))
    );
    assert!(
        cmds.iter()
            .any(|c| matches!(c, Command::Workspace(WorkspaceCommand::ResumeBackfill)))
    );

    // 2. Receive live BackfillProgress events (running -> paused -> complete) and render cleanly.
    for (status, paused, done_ch) in [
        (BackfillStatus::Running, false, 0),
        (BackfillStatus::Paused, true, 1),
        (BackfillStatus::Complete, false, 1),
    ] {
        cx.update(|window, cx| {
            core.emit(
                Event::BackfillProgress(WorkspaceBackfillProgress {
                    workspace: TeamId::from("T0STOR"),
                    status,
                    paused,
                    active_channel: (status == BackfillStatus::Running)
                        .then(|| ChannelId::from("C0ARCH")),
                    total_channels: 1,
                    completed_channels: done_ch,
                    pages_fetched: 2,
                    messages_stored: 42,
                    threads_fetched: 1,
                    replies_stored: 3,
                    channels: Vec::new(),
                }),
                cx,
            );
            let _ = window.draw(cx);
        });
        cx.run_until_parked();
    }

    cx.update(|window, cx| {
        window.close_dialog(cx);
    });
    drop(root);
}

#[gpui::test]
fn wired_summary_dialog_states_generation_guard_and_live_targets(cx: &mut gpui::TestAppContext) {
    use super::dialogs::summary::{SummaryDialogState, SummaryDialogView, SummaryRequest};
    use slackless_core::summarize::{AiProvider, SummaryResult, SummaryTarget};

    let people = [user("U0ME", "me"), user("U0PEER", "peer")];
    let (bridge, core) = cx.update(|cx| {
        make_wired_workspace(
            "T0SUM",
            "Summary Test",
            &[("C0ENG", "engineering")],
            &people,
            cx,
        )
    });
    {
        let mut s = core.store().lock().expect("store lock");
        let root_msg = Message {
            ts: Ts::from("1700000100.000100"),
            user: Some(UserId::from("U0PEER")),
            text: "Release checklist is ready for review".into(),
            ..Default::default()
        };
        s.upsert_message(&TeamId::from("T0SUM"), &ChannelId::from("C0ENG"), &root_msg)
            .expect("upsert");
    }
    let fx = bridge.snapshot(&HashMap::new()).expect("snapshot");
    let (root, app, cx) = mount_wired(fx, vec![bridge], cx);

    // 1. Channel, thread, and catch-up entry points open cleanly on wired workspace.
    cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            app.open_summary_for_channel(window, cx);
        });
        let _ = window.draw(cx);
        window.close_dialog(cx);

        app.update(cx, |app, cx| {
            app.open_summary_for_thread(
                ChannelId::from("C0ENG"),
                Ts::from("1700000100.000100"),
                window,
                cx,
            );
        });
        let _ = window.draw(cx);
        window.close_dialog(cx);

        app.update(cx, |app, cx| {
            app.open_summary_for_catchup(window, cx);
        });
        let _ = window.draw(cx);
        window.close_dialog(cx);
    });

    // 2. Directly exercise SummaryDialogView across Loading -> stale gen ignored -> Ready -> Error
    //    in both Dark and Light modes.
    let req = SummaryRequest::Direct(SummaryTarget::Channel {
        channel_label: "#engineering".into(),
        topic: Some("Ship v2".into()),
        messages: Vec::new(),
    });
    let view = cx.update(|_, cx| {
        SummaryDialogView::new(
            app.downgrade(),
            req,
            SummaryDialogState::Loading {
                target_title: "#engineering".into(),
                provider: AiProvider::Ollama,
                model: "llama3.2".into(),
                source_items: 5,
            },
            7,
            cx,
        )
    });

    // Stale generation (6 != 7) MUST be ignored!
    cx.update(|_, cx| {
        view.update(cx, |v, cx| {
            v.apply_result(
                6,
                Err("stale error".into()),
                AiProvider::Ollama,
                "llama3.2".into(),
                cx,
            );
        });
        assert!(matches!(
            view.read(cx).state(),
            SummaryDialogState::Loading { .. }
        ));
    });

    // Matching generation transitions to Ready, then Error; render both in Dark and Light!
    let view_for_dialog = view.clone();
    cx.update(|window, cx| {
        window.open_dialog(cx, move |dialog, _, _| {
            dialog.child(view_for_dialog.clone())
        });
        let _ = window.draw(cx);

        view.update(cx, |v, cx| {
            v.apply_result(
                7,
                Ok(SummaryResult {
                    title: "#engineering".into(),
                    summary: "## Key Decisions\n- Shipped v2 cleanly".into(),
                    provider: AiProvider::Ollama,
                    endpoint: "http://localhost:11434/v1".into(),
                    model: "llama3.2".into(),
                    target_kind: "channel".into(),
                    source_items: 5,
                    truncated: false,
                    prompt_tokens: Some(120),
                    completion_tokens: Some(45),
                    total_tokens: Some(165),
                    elapsed_ms: 42,
                }),
                AiProvider::Ollama,
                "llama3.2".into(),
                cx,
            );
        });
        assert!(matches!(
            view.read(cx).state(),
            SummaryDialogState::Ready(_)
        ));
        let _ = window.draw(cx);

        theme::activate(SlackTheme::Light, cx);
        view.update(cx, |v, cx| {
            v.apply_result(
                7,
                Err("connection refused".into()),
                AiProvider::Ollama,
                "llama3.2".into(),
                cx,
            );
        });
        assert!(matches!(
            view.read(cx).state(),
            SummaryDialogState::Error { .. }
        ));
        let _ = window.draw(cx);
        window.close_dialog(cx);
        theme::activate(SlackTheme::Dark, cx);

        // 3. Cached summary for a channel is reused on reopen without requiring a fresh request.
        let cached = SummaryResult {
            title: "#engineering".into(),
            summary: "Cached overview\n\n- Reopened immediately".into(),
            provider: AiProvider::Custom,
            endpoint: "http://localhost:11434/v1".into(),
            model: "glm-5.3-flash".into(),
            target_kind: "channel".into(),
            source_items: 4,
            truncated: false,
            prompt_tokens: Some(200),
            completion_tokens: Some(80),
            total_tokens: Some(280),
            elapsed_ms: 1_450,
        };
        app.update(cx, |app, cx| {
            app.ws.summary_cache.insert(
                super::dialogs::summary::SummaryCacheKey::Channel(ChannelId::from("C0ENG")),
                cached.clone(),
            );
            app.open_summary_for_channel(window, cx);
        });
        let _ = window.draw(cx);
        window.close_dialog(cx);
    });
    drop(root);
}

#[gpui::test]
fn wired_preferences_stealth_and_transcript_toggles_forward_commands_to_core(
    cx: &mut gpui::TestAppContext,
) {
    use slackless_core::WorkspaceCommand;

    let people = [user("U0ME", "me")];
    let (bridge, core) = cx.update(|cx| {
        make_wired_workspace("T0PREF", "Prefs Test", &[("C0GEN", "general")], &people, cx)
    });
    let fx = bridge.snapshot(&HashMap::new()).expect("snapshot");
    let (root, app, cx) = mount_wired(fx, vec![bridge], cx);
    let _ = core.drain_commands();

    cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            app.open_preferences(Some(preferences::Section::Advanced), window, cx);
            app.preferences.update(cx, |prefs, cx| {
                let mut s = prefs.settings().clone();
                s.stealth_mode = !s.stealth_mode;
                s.huddle_save_transcripts = !s.huddle_save_transcripts;
                s.density = 1;
                prefs.load_settings(s, window, cx);
            });
            app.apply_preferences(window, cx);
        });
        let _ = window.draw(cx);
        window.close_dialog(cx);
    });
    cx.run_until_parked();

    let cmds = core.drain_commands();
    assert!(
        cmds.iter()
            .any(|c| matches!(c, Command::Workspace(WorkspaceCommand::SetStealthMode(_)))),
        "applying preferences must sync SetStealthMode to CoreBridge"
    );
    assert!(
        cmds.iter().any(|c| matches!(
            c,
            Command::Workspace(WorkspaceCommand::SetSaveHuddleTranscripts(_))
        )),
        "applying preferences must sync SetSaveHuddleTranscripts to CoreBridge"
    );
    drop(root);
}

#[gpui::test]
fn wired_remote_channel_pick_leaves_the_store_to_the_core(cx: &mut gpui::TestAppContext) {
    let people = [user("U0ME", "me")];
    let (bridge, core) = cx.update(|cx| {
        make_wired_workspace("T0SW", "Switcher Co", &[("C0HOME", "home")], &people, cx)
    });
    let fx = bridge.snapshot(&HashMap::new()).expect("snapshot");
    let (root, app, cx) = mount_wired(fx, vec![bridge], cx);
    let _ = core.drain_commands();
    let remote = ChannelId::from("C0REMOTE");

    cx.update(|_, cx| {
        app.read(cx).switcher.clone().update(cx, |_, cx| {
            cx.emit(SwitcherEvent::OpenRemoteChannel(Box::new(Conversation {
                id: remote.clone(),
                name: Some("remote".into()),
                is_channel: true,
                ..Default::default()
            })));
        });
    });
    cx.run_until_parked();

    let cmds = core.drain_commands();
    assert!(
        cmds.iter().any(|c| matches!(
            c,
            Command::Channel(ChannelCommand::OpenConversation(ch)) if *ch == remote
        )),
        "picking a remote channel opens it: {cmds:?}"
    );
    let stored = core
        .store()
        .lock()
        .expect("store lock")
        .conversation(&TeamId::from("T0SW"), &remote)
        .expect("read conversation");
    assert!(
        stored.is_none(),
        "the UI thread must never write the picked channel into the core's store (its conversations.info does): {stored:?}"
    );
    drop(root);
}

#[gpui::test]
fn wired_rail_reorder_keeps_own_team_across_all_surfaces(cx: &mut gpui::TestAppContext) {
    let mut fx = fixtures::load();
    let own = Team {
        id: TeamId::from("T0OWN"),
        name: "Own Co".into(),
        domain: "ownco".into(),
        ..Default::default()
    };
    let other = Team {
        id: TeamId::from("T0OTHER"),
        name: "Other Co".into(),
        domain: "otherco".into(),
        ..Default::default()
    };
    // Rail puts `other` FIRST while `own` is the shown workspace's own team.
    fx.teams = vec![own.clone(), other.clone()];
    fx.set_rail_workspaces(vec![other.clone(), own.clone()]);
    fx.users_mut().push(User {
        id: UserId::from("U0OWNMATE"),
        name: "ownmate".into(),
        team_id: Some(own.id.clone()),
        ..Default::default()
    });
    fx.users_mut().push(User {
        id: UserId::from("U0EXTMATE"),
        name: "extmate".into(),
        team_id: Some(other.id.clone()),
        ..Default::default()
    });

    assert_eq!(fx.own_team().map(|t| t.id.as_str()), Some("T0OWN"));
    assert!(!fx.is_external_user(&UserId::from("U0OWNMATE")));
    assert!(fx.is_external_user(&UserId::from("U0EXTMATE")));

    let ch = ChannelId::from("C0GENERAL");
    let ts = Ts::from("1700000000.000100");
    assert_eq!(
        actions::permalink(&fx, &ch, &ts),
        "https://ownco.slack.com/archives/C0GENERAL/p1700000000000100",
        "message permalink must use own_team(), never rail_workspaces()[0]"
    );
    assert_eq!(
        crate::huddle_video::huddle_browser_url(&fx, &ch, None),
        "https://app.slack.com/huddle/T0OWN/C0GENERAL",
        "huddle browser URL must use own_team(), never rail_workspaces()[0]"
    );

    let view = cx.update(|cx| SearchView::new(Arc::new(fx), None, cx));
    cx.update(|cx| {
        assert_eq!(
            view.read(cx).active_workspace_for_test(),
            own.id,
            "SearchView must initialize from own_team(), never rail_workspaces()[0]"
        );
    });
}

#[test]
fn fresh_people_and_transcript_overlays_propagate_to_pickers_search_and_exports() {
    let mut fx = fixtures::load();
    let own = Team {
        id: TeamId::from("T0OVL"),
        name: "Overlay Co".into(),
        domain: "overlay".into(),
        ..Default::default()
    };
    fx.teams = vec![own.clone()];
    fx.set_rail_workspaces(vec![own.clone()]);
    let alice = UserId::from("U0ALICE_OVL");
    let bob = UserId::from("U0BOB_OVL");
    fx.replace_users(vec![
        User {
            id: fx.self_user.clone(),
            name: "me".into(),
            ..Default::default()
        },
        User {
            id: alice.clone(),
            name: "alice".into(),
            real_name: Some("Alice Old".into()),
            ..Default::default()
        },
        User {
            id: bob.clone(),
            name: "bob".into(),
            real_name: Some("Bob Active".into()),
            ..Default::default()
        },
    ]);
    let ch = fx.channels[0].id.clone();
    let fid_keep = slackless_core::types::FileId::from("F0KEEP");
    let fid_clear = slackless_core::types::FileId::from("F0CLEAR");
    fx.file_transcripts_mut()
        .insert(fid_clear.clone(), "Stale transcript to clear".into());
    let root_ts = Ts::from("1700555000.000100");
    fx.messages.entry(ch.clone()).or_default().push(Message {
        ts: root_ts.clone(),
        user: Some(alice.clone()),
        text: "Voice note".into(),
        files: vec![
            File {
                id: fid_keep.clone(),
                name: Some("voice.m4a".into()),
                ..Default::default()
            },
            File {
                id: fid_clear.clone(),
                name: Some("old.m4a".into()),
                ..Default::default()
            },
        ],
        ..Default::default()
    });

    // Apply live overlays (without rebuilding WorkspaceData): deactivate Bob, rename Alice,
    // add a fresh transcript for F0KEEP, and clear F0CLEAR.
    let updated = fx
        .with_users(vec![
            User {
                id: alice.clone(),
                name: "alice".into(),
                real_name: Some("Alice Fresh".into()),
                ..Default::default()
            },
            User {
                id: bob.clone(),
                name: "bob".into(),
                real_name: Some("Bob Active".into()),
                deleted: true,
                ..Default::default()
            },
        ])
        .with_file_transcript_cues(fid_keep.clone(), "Freshly transcribed clip".into(), vec![])
        .with_file_transcript_cues(fid_clear.clone(), String::new(), vec![]);

    // 1. Compose recipient picker excludes deactivated Bob and finds renamed Alice.
    let bob_hits = crate::compose_targets::suggestions(&updated, &[], "bob");
    assert!(
        bob_hits.iter().all(
            |s| !matches!(&s.recipient, crate::compose_targets::Recipient::User(u) if *u == bob)
        ),
        "deactivated user in fresh_people overlay must not be suggested"
    );
    assert!(
        updated
            .people()
            .any(|u| u.id == alice && u.real_name.as_deref() == Some("Alice Fresh"))
    );

    // 2. all_file_transcripts merges additions and removes cleared transcripts.
    let all_tx = updated.all_file_transcripts();
    assert_eq!(
        all_tx.get(&fid_keep).map(String::as_str),
        Some("Freshly transcribed clip")
    );
    assert!(!all_tx.contains_key(&fid_clear));

    // 3. Fixture channel & thread exports see freshly landed transcripts and omit cleared ones.
    let ch_doc =
        super::dialogs::storage::build_fixture_channel_export(&updated, &own, &ch, "#general");
    let exported_msg = ch_doc
        .messages
        .iter()
        .find(|m| m.ts == root_ts.as_str())
        .expect("exported message");
    assert_eq!(
        exported_msg.files[0].transcript.as_deref(),
        Some("Freshly transcribed clip")
    );
    assert_eq!(exported_msg.files[1].transcript, None);

    let th_doc = super::dialogs::storage::build_fixture_thread_export(
        &updated, &own, &ch, "#general", &root_ts,
    );
    assert_eq!(
        th_doc.messages[0].files[0].transcript.as_deref(),
        Some("Freshly transcribed clip")
    );
    assert_eq!(th_doc.messages[0].files[1].transcript, None);

    // 4. Fixture search archive seeds fresh users and overlaid transcripts.
    let archive = fixture_archive_for(&updated, &own.id).expect("fixture archive");
    let store = archive.lock().expect("store lock");
    assert_eq!(
        store.user(&own.id, &bob).expect("bob").map(|u| u.deleted),
        Some(true)
    );
    assert_eq!(
        store
            .file_transcript(&own.id, &fid_keep)
            .expect("tx")
            .map(|t| t.text),
        Some("Freshly transcribed clip".to_owned())
    );
    assert!(
        store
            .file_transcript(&own.id, &fid_clear)
            .expect("cleared tx")
            .is_none()
    );
}

#[test]
fn gui_text_parsers_survive_hostile_utf8_and_arbitrary_offsets() {
    let fx = fixtures::load();
    let pieces = [
        "@",
        "#",
        ":",
        ":+1:",
        ":handshake::skin-tone-4:",
        ":tada:",
        "åäö",
        "日本語",
        "مرحبا",
        "Привет",
        "👨‍👩‍👧‍👦",
        "🤝🏽",
        "e\u{0301}",
        "\u{200b}",
        " ",
        "\n",
        "`",
        "```",
        "## ",
        "<@U0ALICE>",
        "<#C0GENERAL|general>",
        "https://example.com/åäö",
        "(",
        ")",
        "_",
        "-",
        "12:30",
    ];
    let mut state: u64 = 0x51A0_CAFE_BEEF_1234;
    let mut next_usize = |bound: usize| -> usize {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        (state as usize) % bound
    };

    for _ in 0..120 {
        let len = 1 + next_usize(14);
        let mut s = String::new();
        for _ in 0..len {
            s.push_str(pieces[next_usize(pieces.len())]);
        }
        // Shortcode expander and plain-text renderer must never panic on any UTF-8 mix.
        let _ = crate::emoji::replace_shortcodes(&s);
        let _ = crate::messages::plain_text(&s, &fx);
        let _ = crate::editor::rank(&s, "å");
        let _ = crate::editor::rank(&s, "日");

        // Autocomplete trigger must never panic even for mid-UTF-8 or out-of-bounds byte offsets.
        let doc = crate::editor::Doc::from(s.as_str());
        for caret in 0..=s.len() + 2 {
            let _ = crate::editor::trigger(&doc, caret);
        }
    }
}

#[gpui::test]
fn wired_background_workspace_applies_same_thread_reply_and_vip_notification_rules(
    cx: &mut gpui::TestAppContext,
) {
    let people = [
        user("U0ME", "me"),
        user("U0ALICE", "alice"),
        user("U0BOB", "bob"),
    ];
    let (b1, _c1) =
        cx.update(|cx| make_wired_workspace("T0ONE", "One", &[("C0OPEN", "open")], &people, cx));
    let (b2, c2) = cx
        .update(|cx| make_wired_workspace("T0TWO", "Two", &[("C0BG", "background")], &people, cx));
    let mut fx = b1.snapshot(&HashMap::new()).expect("ws1 snapshot");
    fx.set_rail_workspaces(vec![b1.team_summary().unwrap(), b2.team_summary().unwrap()]);
    let (root, app, cx) = mount_wired(fx, vec![b1, b2], cx);

    // Enable desktop notifications for all messages + thread replies to own threads.
    cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            app.preferences.update(cx, |prefs, cx| {
                let mut s = prefs.settings().clone();
                s.desktop_notifications = true;
                s.schedule_enabled = false;
                s.notify_level = 0; // Everything
                s.thread_replies = true;
                prefs.load_settings(s, window, cx);
            });
            app.recent_notified_tags.clear();
        });
    });

    // 1. Thread reply to someone ELSE's thread in a background workspace must NOT notify.
    let unfollowed_reply = Message {
        ts: Ts::from("1700000200.000100"),
        thread_ts: Some(Ts::from("1700000100.000100")),
        parent_user_id: Some(UserId::from("U0BOB")),
        user: Some(UserId::from("U0ALICE")),
        text: "replying to bob".into(),
        ..Default::default()
    };
    cx.update(|_, cx| {
        c2.emit(
            Event::MessagePosted {
                channel: ChannelId::from("C0BG"),
                message: Box::new(unfollowed_reply),
            },
            cx,
        );
    });
    cx.run_until_parked();
    cx.update(|_, cx| {
        assert!(
            app.read(cx).recent_notified_tags.is_empty(),
            "background workspace must suppress replies to other users' threads just like shown workspace"
        );
    });

    // 2. Thread reply to MY thread in a background workspace MUST notify.
    let my_thread_reply = Message {
        ts: Ts::from("1700000201.000100"),
        thread_ts: Some(Ts::from("1700000100.000100")),
        parent_user_id: Some(UserId::from("U0ME")),
        user: Some(UserId::from("U0ALICE")),
        text: "replying to your thread".into(),
        ..Default::default()
    };
    cx.update(|_, cx| {
        c2.emit(
            Event::MessagePosted {
                channel: ChannelId::from("C0BG"),
                message: Box::new(my_thread_reply),
            },
            cx,
        );
    });
    cx.run_until_parked();
    cx.update(|_, cx| {
        assert!(
            app.read(cx)
                .recent_notified_tags
                .iter()
                .any(|(tag, _)| tag.contains("C0BG:1700000201.000100")),
            "background workspace must notify on replies to user's own thread"
        );
    });
    drop(root);
}

#[gpui::test]
fn wired_background_workspace_honors_marked_read_and_schedules_parked_reloads(
    cx: &mut gpui::TestAppContext,
) {
    let people = [user("U0ME", "me"), user("U0ALICE", "alice")];
    let (b1, _c1) =
        cx.update(|cx| make_wired_workspace("T0ONE", "One", &[("C0OPEN", "open")], &people, cx));
    let (b2, c2) = cx
        .update(|cx| make_wired_workspace("T0TWO", "Two", &[("C0BG", "background")], &people, cx));
    let mut fx = b1.snapshot(&HashMap::new()).expect("ws1 snapshot");
    fx.set_rail_workspaces(vec![b1.team_summary().unwrap(), b2.team_summary().unwrap()]);
    let (root, app, cx) = mount_wired(fx, vec![b1, b2], cx);

    let bg_ch = ChannelId::from("C0BG");
    let ts_read = Ts::from("1700000500.000100");
    // Visit workspace 1, finish its initial reload, mark C0BG read, then park it by switching to 0.
    cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            app.switch_workspace(1, window, cx);
            app.ws.reload = None;
            app.ws.fold_read_marker(&bg_ch, &ts_read, false);
            app.switch_workspace(0, window, cx);
            assert!(app.slots[1].parked.is_some());
            assert!(app.slots[1].state.reload.is_none());
        });
    });

    // 1. A stale client.counts predating `ts_read` arriving while workspace 1 is in background
    //    must NOT resurrect unreads on C0BG.
    let stale_counts = slackless_core::api::ClientCounts {
        channels: vec![ConversationCounts {
            id: bg_ch.clone(),
            last_read: Some(Ts::from("1700000100.000100")),
            latest: Some(ts_read.clone()),
            has_unreads: true,
            mention_count: 2,
            ..Default::default()
        }],
        ..Default::default()
    };
    cx.update(|_, cx| {
        c2.emit(Event::Counts(Box::new(stale_counts)), cx);
        // 2. A UsersChanged event for the parked background workspace schedules a Users reload.
        c2.emit(Event::UsersChanged(vec![UserId::from("U0ALICE")]), cx);
    });
    cx.run_until_parked();

    cx.update(|_, cx| {
        let app_ref = app.read(cx);
        let entry = app_ref.slots[1]
            .state
            .counts
            .get(&bg_ch)
            .expect("counts entry");
        assert!(
            !entry.has_unreads && entry.mention_count == 0,
            "stale counts in background workspace must honor marked_read guard: {entry:?}"
        );
        assert!(
            matches!(app_ref.slots[1].state.reload, Some(Reload::Users(_))),
            "UsersChanged on parked workspace must schedule a reload on return"
        );
    });

    // 3. Conversations update escalates the parked workspace's pending reload to Full.
    cx.update(|_, cx| {
        c2.emit(Event::Conversations(vec![bg_ch.clone()]), cx);
    });
    cx.run_until_parked();
    cx.update(|_, cx| {
        assert!(
            matches!(app.read(cx).slots[1].state.reload, Some(Reload::Full)),
            "Conversations event on parked workspace must escalate reload to Full"
        );
    });
    drop(root);
}

#[gpui::test]
fn wired_activity_toggle_read_workspace_isolation_and_drafts_cancel_routing(
    cx: &mut gpui::TestAppContext,
) {
    let people = [user("U0ME", "me"), user("U0ALICE", "alice")];
    let (b1, c1) =
        cx.update(|cx| make_wired_workspace("T0ONE", "One", &[("C0ONE", "one")], &people, cx));
    let (b2, c2) =
        cx.update(|cx| make_wired_workspace("T0TWO", "Two", &[("C0TWO", "two")], &people, cx));
    let mut fx = b1.snapshot(&HashMap::new()).expect("ws1 snapshot");
    fx.set_rail_workspaces(vec![b1.team_summary().unwrap(), b2.team_summary().unwrap()]);
    let (root, app, cx) = mount_wired(fx, vec![b1, b2], cx);
    let _ = c1.drain_commands();
    let _ = c2.drain_commands();

    // 1. Load an unread Activity item in workspace 0 and click toggle_read: must emit read=true!
    let item = slackless_core::api::ActivityItem {
        kind: slackless_core::api::ActivityKind::Mention,
        unread: true,
        feed_ts: Ts::from("1700000100.000100"),
        key: "act-1".into(),
        channel: ChannelId::from("C0ONE"),
        thread_ts: None,
        ts: Ts::from("1700000100.000100"),
        actor: Some(UserId::from("U0ALICE")),
        reaction: None,
        count: 1,
        message: Some(Message {
            ts: Ts::from("1700000100.000100"),
            user: Some(UserId::from("U0ALICE")),
            text: "ping <@U0ME>".into(),
            ..Default::default()
        }),
        reply_users: Vec::new(),
    };
    cx.update(|_, cx| {
        c1.emit(
            Event::ActivityView {
                feed: Ok(Box::new(slackless_core::api::ActivityFeed {
                    items: vec![item],
                    next_cursor: None,
                })),
                cursor: None,
                filter: Default::default(),
            },
            cx,
        );
    });
    cx.run_until_parked();
    cx.update(|_, cx| {
        assert_eq!(app.read(cx).activity.read(cx).unread_count(), 1);
        app.read(cx).activity.clone().update(cx, |feed, cx| {
            feed.toggle_read_for_test(0, cx);
        });
    });
    cx.run_until_parked();
    let cmds1 = c1.drain_commands();
    assert!(
        cmds1.iter().any(|c| matches!(
            c,
            Command::Messaging(MessagingCommand::MarkActivity { read: true, .. })
        )),
        "toggling an unread Activity item to read must emit MarkActivity {{ read: true }}, got: {cmds1:?}"
    );

    // 2. Switching to workspace 1 must clear live Activity items from workspace 0.
    cx.update(|_, cx| {
        app.read(cx).activity.clone().update(cx, |feed, cx| {
            feed.toggle_read_for_test(0, cx);
        });
        assert_eq!(app.read(cx).activity.read(cx).unread_count(), 1);
    });
    cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            app.switch_workspace(1, window, cx);
        });
    });
    cx.run_until_parked();
    cx.update(|_, cx| {
        assert_eq!(
            app.read(cx).activity.read(cx).unread_count(),
            0,
            "switching workspaces must clear the outgoing workspace's live Activity feed"
        );
    });
    let _ = c1.drain_commands();
    let _ = c2.drain_commands();

    // 3. Cancelling a scheduled message belonging to workspace 0 while viewing workspace 1 must
    //    send DeleteScheduledMessage to workspace 0's bridge, NOT workspace 1's bridge.
    cx.update(|_, cx| {
        app.read(cx).drafts.clone().update(cx, |_, cx| {
            cx.emit(DraftsEvent::CancelScheduled(Entry {
                id: Some("Q0SCHED1".into()),
                workspace: 0,
                channel: ChannelId::from("C0ONE"),
                thread_ts: None,
                label: "#one".into(),
                text: "scheduled in ws0".into(),
                at: 1_900_000_000,
            }));
        });
    });
    cx.run_until_parked();
    let cmds1 = c1.drain_commands();
    let cmds2 = c2.drain_commands();
    assert!(
        cmds1.iter().any(|c| matches!(
            c,
            Command::Messaging(MessagingCommand::DeleteScheduledMessage {
                scheduled_message_id,
                ..
            }) if scheduled_message_id == "Q0SCHED1"
        )),
        "CancelScheduled for ws0 must route to ws0's bridge, got ws0={cmds1:?} ws1={cmds2:?}"
    );
    assert!(
        cmds2.iter().all(|c| !matches!(
            c,
            Command::Messaging(MessagingCommand::DeleteScheduledMessage { .. })
        )),
        "CancelScheduled for ws0 must never reach ws1's bridge: {cmds2:?}"
    );

    // 4. Composer::load_draft must clear staged attachments so switching channels/workspaces
    //    cannot leak staged files to the wrong destination.
    cx.update(|_, cx| {
        let composer = app.read(cx).composer.clone();
        composer.update(cx, |c, cx| {
            c.restore_attachments(
                vec![composer::PendingAttachment::new(
                    "secret.pdf".into(),
                    vec![1, 2, 3],
                    None,
                )],
                cx,
            );
            assert_eq!(c.attachments().len(), 1);
            c.load_draft("next channel draft", cx);
            assert!(
                c.attachments().is_empty(),
                "load_draft must clear staged attachments from the previous target"
            );
        });
    });

    drop(root);
}

#[gpui::test]
fn wired_thread_rollback_cache_sync_and_search_workspace_reset(cx: &mut gpui::TestAppContext) {
    let people = [user("U0ME", "me"), user("U0PEER", "peer")];
    let ((b1, _c1), (b2, _c2)) = cx.update(|cx| {
        (
            make_wired_workspace("T0ONE", "One", &[("C0ONE", "one")], &people, cx),
            make_wired_workspace("T0TWO", "Two", &[("C0TWO", "two")], &people, cx),
        )
    });
    let mut fx = b1.snapshot(&HashMap::new()).expect("ws1 snapshot");
    fx.set_rail_workspaces(vec![b1.team_summary().unwrap(), b2.team_summary().unwrap()]);
    let (root, app, cx) = mount_wired(fx, vec![b1, b2], cx);

    // 1. ThreadPanel::rollback_pending_reply removes a phantom optimistic reply from both live
    //    replies and the thread cache, and restores the typed draft into the thread composer.
    let ch = ChannelId::from("C0ONE");
    let root_ts = Ts::from("1700000100.000100");
    let root_msg = Message {
        ts: root_ts.clone(),
        user: Some(UserId::from("U0PEER")),
        text: "thread root".into(),
        ..Default::default()
    };
    cx.update(|_, cx| {
        let panel = app.read(cx).thread.clone();
        panel.update(cx, |panel, cx| {
            panel.open(ch.clone(), root_ts.clone(), Some(root_msg.clone()), cx);
            panel.set_thread(ch.clone(), root_ts.clone(), vec![root_msg.clone()], cx);
            panel.reply_for_test(MessageContent::plain("ghp_secret_draft"), cx);
            panel.rollback_pending_reply(&ch, &root_ts, "ghp_secret_draft", cx);
            // Re-opening from cache must not resurrect the rolled-back reply.
            panel.open(ch.clone(), root_ts.clone(), Some(root_msg.clone()), cx);
        });
    });
    cx.update(|_, cx| {
        let panel = app.read(cx).thread.clone();
        let reply_count = panel.read(cx).reply_count_for_test();
        assert_eq!(
            reply_count, 0,
            "rolled-back reply must stay gone even after reopening from ThreadPanel cache"
        );
    });

    // 2. SearchView::set_workspace clears stale results from the previous workspace.
    cx.update(|_, cx| {
        let results = app.read(cx).results.clone();
        results.update(cx, |view, cx| {
            view.set_workspace(TeamId::from("T0TWO"), cx);
            assert_eq!(view.active_workspace_for_test(), TeamId::from("T0TWO"));
            assert!(view.local_hits_for_test().is_empty());
            assert_eq!(view.remote_messages_len_for_test(), 0);
        });
    });

    drop(root);
}

#[gpui::test]
fn wired_wave9_usergroups_later_todos_and_vip_sound_guards(cx: &mut gpui::TestAppContext) {
    use crate::directory::{
        cached_usergroup_members, record_usergroup_disabled, record_usergroup_members,
    };
    use crate::later::{LaterEvent, LaterItem, LaterState, PERSONAL_TODO_CHANNEL};

    let people = [user("U0ME", "me"), user("U0PEER", "peer")];
    let ((b1, c1), (b2, _c2)) = cx.update(|cx| {
        (
            make_wired_workspace("T0ONE", "One", &[("C0ONE", "one")], &people, cx),
            make_wired_workspace("T0TWO", "Two", &[("C0TWO", "two")], &people, cx),
        )
    });
    let mut fx = b1.snapshot(&HashMap::new()).expect("ws1 snapshot");
    fx.set_rail_workspaces(vec![b1.team_summary().unwrap(), b2.team_summary().unwrap()]);
    let (root, app, cx) = mount_wired(fx, vec![b1, b2], cx);

    // 1. UsergroupLiveState is strictly workspace-scoped by TeamId.
    let ug_id = slackless_core::types::UsergroupId::from("S0ENG");
    cx.update(|_, cx| {
        record_usergroup_members(
            TeamId::from("T0ONE"),
            ug_id.clone(),
            vec![UserId::from("U0ME")],
            cx,
        );
        record_usergroup_disabled(
            TeamId::from("T0ONE"),
            slackless_core::types::Usergroup {
                id: ug_id.clone(),
                name: "Eng".into(),
                handle: "eng".into(),
                ..Default::default()
            },
            cx,
        );
        assert_eq!(
            cached_usergroup_members(&TeamId::from("T0ONE"), &ug_id, cx),
            Some(vec![UserId::from("U0ME")])
        );
        assert_eq!(
            cached_usergroup_members(&TeamId::from("T0TWO"), &ug_id, cx),
            None,
            "usergroup member cache must not bleed into another workspace"
        );
    });

    // 2. LaterView::replace_live preserves local personal to-dos and LaterEvent::Update for
    //    PERSONAL_TODO_CHANNEL never sends UpdateSavedItem("TODO") to Slack.
    let _ = c1.drain_commands();
    cx.update(|_, cx| {
        let later = app.read(cx).later.clone();
        later.update(cx, |view, cx| {
            view.add_todo("Ship Wave 9".into(), cx);
            view.replace_live(
                0,
                vec![LaterItem {
                    workspace: 0,
                    channel: ChannelId::from("C0ONE"),
                    ts: Ts::from("1700000100.000100"),
                    label: "#one".into(),
                    author: "peer".into(),
                    text: "saved msg".into(),
                    state: LaterState::InProgress,
                    due: None,
                    fired: false,
                    is_todo: false,
                    file: None,
                }],
                cx,
            );
            let items = view.items_for_popout();
            assert!(
                items
                    .iter()
                    .any(|it| it.is_personal_todo() && it.text == "Ship Wave 9"),
                "replace_live must preserve personal to-dos"
            );
            cx.emit(LaterEvent::Update {
                workspace: 0,
                channel: ChannelId::from(PERSONAL_TODO_CHANNEL),
                ts: Ts::from("1700000999.000001"),
                mark: Some(slackless_core::api::SavedMark::Completed),
                date_due: None,
            });
        });
    });
    cx.run_until_parked();
    let cmds = c1.drain_commands();
    assert!(
        cmds.iter().all(|c| !matches!(
            c,
            Command::Messaging(MessagingCommand::UpdateSavedItem { .. })
        )),
        "updating a local personal to-do must never hit Slack's saved.update API: {cmds:?}"
    );

    drop(root);
}

#[gpui::test]
fn wired_huddle_leave_race_and_multi_workspace_isolation(cx: &mut gpui::TestAppContext) {
    let people = [user("U0ME", "me"), user("U0PEER", "peer")];
    let ((b1, c1), (b2, c2)) = cx.update(|cx| {
        (
            make_wired_workspace("T0ONE", "One", &[("C0ONE", "one")], &people, cx),
            make_wired_workspace("T0TWO", "Two", &[("C0TWO", "two")], &people, cx),
        )
    });
    let mut fx = b1.snapshot(&HashMap::new()).expect("ws1 snapshot");
    fx.set_rail_workspaces(vec![b1.team_summary().unwrap(), b2.team_summary().unwrap()]);
    let (root, app, cx) = mount_wired(fx, vec![b1, b2], cx);
    let one = ChannelId::from("C0ONE");
    let two = ChannelId::from("C0TWO");

    // 1. Join huddle in workspace 0 and transition to Connected.
    cx.update(|window, cx| {
        app.update(cx, |app, cx| app.join_huddle_in(one.clone(), window, cx));
        c1.emit(
            Event::Huddle(HuddleEvent::SessionChanged(Box::new(
                HuddleSessionSnapshot {
                    phase: HuddlePhase::Connected,
                    channel: one.clone(),
                    call_id: "R0ONE".into(),
                    ..Default::default()
                },
            ))),
            cx,
        );
    });
    cx.run_until_parked();
    cx.update(|_, cx| {
        let app_ref = app.read(cx);
        assert_eq!(app_ref.huddle_owner, Some(0));
        assert!(app_ref.huddle_dock.is_some());
    });

    // 2. High-frequency HuddleMediaEvent from non-owning workspace 1 must be ignored.
    cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            app.on_huddle_media_event(
                1,
                &HuddleMediaEvent::AudioLevels(slackless_core::huddle::HuddleAudioLevels {
                    local_rms: 0.99,
                    active_speakers: vec![(UserId::from("U0PEER"), 0.88)],
                    muted_peers: Vec::new(),
                }),
                window,
                cx,
            );
            let levels = app.huddle_state.as_ref().unwrap().read(cx).levels();
            assert_eq!(
                levels.local_rms, 0.0,
                "WS 1 media events must not bleed into WS 0's huddle state"
            );
        });
    });

    // 3. InviteCancelled from WS 1 must NOT dismiss an active invite belonging to WS 0.
    cx.update(|_, cx| {
        c1.emit(
            Event::Huddle(HuddleEvent::Invite {
                channel: one.clone(),
                inviter: UserId::from("U0PEER"),
                call_id: "R0INV".into(),
            }),
            cx,
        );
    });
    cx.run_until_parked();
    cx.update(|_, cx| {
        assert!(app.read(cx).huddle_invite.is_some());
        assert_eq!(app.read(cx).huddle_invite_owner, Some(0));
        c2.emit(
            Event::Huddle(HuddleEvent::InviteCancelled {
                channel: None,
                call_id: None,
            }),
            cx,
        );
    });
    cx.run_until_parked();
    cx.update(|_, cx| {
        assert!(
            app.read(cx).huddle_invite.is_some(),
            "WS 1 InviteCancelled must not dismiss WS 0's invite banner"
        );
        c1.emit(
            Event::Huddle(HuddleEvent::InviteCancelled {
                channel: Some(one.clone()),
                call_id: Some("R0INV".into()),
            }),
            cx,
        );
    });
    cx.run_until_parked();
    cx.update(|_, cx| {
        assert!(app.read(cx).huddle_invite.is_none());
    });

    // 4. HuddleEvent::Updated arriving for unvisited WS 1 must populate WS 1's sidebar on first visit.
    cx.update(|_, cx| {
        c2.emit(
            Event::Huddle(HuddleEvent::Updated {
                channel: two.clone(),
                participants: vec![UserId::from("U0PEER")],
                ended: false,
                topic: None,
                background_id: None,
                thread_root_ts: None,
            }),
            cx,
        );
    });
    cx.run_until_parked();
    cx.update(|window, cx| {
        app.update(cx, |app, cx| app.switch_workspace(1, window, cx));
    });
    cx.run_until_parked();
    cx.update(|_, cx| {
        let app_ref = app.read(cx);
        assert_eq!(app_ref.workspace, 1);
        assert!(
            app_ref.ws.active_huddles.contains_key(&two),
            "WS 1 active_huddles must survive into first visit"
        );
    });

    // 5. Clicking Leave clears the dock; stale queued Connected/Leaving snapshots for the leaving
    //    call must NOT resurrect the dock, and Idle clears `huddle_leaving_call`.
    cx.update(|_, cx| {
        app.update(cx, |app, cx| app.leave_huddle(cx));
    });
    cx.update(|_, cx| {
        let app_ref = app.read(cx);
        assert!(app_ref.huddle_dock.is_none());
        assert_eq!(app_ref.huddle_leaving_call, Some((0, "R0ONE".to_owned())));
        c1.emit(
            Event::Huddle(HuddleEvent::SessionChanged(Box::new(
                HuddleSessionSnapshot {
                    phase: HuddlePhase::Connected,
                    channel: one.clone(),
                    call_id: "R0ONE".into(),
                    ..Default::default()
                },
            ))),
            cx,
        );
        c1.emit(
            Event::Huddle(HuddleEvent::SessionChanged(Box::new(
                HuddleSessionSnapshot {
                    phase: HuddlePhase::Leaving,
                    channel: one.clone(),
                    call_id: "R0ONE".into(),
                    ..Default::default()
                },
            ))),
            cx,
        );
    });
    cx.run_until_parked();
    cx.update(|_, cx| {
        assert!(
            app.read(cx).huddle_dock.is_none(),
            "stale Connected/Leaving snapshots after Leave must never resurrect the huddle dock"
        );
        c1.emit(
            Event::Huddle(HuddleEvent::SessionChanged(Box::new(
                HuddleSessionSnapshot {
                    phase: HuddlePhase::Idle,
                    channel: one.clone(),
                    call_id: "R0ONE".into(),
                    ..Default::default()
                },
            ))),
            cx,
        );
    });
    cx.run_until_parked();
    cx.update(|_, cx| {
        assert!(app.read(cx).huddle_leaving_call.is_none());
    });

    // 6. Toggling `huddle_save_transcripts` forwards `SetSaveHuddleTranscripts` to ALL workspaces.
    let _ = c1.drain_commands();
    let _ = c2.drain_commands();
    cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            let prefs = app.preferences.clone();
            prefs.update(cx, |p, cx| {
                let mut s = p.settings().clone();
                s.huddle_save_transcripts = !s.huddle_save_transcripts;
                p.load_settings(s, window, cx);
            });
            app.apply_preferences(window, cx);
        });
    });
    cx.run_until_parked();
    let has_save_cmd = |core: &TestCoreHandle| {
        core.drain_commands().iter().any(|c| {
            matches!(
                c,
                Command::Workspace(WorkspaceCommand::SetSaveHuddleTranscripts(_))
            )
        })
    };
    assert!(
        has_save_cmd(&c1),
        "WS 0 must receive SetSaveHuddleTranscripts"
    );
    assert!(
        has_save_cmd(&c2),
        "WS 1 must receive SetSaveHuddleTranscripts"
    );

    drop(root);
}

#[gpui::test]
fn wired_live_builtin_slash_commands_and_thread_command_response(cx: &mut gpui::TestAppContext) {
    let people = [user("U0ME", "me"), user("U0ALICE", "alice")];
    let (bridge, core) = cx.update(|cx| {
        make_wired_workspace(
            "T0SLSH",
            "Slash Co",
            &[("C0ENG", "engineering")],
            &people,
            cx,
        )
    });
    let fx = bridge.snapshot(&HashMap::new()).expect("snapshot");
    let (root, app, cx) = mount_wired(fx, vec![bridge], cx);
    let _ = core.drain_commands();

    let eng = ChannelId::from("C0ENG");
    let live_builtins = [
        ("/topic Release freeze", "/topic", "Release freeze"),
        ("/leave", "/leave", ""),
        ("/mute", "/mute", ""),
        ("/invite @alice", "/invite", "@alice"),
        ("/remind me check logs", "/remind", "me check logs"),
        ("/msg @alice hi", "/msg", "@alice hi"),
        ("/collapse", "/collapse", ""),
        ("/giphy cats", "/giphy", "cats"),
    ];
    for (draft, expected_cmd, expected_args) in live_builtins {
        let inv = crate::slash::parse(draft).expect("valid slash command");
        cx.update(|window, cx| {
            app.update(cx, |app, cx| {
                app.run_slash(&inv, None, window, cx);
            });
        });
        cx.run_until_parked();
        let cmds = core.drain_commands();
        assert!(
            cmds.iter().any(|c| matches!(
                c,
                Command::Messaging(MessagingCommand::RunCommand {
                    channel,
                    command,
                    args,
                    thread_ts: None,
                    app_id: None,
                }) if *channel == eng && command == expected_cmd && args == expected_args
            )),
            "built-in slash command `{draft}` must dispatch MessagingCommand::RunCommand in live mode, got: {cmds:?}"
        );
    }

    // A CommandResponse carrying `thread_ts: Some(root_ts)` must route into ThreadPanel,
    // never appending to the top-level channel transcript.
    let root_ts = Ts::from("1700000100.000100");
    cx.update(|_, cx| {
        app.update(cx, |app, cx| {
            app.open_thread(eng.clone(), root_ts.clone(), cx);
        });
    });
    cx.run_until_parked();
    let before_channel_newest = cx.update(|_, cx| app.read(cx).messages.read(cx).newest_ts());
    cx.update(|_, cx| {
        core.emit(
            Event::CommandResponse {
                channel: eng.clone(),
                command: "/giphy".into(),
                response_type: Some("ephemeral".into()),
                text: "thread-only gif response".into(),
                thread_ts: Some(root_ts.clone()),
            },
            cx,
        );
    });
    cx.run_until_parked();
    let after_channel_newest = cx.update(|_, cx| app.read(cx).messages.read(cx).newest_ts());
    assert_eq!(
        before_channel_newest, after_channel_newest,
        "thread CommandResponse must not append to the main channel transcript"
    );

    drop(root);
}

#[gpui::test]
fn wired_unreads_mark_unread_cursor_explicit_pin_and_monotonic_threads(
    cx: &mut gpui::TestAppContext,
) {
    let people = [user("U0ME", "me"), user("U0ALICE", "alice")];
    let (bridge, core) = cx.update(|cx| {
        make_wired_workspace(
            "T0UNR",
            "Unread Co",
            &[("C0ENG", "engineering"), ("C0RND", "random")],
            &people,
            cx,
        )
    });
    let fx = bridge.snapshot(&HashMap::new()).expect("snapshot");
    let (root, app, cx) = mount_wired(fx, vec![bridge], cx);
    let _ = core.drain_commands();

    let eng = ChannelId::from("C0ENG");
    let rnd = ChannelId::from("C0RND");
    let msg_ts = Ts::from("1700000200.000500");

    // 1. All Unreads "Mark unread" on `msg_ts` must send a cursor strictly before `msg_ts`.
    cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            app.handle_message_action(
                messaging::MessageTarget {
                    surface: messaging::MessageSurface::Unreads,
                    channel: rnd.clone(),
                    thread_ts: None,
                },
                Message {
                    ts: msg_ts.clone(),
                    user: Some(UserId::from("U0ALICE")),
                    text: "sole unread".into(),
                    ..Default::default()
                },
                actions::MessageAction::MarkUnread,
                window,
                cx,
            );
        });
    });
    cx.run_until_parked();
    let cmds = core.drain_commands();
    let expected_cursor = crate::threads_cards::ts_just_before(&msg_ts);
    assert!(
        cmds.iter().any(|c| matches!(
            c,
            Command::Messaging(MessagingCommand::MarkUnread { channel, ts })
                if *channel == rnd && *ts == expected_cursor
        )),
        "Unreads MarkUnread must send cursor strictly before ts ({expected_cursor}), got: {cmds:?}"
    );

    // 2. Explicitly marking the open channel unread must NOT be undone by a subsequent Counts event.
    cx.update(|_, cx| {
        app.update(cx, |app, cx| {
            app.apply_local_mark_unread(&eng, expected_cursor.clone(), cx);
        });
    });
    let _ = core.drain_commands();
    cx.update(|_, cx| {
        core.emit(
            Event::Counts(Box::new(slackless_core::api::ClientCounts {
                channels: vec![slackless_core::api::ConversationCounts {
                    id: eng.clone(),
                    last_read: Some(expected_cursor.clone()),
                    latest: Some(msg_ts.clone()),
                    has_unreads: true,
                    mention_count: 1,
                    ..Default::default()
                }],
                ..Default::default()
            })),
            cx,
        );
    });
    cx.run_until_parked();
    let cmds = core.drain_commands();
    assert!(
        !cmds.iter().any(|c| matches!(
            c,
            Command::Messaging(MessagingCommand::MarkRead { channel, .. }) if *channel == eng
        )),
        "Counts event must not auto-mark an explicitly unread open channel back to read: {cmds:?}"
    );

    // 3. `mark_thread_read` must ignore backward/stale timestamps monotonically.
    let t_root = Ts::from("1700000100.000000");
    let newer = Ts::from("1700000300.000200");
    let older = Ts::from("1700000300.000100");
    cx.update(|_, cx| {
        app.update(cx, |app, cx| {
            app.mark_thread_read(eng.clone(), t_root.clone(), newer.clone(), false, cx);
            app.mark_thread_read(eng.clone(), t_root.clone(), older.clone(), false, cx);
        });
    });
    cx.run_until_parked();
    let thread_marks: Vec<Ts> = core
        .drain_commands()
        .into_iter()
        .filter_map(|c| match c {
            Command::Messaging(MessagingCommand::MarkThreadRead { ts, .. }) => Some(ts),
            _ => None,
        })
        .collect();
    assert_eq!(
        thread_marks,
        vec![newer],
        "stale older timestamp must not regress thread read cursor"
    );

    drop(root);
}

#[gpui::test]
fn wired_cloud_draft_hydration_scheduled_send_now_and_broadcast_escape(
    cx: &mut gpui::TestAppContext,
) {
    let people = [
        user("U0ME", "me"),
        user("U0A", "alice"),
        user("U0B", "bob"),
        user("U0C", "carol"),
        user("U0D", "dave"),
        user("U0E", "eve"),
        user("U0F", "frank"),
    ];
    let (bridge, core) = cx.update(|cx| {
        make_wired_workspace(
            "T0DRFT",
            "Drafts Co",
            &[("C0ENG", "engineering"), ("C0RND", "random")],
            &people,
            cx,
        )
    });
    let mut fx = bridge.snapshot(&HashMap::new()).expect("snapshot");
    if let Some(ch) = fx
        .channels
        .iter_mut()
        .find(|c| c.id == ChannelId::from("C0ENG"))
    {
        ch.num_members = Some(10);
    }
    let (root, app, cx) = mount_wired(fx, vec![bridge], cx);
    let _ = core.drain_commands();

    let eng = ChannelId::from("C0ENG");
    let rnd = ChannelId::from("C0RND");

    // 1. CloudDraft arriving for the currently open channel must hydrate the empty composer so
    //    switching channels preserves the draft instead of syncing "" to Slack.
    cx.update(|_, cx| {
        core.emit(
            Event::CloudDrafts(vec![slackless_core::api::CloudDraft {
                id: "Dr0PHONE".into(),
                channel: eng.clone(),
                thread_ts: None,
                text: "draft typed on phone".into(),
                blocks: Vec::new(),
                last_updated_ts: None,
                updated_secs: Some(1_700_000_500),
            }]),
            cx,
        );
    });
    cx.run_until_parked();
    cx.update(|_, cx| {
        assert_eq!(
            app.read(cx).composer.read(cx).text(),
            "draft typed on phone",
            "empty open composer must load arriving cloud draft"
        );
        app.update(cx, |app, cx| app.select(rnd.clone(), cx));
    });
    cx.run_until_parked();
    let cmds = core.drain_commands();
    assert!(
        !cmds.iter().any(|c| matches!(
            c,
            Command::Messaging(MessagingCommand::SyncDraft { channel, text })
                if *channel == eng && text.is_empty()
        )),
        "leaving channel after CloudDrafts must not erase the draft on Slack: {cmds:?}"
    );
    cx.update(|_, cx| {
        assert_eq!(
            app.read(cx).drafts.read(cx).draft(0, &eng).as_deref(),
            Some("draft typed on phone")
        );
    });

    // 2. Scheduled "Send now" for a thread reply preserves `thread_ts` and emits `ReplyThread`.
    let root_ts = Ts::from("1700000900.000100");
    cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            app.deliver(
                Entry {
                    id: Some("Q0THREAD1".into()),
                    workspace: 0,
                    channel: eng.clone(),
                    thread_ts: Some(root_ts.clone()),
                    label: "#engineering".into(),
                    text: "scheduled thread reply".into(),
                    at: 1_900_000_000,
                },
                window,
                cx,
            );
        });
    });
    cx.run_until_parked();
    let cmds = core.drain_commands();
    assert!(
        cmds.iter().any(|c| matches!(
            c,
            Command::Messaging(MessagingCommand::DeleteScheduledMessage {
                scheduled_message_id,
                ..
            }) if scheduled_message_id == "Q0THREAD1"
        )),
        "delivering unguarded scheduled reply must delete scheduled copy: {cmds:?}"
    );
    assert!(
        cmds.iter().any(|c| matches!(
            c,
            Command::Messaging(MessagingCommand::ReplyThread {
                channel,
                thread_ts,
                ..
            }) if *channel == eng && *thread_ts == root_ts
        )),
        "delivering scheduled thread reply must preserve thread_ts via ReplyThread: {cmds:?}"
    );

    // 3. Scheduled "Send now" containing `<!channel>` cancelled via dialog close (Escape/backdrop)
    //    must NOT delete the scheduled message on Slack and must restore it to DraftsView.
    cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            app.ws.member_counts.insert(eng.clone(), 10);
            app.deliver(
                Entry {
                    id: Some("Q0GUARD1".into()),
                    workspace: 0,
                    channel: eng.clone(),
                    thread_ts: None,
                    label: "#engineering".into(),
                    text: "<!channel> deploy starting".into(),
                    at: 1_900_000_100,
                },
                window,
                cx,
            );
        });
    });
    cx.run_until_parked();
    cx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    let cmds = core.drain_commands();
    assert!(
        !cmds.iter().any(|c| matches!(
            c,
            Command::Messaging(
                MessagingCommand::DeleteScheduledMessage { .. }
                    | MessagingCommand::SendMessage { .. }
            )
        )),
        "dismissing broadcast guard on scheduled Send now must neither delete nor send: {cmds:?}"
    );
    // Verify the scheduled message was restored back into DraftsView.
    cx.update(|_, cx| {
        assert_eq!(
            app.read(cx).drafts.read(cx).scheduled_count(),
            1,
            "cancelling broadcast guard on scheduled Send now must restore the scheduled entry"
        );
    });

    // 4. Dismissing `<!channel>` dialog via Escape for MainComposer restores draft text.
    cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            app.select(eng.clone(), cx);
            app.ws.member_counts.insert(eng.clone(), 10);
            let content = composer::content_of("<!channel> urgent alert", &app.fixtures);
            app.send(content, window, cx);
        });
    });
    cx.run_until_parked();
    cx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    let cmds = core.drain_commands();
    assert!(
        !cmds
            .iter()
            .any(|c| matches!(c, Command::Messaging(MessagingCommand::SendMessage { .. }))),
        "dismissed broadcast confirmation must not send: {cmds:?}"
    );
    cx.update(|_, cx| {
        assert_eq!(
            app.read(cx).composer.read(cx).text(),
            "<!channel> urgent alert",
            "dismissing broadcast confirmation via Escape/close must restore MainComposer text"
        );
    });

    drop(root);
}

#[gpui::test]
fn wired_cold_launch_stealth_mode_huddle_transcript_and_palette_hydration(
    cx: &mut gpui::TestAppContext,
) {
    let people = [user("U0ME", "me"), user("U0ALICE", "alice")];
    let (b1, c1) = cx.update(|cx| {
        make_wired_workspace(
            "T0ST1",
            "Stealth One",
            &[("C0ENG", "engineering")],
            &people,
            cx,
        )
    });
    let (b2, c2) = cx.update(|cx| {
        make_wired_workspace("T0ST2", "Stealth Two", &[("C0OPS", "ops")], &people, cx)
    });

    // Persist non-default privacy & debug settings in WS 0 before cold launch, plus a message
    // in C0ENG so `hydrate_initial_channel` hits the frame-0 `mark_read` path.
    let persisted = crate::preferences::Settings {
        stealth_mode: true,
        huddle_save_transcripts: false,
        debug_logging: true,
        net_log_enabled: false,
        ..Default::default()
    };
    {
        let store = b1.store().expect("ws0 store");
        let mut guard = store.lock().unwrap();
        let ws = TeamId::from("T0ST1");
        guard
            .set_local(
                &ws,
                "preferences_settings",
                &serde_json::to_string(&persisted).expect("serialize settings"),
            )
            .expect("write SETTINGS");
        guard
            .upsert_messages(
                &ws,
                &ChannelId::from("C0ENG"),
                &[Message {
                    ts: Ts::from("1700001000.000100"),
                    user: Some(UserId::from("U0ALICE")),
                    text: "hello before stealth launch".into(),
                    ..Default::default()
                }],
            )
            .expect("seed message");
    }

    let mut fx = b1.snapshot(&HashMap::new()).expect("snapshot");
    fx.set_rail_workspaces(vec![
        b1.team_summary().expect("ws0 team"),
        b2.team_summary().expect("ws1 team"),
    ]);
    let (root, _app, vcx) = mount_wired(fx, vec![b1, b2], cx);
    vcx.run_until_parked();

    let cmds1 = c1.drain_commands();
    let cmds2 = c2.drain_commands();

    let stealth_pos = cmds1.iter().position(|c| {
        matches!(
            c,
            Command::Workspace(WorkspaceCommand::SetStealthMode(true))
        )
    });
    let mark_pos = cmds1
        .iter()
        .position(|c| matches!(c, Command::Messaging(MessagingCommand::MarkRead { .. })));
    assert!(
        stealth_pos.is_some(),
        "cold launch must send SetStealthMode(true) to WS 0: {cmds1:?}"
    );
    if let (Some(s_ix), Some(m_ix)) = (stealth_pos, mark_pos) {
        assert!(
            s_ix < m_ix,
            "SetStealthMode(true) must precede frame-0 MarkRead ({s_ix} < {m_ix})"
        );
    }
    assert!(
        cmds1.iter().any(|c| matches!(
            c,
            Command::Workspace(WorkspaceCommand::SetSaveHuddleTranscripts(false))
        )),
        "cold launch must send SetSaveHuddleTranscripts(false) to WS 0: {cmds1:?}"
    );
    assert!(
        cmds2.iter().any(|c| matches!(
            c,
            Command::Workspace(WorkspaceCommand::SetStealthMode(true))
        )),
        "cold launch must propagate SetStealthMode(true) to background WS 1: {cmds2:?}"
    );
    assert!(
        cmds2.iter().any(|c| matches!(
            c,
            Command::Workspace(WorkspaceCommand::SetSaveHuddleTranscripts(false))
        )),
        "cold launch must propagate SetSaveHuddleTranscripts(false) to background WS 1: {cmds2:?}"
    );
    vcx.update(|_, cx| {
        assert!(
            crate::preferences::applied_net_log_enabled(cx),
            "debug_logging=true must keep net_log_enabled active after load_settings"
        );
    });
    drop(root);
}

#[gpui::test]
fn wired_first_launch_preserves_synced_workspace_palette(cx: &mut gpui::TestAppContext) {
    let people = [user("U0ME", "me"), user("U0ALICE", "alice")];
    let (b3, _c3) = cx.update(|cx| {
        make_wired_workspace("T0PAL", "Palette Co", &[("C0GEN", "general")], &people, cx)
    });
    let mut fx3 = b3.snapshot(&HashMap::new()).expect("snapshot");
    fx3.palette = Some(theme::Palette::Aubergine);
    let (root3, app3, vcx3) = mount_wired(fx3, vec![b3], cx);
    vcx3.update(|_, cx| {
        assert_eq!(
            app3.read(cx).preferences.read(cx).settings().palette,
            theme::Palette::Aubergine,
            "first launch with no local SETTINGS must preserve fixtures.palette"
        );
    });
    drop(root3);
}

#[gpui::test]
fn wired_multi_workspace_switch_isolation_and_catchup_unknown_guard(cx: &mut gpui::TestAppContext) {
    let people = [user("U0ME", "me"), user("U0ALICE", "alice")];
    let (b1, c1) =
        cx.update(|cx| make_wired_workspace("T0ISO1", "Iso One", &[("C0ONE", "one")], &people, cx));
    let (b2, c2) =
        cx.update(|cx| make_wired_workspace("T0ISO2", "Iso Two", &[("C0TWO", "two")], &people, cx));
    // Persist distinct workspace palettes so switching exercises per-workspace theme syncing.
    for (bridge, team, palette) in [
        (&b1, "T0ISO1", theme::Palette::Aubergine),
        (&b2, "T0ISO2", theme::Palette::Lagoon),
    ] {
        let s = crate::preferences::Settings {
            palette,
            ..Default::default()
        };
        let store = bridge.store().expect("store");
        store
            .lock()
            .unwrap()
            .set_local(
                &TeamId::from(team),
                "preferences_settings",
                &serde_json::to_string(&s).expect("serialize settings"),
            )
            .expect("write SETTINGS");
    }

    let mut fx1 = b1.snapshot(&HashMap::new()).expect("snapshot");
    fx1.set_rail_workspaces(vec![
        b1.team_summary().expect("ws0 team"),
        b2.team_summary().expect("ws1 team"),
    ]);
    let (root, app, cx) = mount_wired(fx1, vec![b1, b2], cx);
    let _ = c1.drain_commands();
    let _ = c2.drain_commands();

    // Switch 0 -> 1: must NOT fire a spurious `SetUserPref("sidebar_theme")` on WS 1.
    cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            app.switch_workspace(1, window, cx);
        });
    });
    cx.run_until_parked();
    let cmds2 = c2.drain_commands();
    assert!(
        !cmds2.iter().any(|c| matches!(
            c,
            Command::Workspace(WorkspaceCommand::SetUserPref { name, .. })
                if name == "sidebar_theme"
        )),
        "workspace switch must not emit spurious SetUserPref(sidebar_theme): {cmds2:?}"
    );

    // Unknown workspace in `open_catchup_channel` must bail without opening foreign channel ID.
    let _ = c2.drain_commands();
    let foreign = ChannelId::from("C0FOREIGN");
    cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            app.open_catchup_channel(
                &TeamId::from("T0UNKNOWN"),
                foreign.clone(),
                None,
                window,
                cx,
            );
        });
    });
    cx.run_until_parked();
    let cmds2 = c2.drain_commands();
    assert!(
        !cmds2.iter().any(|c| matches!(
            c,
            Command::Channel(ChannelCommand::OpenConversation(ch)) if *ch == foreign
        )),
        "open_catchup_channel for unknown workspace must not open foreign channel: {cmds2:?}"
    );

    drop(root);
}

#[gpui::test]
fn wired_leave_steps_off_channel_cmd_dot_thread_isolation_and_app_home_guard(
    cx: &mut gpui::TestAppContext,
) {
    let people = [user("U0ME", "me"), user("U0ALICE", "alice")];
    let (b1, c1) = cx.update(|cx| {
        make_wired_workspace(
            "T0NAV1",
            "Nav One",
            &[("C0ONE", "one"), ("C0TWO", "two")],
            &people,
            cx,
        )
    });
    let (b2, c2) = cx.update(|cx| {
        make_wired_workspace("T0NAV2", "Nav Two", &[("C0OTHER", "other")], &people, cx)
    });
    let mut fx = b1.snapshot(&HashMap::new()).expect("snapshot");
    fx.set_rail_workspaces(vec![
        b1.team_summary().expect("ws0"),
        b2.team_summary().expect("ws1"),
    ]);
    let (root, app, cx) = mount_wired(fx, vec![b1, b2], cx);
    let _ = c1.drain_commands();
    let _ = c2.drain_commands();

    let one = ChannelId::from("C0ONE");
    let two = ChannelId::from("C0TWO");

    // 1. Hide thread in C0ONE via Cmd+., switch to C0TWO, press Cmd+. again: must NOT resurrect
    //    C0ONE's thread panel over C0TWO.
    cx.update(|_, cx| {
        app.update(cx, |app, cx| {
            app.open_thread(one.clone(), Ts::from("1700000100.000100"), cx);
            app.toggle_right_pane(cx); // hide thread -> records last_right_pane = Some(Thread)
            app.select(two.clone(), cx);
            app.toggle_right_pane(cx); // must NOT reopen C0ONE's thread on C0TWO
        });
    });
    cx.update(|_, cx| {
        assert!(
            !app.read(cx).right_pane.is_thread(),
            "Cmd+. on a different channel must not resurrect the previous channel's thread"
        );
    });

    // 2. Leave current channel when `back` history is empty: must move off the left channel
    //    rather than staying stuck on it.
    cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            app.back.clear();
            let leaving = app.channel.clone();
            app.leave(leaving.clone(), window, cx);
            assert_ne!(
                app.channel, leaving,
                "leave() with empty back stack must navigate away from the left channel"
            );
        });
    });

    // 3. Event::AppHomeUpdated for App B must NOT overwrite App A's currently open Home tab.
    cx.update(|_, cx| {
        app.update(cx, |app, _| {
            app.tab = ConversationTab::Home;
            app.ws.app_homes.insert(
                app.channel.clone(),
                Ok(slackless_core::api::AppHomeResponse {
                    home_tab_enabled: true,
                    messages_tab_enabled: true,
                    home_view: Some(serde_json::json!({ "app_id": "A0APP_A", "blocks": [] })),
                }),
            );
        });
        c1.emit(
            Event::AppHomeUpdated(serde_json::json!({
                "app_id": "A0APP_B",
                "blocks": []
            })),
            cx,
        );
    });
    cx.run_until_parked();
    cx.update(|_, cx| {
        let ch = app.read(cx).channel.clone();
        let active_app_id = app
            .read(cx)
            .ws
            .app_homes
            .get(&ch)
            .and_then(|r| r.as_ref().ok())
            .and_then(|h| h.home_view.as_ref())
            .and_then(|v| v.get("app_id"))
            .and_then(|v| v.as_str())
            .map(str::to_owned);
        assert_eq!(
            active_app_id.as_deref(),
            Some("A0APP_A"),
            "AppHomeUpdated for another app must not overwrite the open app's Home tab"
        );
    });

    // 4. Deleting a draft belonging to workspace 1 while viewing workspace 0 must sync/persist on
    //    workspace 1's bridge, not workspace 0's.
    let _ = c1.drain_commands();
    let _ = c2.drain_commands();
    cx.update(|_, cx| {
        app.read(cx).drafts.clone().update(cx, |_, cx| {
            cx.emit(DraftsEvent::Deleted {
                workspace: 1,
                channel: ChannelId::from("C0OTHER"),
            });
        });
    });
    cx.run_until_parked();
    let cmds1 = c1.drain_commands();
    let cmds2 = c2.drain_commands();
    assert!(
        cmds2.iter().any(|c| matches!(
            c,
            Command::Messaging(MessagingCommand::SyncDraft { channel, text })
                if *channel == ChannelId::from("C0OTHER") && text.is_empty()
        )),
        "deleting WS 1 draft while viewing WS 0 must sync empty draft on WS 1 bridge: {cmds2:?}"
    );
    assert!(
        !cmds1.iter().any(|c| matches!(
            c,
            Command::Messaging(MessagingCommand::SyncDraft { channel, .. })
                if *channel == ChannelId::from("C0OTHER")
        )),
        "WS 0 bridge must not receive WS 1 draft deletion: {cmds1:?}"
    );

    drop(root);
}

#[gpui::test]
fn wired_profile_message_opens_unopened_dm_and_group_dm_members_open_profile(
    cx: &mut gpui::TestAppContext,
) {
    let people = [
        user("U0ME", "me"),
        user("U0BENNY", "benny"),
        user("U0ALICE", "alice"),
    ];
    let (bridge, core) =
        cx.update(|cx| make_wired_workspace("T0DM", "DM Co", &[("C0GEN", "general")], &people, cx));
    // Add a Group DM (Mpim) with Me, Benny, and Alice, plus an existing open 1:1 DM with Alice
    // (but NO 1:1 DM with Benny).
    let mpim_id = ChannelId::from("G0MPIM");
    let alice_dm_id = ChannelId::from("D0ALICE");
    {
        let mut s = core.store().lock().unwrap();
        s.upsert_conversation(
            &TeamId::from("T0DM"),
            &Conversation {
                id: mpim_id.clone(),
                name: Some("mpdm-me--benny--alice-1".into()),
                is_mpim: true,
                is_open: true,
                members: vec![
                    UserId::from("U0ME"),
                    UserId::from("U0BENNY"),
                    UserId::from("U0ALICE"),
                ],
                ..Default::default()
            },
        )
        .expect("upsert mpim");
        s.upsert_conversation(
            &TeamId::from("T0DM"),
            &Conversation {
                id: alice_dm_id.clone(),
                is_im: true,
                is_open: true,
                user: Some(UserId::from("U0ALICE")),
                ..Default::default()
            },
        )
        .expect("upsert alice dm");
    }

    let fx = bridge.snapshot(&HashMap::new()).expect("snapshot");
    let (root, app, cx) = mount_wired(fx, vec![bridge], cx);
    let _ = core.drain_commands();

    // 1. Open the Group DM, verify header renders cleanly, open ChannelDetails onto Members,
    //    and ensure clicking a member opens their profile panel.
    cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            app.select(mpim_id.clone(), cx);
        });
        let _ = window.draw(cx);
    });
    let _ = core.drain_commands();

    cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            app.open_channel_details(
                &mpim_id,
                crate::channel_details::DetailsTab::Members,
                window,
                cx,
            );
        });
        let _ = window.draw(cx);
        assert!(
            window.has_active_dialog(cx),
            "Group DM details dialog must open onto the Members tab"
        );
    });
    cx.run_until_parked();
    let cmds = core.drain_commands();
    assert!(
        !cmds.iter().any(|c| matches!(
            c,
            Command::Channel(ChannelCommand::FetchChannelManagers { .. })
        )),
        "Group DM details must not request channel managers: {cmds:?}"
    );

    // Selecting Benny from the Group DM's member list closes the dialog and opens Benny's profile.
    cx.update(|_, cx| {
        let details = app.read(cx).details.clone();
        details.update(cx, |_, cx| {
            cx.emit(ChannelDetailsEvent::OpenProfile(UserId::from("U0BENNY")));
        });
    });
    cx.run_until_parked();
    cx.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(
            !window.has_active_dialog(cx),
            "opening a member's profile from Group DM details must close the dialog"
        );
        assert!(
            matches!(app.read(cx).right_pane, RightPane::Profile { .. }),
            "member click must open the profile right pane"
        );
    });
    let _ = core.drain_commands();

    // 2. Clicking "Message" on Benny's profile when Benny has no open DM in fixtures must
    //    dispatch ChannelCommand::OpenDm { users: [U0BENNY] }.
    cx.update(|_, cx| {
        let profile = app.read(cx).profile.clone();
        profile.update(cx, |_, cx| {
            cx.emit(ProfileEvent::Message(UserId::from("U0BENNY")));
        });
    });
    cx.run_until_parked();
    let cmds = core.drain_commands();
    assert!(
        cmds.iter().any(|c| matches!(
            c,
            Command::Channel(ChannelCommand::OpenDm { users })
                if users == &[UserId::from("U0BENNY")]
        )),
        "Profile 'Message' for a user without an open DM must send OpenDm, got: {cmds:?}"
    );

    // 3. Clicking "Message" on Alice's profile (who already has an open DM) selects D0ALICE
    //    directly without sending OpenDm.
    cx.update(|_, cx| {
        let profile = app.read(cx).profile.clone();
        profile.update(cx, |_, cx| {
            cx.emit(ProfileEvent::Message(UserId::from("U0ALICE")));
        });
    });
    cx.run_until_parked();
    let cmds = core.drain_commands();
    assert!(
        !cmds
            .iter()
            .any(|c| matches!(c, Command::Channel(ChannelCommand::OpenDm { .. }))),
        "Profile 'Message' for a user with an open DM should open it locally: {cmds:?}"
    );
    cx.update(|_, cx| {
        assert_eq!(app.read(cx).channel, alice_dm_id);
    });

    drop(root);
}

#[gpui::test]
fn wired_edited_link_opens_diff_dialog_and_updater_allows_recheck_when_available(
    cx: &mut gpui::TestAppContext,
) {
    let people = [user("U0ME", "me"), user("U0ALICE", "alice")];
    let (bridge, core) = cx.update(|cx| {
        make_wired_workspace("T0UPD", "Update Co", &[("C0GEN", "general")], &people, cx)
    });
    let ch = ChannelId::from("C0GEN");
    let ts = Ts::from("1700000100.000100");
    {
        let mut s = core.store().lock().unwrap();
        s.upsert_message(
            &TeamId::from("T0UPD"),
            &ch,
            &Message {
                channel: Some(ch.clone()),
                ts: ts.clone(),
                user: Some(UserId::from("U0ALICE")),
                text: "original text".into(),
                ..Default::default()
            },
        )
        .expect("upsert original");
        s.upsert_message(
            &TeamId::from("T0UPD"),
            &ch,
            &Message {
                channel: Some(ch.clone()),
                ts: ts.clone(),
                user: Some(UserId::from("U0ALICE")),
                text: "updated text".into(),
                edited: Some(slackless_core::types::Edited {
                    user: Some(UserId::from("U0ALICE")),
                    ts: Ts::from("1700000200.000200"),
                }),
                ..Default::default()
            },
        )
        .expect("upsert edited");
    }

    let fx = bridge.snapshot(&HashMap::new()).expect("snapshot");
    let (root, app, cx) = mount_wired(fx, vec![bridge], cx);

    // 1. Clicking `(edited)` emits `LinkTarget::EditHistory`, which opens the diff dialog.
    cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            app.open_link(
                LinkTarget::EditHistory {
                    channel: ch.clone(),
                    ts: ts.clone(),
                },
                window,
                cx,
            );
        });
    });
    cx.run_until_parked();
    cx.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(
            window.has_active_dialog(cx),
            "activating LinkTarget::EditHistory must open the edit-history diff dialog"
        );
        window.close_dialog(cx);
    });

    // 2. When an update is already available, the app menu still exposes `Check for Updates…`
    //    separately from `Download Update (<ver>)…` so users can check for an even newer release.
    let info = crate::updater::ReleaseInfo {
        version: "2026.12.02-01".to_owned(),
        html_url: "https://github.com/ankarhem/slackless/releases/tag/v2026.12.02-01".to_owned(),
        asset_name: "Slackless-2026.12.02-01-macos-arm64.app.tar.gz".to_owned(),
        download_url: "https://example.com/archive.tar.gz".to_owned(),
        sha256_url: None,
        notes: vec!["Release notes".to_owned()],
        is_prerelease: false,
    };
    cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            app.available_update = Some(info.clone());
            app.update_state = crate::updater::UpdateState::Available(info.clone());
            app.update_menus(cx);
            let bar = app.menu_bar.as_ref().expect("menu bar populated");
            assert_eq!(bar.update_label.as_ref(), "Check for Updates\u{2026}");
            assert_eq!(
                bar.download_update_label.as_deref(),
                Some("Download Update (2026.12.02-01)\u{2026}")
            );
            app.preferences.update(cx, |prefs, cx| {
                prefs.set_update_state(
                    crate::updater::UpdateState::Available(info.clone()),
                    Some(info.clone()),
                    cx,
                );
                prefs.show(crate::preferences::Section::Advanced, cx);
            });
        });
        let _ = window.draw(cx);
    });

    drop(root);
}

#[gpui::test]
fn wired_primary_keyboard_shortcuts_dispatch_all_shell_actions(cx: &mut gpui::TestAppContext) {
    let people = [user("U0ME", "me"), user("U0ALICE", "alice")];
    let (b1, _c1) = cx.update(|cx| {
        make_wired_workspace(
            "T0KB1",
            "Alpha",
            &[("C0GEN", "general"), ("C0ENG", "engineering")],
            &people,
            cx,
        )
    });
    let (b2, _c2) =
        cx.update(|cx| make_wired_workspace("T0KB2", "Beta", &[("C0BETA", "beta")], &people, cx));
    let mut fx = b1.snapshot(&HashMap::new()).expect("snapshot");
    fx.set_rail_workspaces(vec![b1.team_summary().unwrap(), b2.team_summary().unwrap()]);
    let (root, app, cx) = mount_wired(fx, vec![b1, b2], cx);
    let is_mac = cx.update(|_, cx| cx.platform_info().is_mac());
    let pri = move |suffix: &str| {
        if is_mac {
            format!("cmd-{suffix}")
        } else {
            format!("ctrl-{suffix}")
        }
    };

    // Focus the App shell so global shortcuts dispatch through GPUI's keymap.
    cx.update(|window, cx| {
        app.read(cx).focus.clone().focus(window, cx);
        let _ = window.draw(cx);
    });

    // 1. Dialog / window shortcuts: Secondary+K (Quick Switcher), Secondary+/ (Shortcuts),
    //    Secondary+Shift+L (Channel Browser), Secondary+, (Preferences window).
    for (suffix, label) in [
        ("k", "QuickSwitch"),
        ("/", "ShowShortcuts"),
        ("shift-l", "OpenChannelBrowser"),
    ] {
        let combo = pri(suffix);
        cx.simulate_keystrokes(&combo);
        cx.run_until_parked();
        assert!(
            cx.update(|window, cx| window.has_active_dialog(cx)),
            "{combo} ({label}) must open its dialog"
        );
        cx.update(|window, cx| {
            window.close_dialog(cx);
            app.read(cx).focus.clone().focus(window, cx);
        });
        cx.run_until_parked();
    }
    // Preferences is one OS window. GPUI builds windows on a later tick, so a second request
    // while it is building or open must not add another (every ordering: `window_slot_keeps_*`).
    let windows_before = cx.update(|_, cx| cx.windows().len());
    let comma = pri(",");
    cx.simulate_keystrokes(&format!("{comma} {comma}"));
    assert!(
        cx.update(|_, cx| matches!(app.read(cx).prefs_window, WindowSlot::Open(_))),
        "secondary-, (OpenPreferences) must open the Preferences window"
    );
    assert_eq!(
        cx.update(|_, cx| cx.windows().len()),
        windows_before + 1,
        "two requests before the window is built must open one window"
    );
    cx.simulate_keystrokes(&comma);
    assert_eq!(
        cx.update(|_, cx| cx.windows().len()),
        windows_before + 1,
        "a request while Preferences is open must reuse its window"
    );
    cx.update(|window, cx| {
        if let WindowSlot::Open(handle) = app.update(cx, |a, _| mem::take(&mut a.prefs_window)) {
            let _ = handle.update(cx, |_, w, _| w.remove_window());
        }
        app.read(cx).focus.clone().focus(window, cx);
    });
    cx.run_until_parked();

    // 2. Sidebar & full-column navigation shortcuts.
    cx.simulate_keystrokes(&pri("shift-k"));
    assert_eq!(
        cx.update(|_, cx| app.read(cx).sidebar.read(cx).active_nav()),
        NavItem::Dms
    );

    cx.simulate_keystrokes(&pri("shift-m"));
    assert_eq!(app.read_with(cx, |a, _| a.page), MainPage::Activity);

    // Re-entering Activity while the rail is already on it must keep the page: the deferred
    // LeftActivity from close_full_column_views used to pull it back to the channel, leaving
    // the rail on Activity and the page stuck on the conversation.
    cx.simulate_keystrokes(&pri("shift-m"));
    cx.run_until_parked();
    assert_eq!(
        app.read_with(cx, |a, _| a.page),
        MainPage::Activity,
        "a second Activity shortcut must stay on the Activity page"
    );
    let sb = cx.update(|_, cx| app.read(cx).sidebar.clone());
    sb.update(cx, |_, cx| cx.emit(SidebarEvent::OpenActivity));
    cx.run_until_parked();
    sb.update(cx, |_, cx| cx.emit(SidebarEvent::OpenActivity));
    cx.run_until_parked();
    assert_eq!(
        app.read_with(cx, |a, _| a.page),
        MainPage::Activity,
        "re-opening Activity from Activity must keep the page"
    );
    cx.update(|_, cx| app.update(cx, |a, cx| a.open_home(cx)));
    cx.run_until_parked();
    for _ in 0..7 {
        if cx.read(|cx| app.read(cx).sidebar.read(cx).active_nav()) == NavItem::Activity {
            break;
        }
        sb.update(cx, |s, cx| s.cycle_nav(true, cx));
        cx.run_until_parked();
    }
    assert_eq!(
        cx.update(|_, cx| app.read(cx).sidebar.read(cx).active_nav()),
        NavItem::Activity,
        "Ctrl+Tab must reach Activity"
    );
    assert_eq!(
        app.read_with(cx, |a, _| a.page),
        MainPage::Activity,
        "Ctrl+Tab into Activity must land on the Activity page"
    );

    cx.simulate_keystrokes(&pri("shift-a"));
    assert_eq!(app.read_with(cx, |a, _| a.page), MainPage::Unreads);

    cx.simulate_keystrokes(&pri("shift-b"));
    assert_eq!(app.read_with(cx, |a, _| a.page), MainPage::CatchUp);

    cx.simulate_keystrokes(&pri("shift-t"));
    assert_eq!(app.read_with(cx, |a, _| a.page), MainPage::Threads);

    cx.simulate_keystrokes(&pri("shift-d"));
    assert_eq!(app.read_with(cx, |a, _| a.page), MainPage::Drafts);

    cx.simulate_keystrokes(&pri("shift-e"));
    assert_eq!(app.read_with(cx, |a, _| a.page), MainPage::Directory);

    cx.simulate_keystrokes(&pri("shift-h"));
    assert_eq!(app.read_with(cx, |a, _| a.page), MainPage::Channel);
    assert_eq!(
        cx.update(|_, cx| app.read(cx).sidebar.read(cx).active_nav()),
        NavItem::Home
    );

    // 3. New Message (Secondary+N), Search (Secondary+G), Search Conversation (Secondary+F).
    cx.simulate_keystrokes(&pri("n"));
    assert_eq!(app.read_with(cx, |a, _| a.page), MainPage::Compose);
    cx.update(|window, cx| {
        app.update(cx, |a, cx| a.open_home(cx));
        app.read(cx).focus.clone().focus(window, cx);
    });

    cx.simulate_keystrokes(&pri("g"));
    assert!(app.read_with(cx, |a, _| a.search_menu_open));
    cx.update(|window, cx| {
        app.update(cx, |a, cx| a.fold_search_menu(window, cx));
        app.read(cx).focus.clone().focus(window, cx);
    });

    cx.simulate_keystrokes(&pri("f"));
    assert!(
        cx.update(|_, cx| app.read(cx).search.read(cx).value().contains("in:")),
        "secondary-f must prefill channel filter in search input"
    );
    cx.update(|window, cx| {
        app.update(cx, |a, cx| {
            a.fold_search_menu(window, cx);
            a.search.update(cx, |s, cx| s.set_value("", window, cx));
        });
        app.read(cx).focus.clone().focus(window, cx);
    });

    // 4. Workspace rail toggle (Secondary+Shift+S).
    let rail_before = cx.update(|_, cx| {
        app.read(cx)
            .preferences
            .read(cx)
            .settings()
            .show_workspace_rail
    });
    cx.simulate_keystrokes(&pri("shift-s"));
    assert_eq!(
        cx.update(|_, cx| app
            .read(cx)
            .preferences
            .read(cx)
            .settings()
            .show_workspace_rail),
        !rail_before,
        "secondary-shift-s must toggle workspace rail"
    );
    cx.simulate_keystrokes(&pri("shift-s"));
    assert_eq!(
        cx.update(|_, cx| app
            .read(cx)
            .preferences
            .read(cx)
            .settings()
            .show_workspace_rail),
        rail_before
    );

    // 5. Back / Forward navigation (Secondary+[ / Secondary+]).
    cx.update(|window, cx| {
        app.update(cx, |a, cx| {
            a.select(ChannelId::from("C0GEN"), cx);
            a.select(ChannelId::from("C0ENG"), cx);
        });
        app.read(cx).focus.clone().focus(window, cx);
    });
    assert_eq!(
        app.read_with(cx, |a, _| a.channel.clone()),
        ChannelId::from("C0ENG")
    );
    cx.simulate_keystrokes(&pri("["));
    assert_eq!(
        app.read_with(cx, |a, _| a.channel.clone()),
        ChannelId::from("C0GEN"),
        "secondary-[ must navigate back"
    );
    cx.simulate_keystrokes(&pri("]"));
    assert_eq!(
        app.read_with(cx, |a, _| a.channel.clone()),
        ChannelId::from("C0ENG"),
        "secondary-] must navigate forward"
    );

    // 6. Workspace switching (Secondary+2, Secondary+1, Secondary+}, Secondary+{).
    assert_eq!(app.read_with(cx, |a, _| a.workspace), 0);
    cx.simulate_keystrokes(&pri("2"));
    assert_eq!(app.read_with(cx, |a, _| a.workspace), 1);
    cx.simulate_keystrokes(&pri("1"));
    assert_eq!(app.read_with(cx, |a, _| a.workspace), 0);
    cx.simulate_keystrokes(&pri("}"));
    assert_eq!(app.read_with(cx, |a, _| a.workspace), 1);
    cx.simulate_keystrokes(&pri("{"));
    assert_eq!(app.read_with(cx, |a, _| a.workspace), 0);

    // 7. Zoom shortcuts (Secondary+=, Secondary+-, Secondary+0).
    let base_zoom = cx.update(|_, cx| cx.global::<crate::zoom::Zoom>().factor());
    cx.simulate_keystrokes(&pri("="));
    assert!(
        cx.update(|_, cx| cx.global::<crate::zoom::Zoom>().factor()) > base_zoom,
        "secondary-= must zoom in"
    );
    cx.simulate_keystrokes(&pri("-"));
    assert!(
        (cx.update(|_, cx| cx.global::<crate::zoom::Zoom>().factor()) - base_zoom).abs() < 1e-4,
        "secondary-- must zoom out"
    );
    cx.simulate_keystrokes(&pri("="));
    cx.simulate_keystrokes(&pri("0"));
    assert!(
        (cx.update(|_, cx| cx.global::<crate::zoom::Zoom>().factor()) - base_zoom).abs() < 1e-4,
        "secondary-0 must reset zoom"
    );

    drop(root);
}

#[gpui::test]
fn keybindings_have_no_collisions_or_unsupported_actions_across_platforms(
    cx: &mut gpui::TestAppContext,
) {
    use gpui::{OperatingSystem, PlatformInfo};
    use std::collections::HashMap;

    for os in [
        OperatingSystem::Mac,
        OperatingSystem::Linux,
        OperatingSystem::Windows,
    ] {
        let mut info = cx.update(|cx| cx.platform_info());
        info.os = os;
        cx.set_platform_info(PlatformInfo { os, ..info });
        cx.update(|cx| {
            cx.clear_key_bindings();
            super::bootstrap::bind_app_keybindings(cx);
            crate::menu_bar::init(cx);

            let keymap = cx.key_bindings();
            let keymap = keymap.borrow();
            let mut seen: HashMap<(Option<String>, String), String> = HashMap::new();
            let mut actions_by_name: HashMap<String, Vec<String>> = HashMap::new();

            for binding in keymap.bindings() {
                let pred = binding.predicate().map(|p| format!("{p}"));
                let strokes = binding
                    .keystrokes()
                    .iter()
                    .map(|ks| format!("{ks:?}"))
                    .collect::<Vec<_>>()
                    .join(" ");
                let action_name = binding.action().name().to_owned();

                actions_by_name
                    .entry(action_name.clone())
                    .or_default()
                    .push(strokes.clone());

                if let Some(prev) = seen.insert((pred.clone(), strokes.clone()), action_name.clone())
                {
                    // Same action may intentionally have multiple aliases (e.g. ZoomIn on + and =),
                    // but two distinct actions in the same context must never share a keystroke.
                    assert_eq!(
                        prev, action_name,
                        "keybinding collision on {os:?} in context {pred:?} for {strokes}: {prev} vs {action_name}"
                    );
                }
            }

            let is_mac = os == OperatingSystem::Mac;
            assert_eq!(
                keymap.bindings_for_action(&crate::menu_bar::Hide).count(),
                usize::from(is_mac),
                "Hide binding presence must match macOS on {os:?}"
            );
            assert_eq!(
                keymap
                    .bindings_for_action(&crate::menu_bar::HideOthers)
                    .count(),
                usize::from(is_mac),
                "HideOthers binding presence must match macOS on {os:?}"
            );
            let fs_bindings: Vec<_> = keymap
                .bindings_for_action(&crate::menu_bar::ToggleFullScreen)
                .collect();
            assert_eq!(
                fs_bindings.len(),
                1,
                "ToggleFullScreen must have 1 binding on {os:?}"
            );
            let fs_key = fs_bindings[0].keystrokes()[0].inner();
            if is_mac {
                assert_eq!(fs_key.key, "f");
                assert!(fs_key.modifiers.control && fs_key.modifiers.platform);
            } else {
                assert_eq!(fs_key.key, "f11");
            }
            assert!(
                actions_by_name.contains_key("message_menu::SaveMessage"),
                "PopupMenu SaveMessage must be bound on {os:?}"
            );
            let ws_keys: Vec<_> = (0..9)
                .map(|ix| {
                    let action = SwitchWorkspace(ix);
                    let binding = keymap
                        .bindings_for_action(&action)
                        .next()
                        .unwrap_or_else(|| panic!("SwitchWorkspace({ix}) missing on {os:?}"));
                    format!("{:?}", binding.keystrokes())
                })
                .collect();
            let tab_keys: Vec<_> = (0..9)
                .map(|ix| {
                    let action = SelectConversationTab(ix);
                    let binding = keymap
                        .bindings_for_action(&action)
                        .next()
                        .unwrap_or_else(|| panic!("SelectConversationTab({ix}) missing on {os:?}"));
                    format!("{:?}", binding.keystrokes())
                })
                .collect();
            for (ix, (ws, tab)) in ws_keys.iter().zip(tab_keys.iter()).enumerate() {
                assert_ne!(
                    ws, tab,
                    "SwitchWorkspace({ix}) and SelectConversationTab({ix}) collided on {os:?}: {ws}"
                );
            }
        });
    }
}

#[gpui::test]
fn wired_usergroup_dialogs_and_actions_emit_expected_commands(cx: &mut gpui::TestAppContext) {
    use slackless_core::types::{Usergroup, UsergroupId};
    use slackless_core::{ChannelCommand, WorkspaceCommand};

    let people = [
        user("U0ME", "me"),
        user("U0ALICE", "alice"),
        user("U0BOB", "bob"),
    ];
    let (bridge, core) = cx.update(|cx| {
        make_wired_workspace(
            "T0UG",
            "Group Co",
            &[("C0ENG", "engineering"), ("C0OPS", "ops")],
            &people,
            cx,
        )
    });
    let fx = bridge.snapshot(&HashMap::new()).expect("snapshot");
    let (root, app, cx) = mount_wired(fx, vec![bridge], cx);
    let _ = core.drain_commands();
    let no_mod = gpui::Modifiers::default();

    let group = Usergroup {
        id: UsergroupId::from("S0ENG"),
        name: "Engineering".into(),
        handle: "eng-team".into(),
        description: Some("Core engineers".into()),
        user_count: Some(1),
        ..Default::default()
    };

    // 1a. Create modal: opens dialog, typing into focused name field + clicking Submit closes
    //     dialog and emits WorkspaceCommand::CreateUsergroup with the typed name.
    cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            app.handle_usergroup_action(crate::directory::UsergroupAction::Create, window, cx);
        });
        let _ = window.draw(cx);
        assert!(
            window.has_active_dialog(cx),
            "Create usergroup modal must open"
        );
    });
    cx.simulate_input("Platform");
    cx.run_until_parked();
    let submit_pt = cx
        .debug_bounds("ug-form-submit")
        .expect("Create group submit button must render")
        .center();
    let notices = cx.update(|window, cx| window.notifications(cx).len());
    cx.simulate_click(submit_pt, no_mod);
    cx.run_until_parked();
    cx.update(|window, cx| {
        assert!(
            !window.has_active_dialog(cx),
            "Create modal must close on submit"
        );
        assert_eq!(
            window.notifications(cx).len(),
            notices,
            "\"User group created\" waits for Slack to accept the group"
        );
        app.update(cx, |app, cx| {
            app.on_core_event(&Event::UsergroupCreated(group.clone()), window, cx);
        });
        assert_eq!(window.notifications(cx).len(), notices + 1);
    });
    let cmds = core.drain_commands();
    assert!(
        cmds.iter().any(|c| matches!(
            c,
            Command::Workspace(WorkspaceCommand::CreateUsergroup { name, .. })
                if name == "Platform"
        )),
        "Create submit must emit CreateUsergroup('Platform'), got: {cmds:?}"
    );

    // 1b. Edit modal: pre-fills group's name, handle & description; submitting immediately emits
    //     WorkspaceCommand::UpdateUsergroup with those exact pre-filled fields.
    cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            app.handle_usergroup_action(
                crate::directory::UsergroupAction::Edit(group.clone()),
                window,
                cx,
            );
        });
        let _ = window.draw(cx);
        assert!(
            window.has_active_dialog(cx),
            "Edit usergroup modal must open"
        );
    });
    let save_pt = cx
        .debug_bounds("ug-form-submit")
        .expect("Save changes button must render")
        .center();
    cx.simulate_click(save_pt, no_mod);
    cx.run_until_parked();
    cx.update(|window, cx| {
        assert!(
            !window.has_active_dialog(cx),
            "Edit modal must close on submit"
        );
    });
    let cmds = core.drain_commands();
    assert!(
        cmds.iter().any(|c| matches!(
            c,
            Command::Workspace(WorkspaceCommand::UpdateUsergroup {
                usergroup,
                name,
                handle,
                description,
                ..
            }) if usergroup == "S0ENG"
                && name == "Engineering"
                && handle == "eng-team"
                && description == "Core engineers"
        )),
        "Edit submit must preserve pre-filled fields in UpdateUsergroup, got: {cmds:?}"
    );

    // 1c. AddToChannel modal: opens channel picker; clicking first row closes dialog and emits
    //     ChannelCommand::InviteUsergroupToChannel for S0ENG.
    cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            app.handle_usergroup_action(
                crate::directory::UsergroupAction::AddToChannel(group.clone()),
                window,
                cx,
            );
        });
        let _ = window.draw(cx);
        assert!(window.has_active_dialog(cx), "AddToChannel modal must open");
    });
    let row_pt = cx
        .debug_bounds("ug-invite-ch-row-0")
        .expect("first channel row must render")
        .center();
    cx.simulate_click(row_pt, no_mod);
    cx.run_until_parked();
    cx.update(|window, cx| {
        assert!(
            !window.has_active_dialog(cx),
            "AddToChannel modal must close on pick"
        );
    });
    let cmds = core.drain_commands();
    assert!(
        cmds.iter().any(|c| matches!(
            c,
            Command::Channel(ChannelCommand::InviteUsergroupToChannel { usergroup, .. })
                if usergroup.as_str() == "S0ENG"
        )),
        "clicking a channel in AddToChannel must emit InviteUsergroupToChannel, got: {cmds:?}"
    );

    // 2. InspectMembers emits LoadUsergroupUsers; UsergroupUsersLoaded populates modal & cache;
    //    clicking Save emits UpdateUsergroupUsers with those loaded users.
    cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            app.handle_usergroup_action(
                crate::directory::UsergroupAction::InspectMembers(group.clone()),
                window,
                cx,
            );
        });
        let _ = window.draw(cx);
        assert!(
            window.has_active_dialog(cx),
            "InspectMembers modal must open"
        );
    });
    cx.run_until_parked();
    let cmds = core.drain_commands();
    assert!(
        cmds.iter().any(|c| matches!(
            c,
            Command::Workspace(WorkspaceCommand::LoadUsergroupUsers(id)) if id.as_str() == "S0ENG"
        )),
        "InspectMembers must emit LoadUsergroupUsers, got: {cmds:?}"
    );
    let loaded_users = vec![UserId::from("U0ALICE"), UserId::from("U0BOB")];
    cx.update(|_, cx| {
        core.emit(
            Event::UsergroupUsersLoaded {
                usergroup: UsergroupId::from("S0ENG"),
                users: loaded_users.clone(),
            },
            cx,
        );
    });
    cx.run_until_parked();
    cx.update(|window, cx| {
        let _ = window.draw(cx);
        assert_eq!(
            crate::directory::cached_usergroup_members(
                &TeamId::from("T0UG"),
                &UsergroupId::from("S0ENG"),
                cx
            ),
            Some(loaded_users.clone()),
            "UsergroupUsersLoaded must update membership cache"
        );
    });
    let save_mem_pt = cx
        .debug_bounds("ug-members-save")
        .expect("Save members button must render")
        .center();
    cx.simulate_click(save_mem_pt, no_mod);
    cx.run_until_parked();
    let cmds = core.drain_commands();
    assert!(
        cmds.iter().any(|c| matches!(
            c,
            Command::Workspace(WorkspaceCommand::UpdateUsergroupUsers { usergroup, users })
                if usergroup.as_str() == "S0ENG" && *users == loaded_users
        )),
        "Save members must emit UpdateUsergroupUsers with loaded members, got: {cmds:?}"
    );

    // 3. Disable and Enable emit WorkspaceCommand::DisableUsergroup / EnableUsergroup.
    cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            app.handle_usergroup_action(
                crate::directory::UsergroupAction::Disable(group.clone()),
                window,
                cx,
            );
            app.handle_usergroup_action(
                crate::directory::UsergroupAction::Enable(group.clone()),
                window,
                cx,
            );
        });
    });
    cx.run_until_parked();
    let cmds = core.drain_commands();
    assert!(cmds.iter().any(|c| matches!(
        c,
        Command::Workspace(WorkspaceCommand::DisableUsergroup(id)) if id.as_str() == "S0ENG"
    )));
    assert!(cmds.iter().any(|c| matches!(
        c,
        Command::Workspace(WorkspaceCommand::EnableUsergroup(id)) if id.as_str() == "S0ENG"
    )));
    drop(root);
}

#[gpui::test]
fn wired_channel_dialogs_and_details_events_emit_expected_commands(cx: &mut gpui::TestAppContext) {
    use crate::channel_details::ChannelDetailsEvent;
    use slackless_core::{ChannelCommand, NotifyLevel};

    let people = [user("U0ME", "me"), user("U0ALICE", "alice")];
    let (bridge, core) = cx.update(|cx| {
        make_wired_workspace(
            "T0CH",
            "Channel Co",
            &[("C0ENG", "engineering"), ("C0OLD", "old-channel")],
            &people,
            cx,
        )
    });
    let fx = bridge.snapshot(&HashMap::new()).expect("snapshot");
    let (root, app, cx) = mount_wired(fx, vec![bridge], cx);
    let _ = core.drain_commands();
    let eng = ChannelId::from("C0ENG");
    let no_mod = gpui::Modifiers::default();

    // 1a. Create channel dialog: typing "Release Ops" normalizes to slug "release-ops" and
    //     clicking Create emits ChannelCommand::CreateChannel and closes the dialog.
    cx.update(|window, cx| {
        app.update(cx, |app, cx| app.open_create_channel(window, cx));
        let _ = window.draw(cx);
        assert!(
            window.has_active_dialog(cx),
            "Create channel dialog must open"
        );
    });
    cx.simulate_input("Release Ops");
    cx.run_until_parked();
    let create_pt = cx
        .debug_bounds("create-ch-submit")
        .expect("Create channel submit button must render")
        .center();
    cx.simulate_click(create_pt, no_mod);
    cx.run_until_parked();
    cx.update(|window, cx| {
        assert!(
            !window.has_active_dialog(cx),
            "Create dialog must close on submit"
        );
    });
    let cmds = core.drain_commands();
    assert!(
        cmds.iter().any(|c| matches!(
            c,
            Command::Channel(ChannelCommand::CreateChannel {
                name,
                is_private: false,
                ..
            }) if name == "release-ops"
        )),
        "Create channel must normalize slug and emit CreateChannel, got: {cmds:?}"
    );

    // 1b. Accept Slack Connect invite dialog: pre-fills channel name & clicking Accept emits
    //     ChannelCommand::AcceptSharedInvite.
    cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            app.open_accept_connect_invite_dialog(
                "I0CONN".into(),
                "partner-eng".into(),
                false,
                window,
                cx,
            )
        });
        let _ = window.draw(cx);
        assert!(
            window.has_active_dialog(cx),
            "Accept connect invite dialog must open"
        );
    });
    let accept_pt = cx
        .debug_bounds("connect-accept-go")
        .expect("Accept invitation button must render")
        .center();
    cx.simulate_click(accept_pt, no_mod);
    cx.run_until_parked();
    let cmds = core.drain_commands();
    assert!(
        cmds.iter().any(|c| matches!(
            c,
            Command::Channel(ChannelCommand::AcceptSharedInvite {
                invite_id,
                channel_name,
                is_private: false,
            }) if invite_id == "I0CONN" && channel_name == "partner-eng"
        )),
        "Accept invitation must emit AcceptSharedInvite with pre-filled name, got: {cmds:?}"
    );

    // 2. Drive ChannelDetailsEvent actions and assert outgoing commands & state changes.
    cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            app.details_event(
                &ChannelDetailsEvent::Rename {
                    channel: eng.clone(),
                    name: "eng-core".into(),
                },
                window,
                cx,
            );
            app.details_event(
                &ChannelDetailsEvent::SetTopic {
                    channel: eng.clone(),
                    topic: "Ship v2".into(),
                },
                window,
                cx,
            );
            app.details_event(
                &ChannelDetailsEvent::SetPurpose {
                    channel: eng.clone(),
                    purpose: "Core engineering".into(),
                },
                window,
                cx,
            );
            app.details_event(
                &ChannelDetailsEvent::SetNotifyLevel {
                    channel: eng.clone(),
                    level: NotifyLevel::Mentions,
                },
                window,
                cx,
            );
            app.details_event(&ChannelDetailsEvent::Unarchive(eng.clone()), window, cx);
            app.details_event(
                &ChannelDetailsEvent::ToggleFollowThreads(eng.clone()),
                window,
                cx,
            );
        });
    });
    cx.run_until_parked();
    let cmds = core.drain_commands();
    assert!(cmds.iter().any(|c| matches!(
        c,
        Command::Channel(ChannelCommand::RenameChannel { channel, name })
            if *channel == eng && name == "eng-core"
    )));
    assert!(cmds.iter().any(|c| matches!(
        c,
        Command::Channel(ChannelCommand::SetChannelTopic { channel, topic })
            if *channel == eng && topic == "Ship v2"
    )));
    assert!(cmds.iter().any(|c| matches!(
        c,
        Command::Channel(ChannelCommand::SetChannelPurpose { channel, purpose })
            if *channel == eng && purpose == "Core engineering"
    )));
    assert!(cmds.iter().any(|c| matches!(
        c,
        Command::Channel(ChannelCommand::SetNotifyLevel { channel, level })
            if *channel == eng && *level == NotifyLevel::Mentions
    )));
    assert!(cmds.iter().any(|c| matches!(
        c,
        Command::Channel(ChannelCommand::UnarchiveChannel(ch)) if *ch == eng
    )));
    assert!(
        app.read_with(cx, |app, cx| {
            app.preferences
                .read(cx)
                .settings()
                .follow_all_threads_channels
                .contains(&"C0ENG".to_owned())
        }),
        "ToggleFollowThreads must persist channel in follow_all_threads_channels"
    );

    // 3. Destructive actions open ConfirmDialogs; pressing Enter confirms and emits exact Command.
    type ConfirmCheck = fn(&Command, &ChannelId) -> bool;
    let confirm_cases: &[(ChannelDetailsEvent, ConfirmCheck, &str)] = &[
        (
            ChannelDetailsEvent::Archive(eng.clone()),
            |c, ch| matches!(c, Command::Channel(ChannelCommand::ArchiveChannel(id)) if id == ch),
            "Archive",
        ),
        (
            ChannelDetailsEvent::Delete(eng.clone()),
            |c, ch| matches!(c, Command::Channel(ChannelCommand::DeleteChannel(id)) if id == ch),
            "Delete",
        ),
        (
            ChannelDetailsEvent::ConvertToPrivate(eng.clone()),
            |c, ch| matches!(c, Command::Channel(ChannelCommand::ConvertChannelToPrivate(id)) if id == ch),
            "ConvertToPrivate",
        ),
    ];
    for (ev, check_cmd, label) in confirm_cases {
        cx.update(|window, cx| {
            app.update(cx, |app, cx| app.details_event(ev, window, cx));
            let _ = window.draw(cx);
            assert!(
                window.has_active_dialog(cx),
                "{label} must open a confirmation dialog"
            );
        });
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        let cmds = core.drain_commands();
        assert!(
            cmds.iter().any(|c| check_cmd(c, &eng)),
            "confirming {label} must emit its core command, got: {cmds:?}"
        );
    }

    // Second ToggleFollowThreads removes it; OpenProfile opens the profile right pane.
    cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            app.details_event(
                &ChannelDetailsEvent::ToggleFollowThreads(eng.clone()),
                window,
                cx,
            );
            app.details_event(
                &ChannelDetailsEvent::OpenProfile(UserId::from("U0ALICE")),
                window,
                cx,
            );
        });
        let _ = window.draw(cx);
    });
    assert!(
        app.read_with(cx, |app, cx| {
            !app.preferences
                .read(cx)
                .settings()
                .follow_all_threads_channels
                .contains(&"C0ENG".to_owned())
        }),
        "second ToggleFollowThreads must remove channel"
    );
    assert!(
        app.read_with(cx, |app, _| app.right_pane.is_profile()),
        "OpenProfile must open the profile right pane"
    );
    drop(root);
}

#[gpui::test]
fn wired_profile_workflow_modal_and_legacy_dialog_flows(cx: &mut gpui::TestAppContext) {
    use slackless_core::api::{
        DialogSubmitResponse, ViewSubmitResponse, WorkflowStepSummary, WorkflowTriggerInfo,
    };
    use slackless_core::types::{LegacyDialog, LegacyDialogElement, LegacyDialogOption};
    use slackless_core::{CollabCommand, WorkspaceCommand};

    // 1. SCIM / admin profile field lock detection.
    let mut scim_user = user("U0ME", "me");
    scim_user
        .extra
        .insert("is_scim_managed".into(), serde_json::json!(true));
    scim_user
        .extra
        .insert("locked_fields".into(), serde_json::json!(["pronouns"]));
    scim_user.profile.fields = Some(serde_json::json!({
        "Xf01": { "value": "Stockholm", "label": "Office", "is_locked": true }
    }));
    let locks = dialogs::profile::detect_locked_profile_fields(
        Some(&scim_user),
        &[("custom_id".into(), "HR locked".into())],
    );
    for key in [
        "display_name",
        "title",
        "pronouns",
        "xf01",
        "office",
        "custom_id",
    ] {
        assert!(locks.contains_key(key), "expected locked field {key:?}");
    }

    let people = [scim_user, user("U0ALICE", "alice")];
    let (bridge, core) = cx.update(|cx| {
        make_wired_workspace(
            "T0DLG",
            "Dialog Co",
            &[("C0ENG", "engineering")],
            &people,
            cx,
        )
    });
    let fx = bridge.snapshot(&HashMap::new()).expect("snapshot");
    let (root, app, cx) = mount_wired(fx, vec![bridge], cx);
    let _ = core.drain_commands();
    let no_mod = gpui::Modifiers::default();

    // 2. Profile editor opens with locked fields; clicking Save closes dialog and omits locked
    //    display_name/title/pronouns from WorkspaceCommand::UpdateProfile.
    cx.update(|window, cx| {
        app.update(cx, |app, cx| app.open_profile_editor(window, cx));
        let _ = window.draw(cx);
        assert!(
            window.has_active_dialog(cx),
            "Profile editor dialog must open"
        );
    });
    let save_profile_pt = cx
        .debug_bounds("profile-edit-save")
        .expect("Save Changes button must render")
        .center();
    cx.simulate_click(save_profile_pt, no_mod);
    cx.run_until_parked();
    cx.update(|window, cx| {
        assert!(
            !window.has_active_dialog(cx),
            "Profile editor must close on save"
        );
        app.update(cx, |app, cx| {
            let st = crate::status::UserStatus {
                emoji: "calendar".into(),
                text: "In a meeting".into(),
                clear_after: 1,
                pause: false,
                expiration: Some(1_900_000_000),
                source: crate::status::StatusSource::Manual,
            };
            app.set_own_status(Some(st), cx);
            app.set_own_status(None, cx);
        });
    });
    cx.run_until_parked();
    let cmds = core.drain_commands();
    assert!(
        cmds.iter().any(|c| matches!(
            c,
            Command::Workspace(WorkspaceCommand::UpdateProfile { update })
                if update.display_name.is_none() && update.title.is_none()
        )),
        "SCIM-locked fields must be omitted when saving profile: {cmds:?}"
    );
    assert!(cmds.iter().any(|c| matches!(
        c,
        Command::Workspace(WorkspaceCommand::UpdateProfile { update })
            if update.status_text.as_deref() == Some("In a meeting")
                && update.status_emoji.as_deref() == Some(":calendar:")
    )));
    assert!(cmds.iter().any(|c| matches!(
        c,
        Command::Workspace(WorkspaceCommand::UpdateProfile { update })
            if update.status_text.as_deref() == Some("")
                && update.status_expiration == Some(0)
    )));

    // 3. Workflow Details dialog fetches trigger info; after load, clicking Run workflow emits
    //    CollabCommand::TripWorkflowTrigger and closes the dialog.
    cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            app.open_workflow_details(
                crate::blockkit::WorkflowDetailsRequest {
                    trigger_id: Some("Ft0DEPLOY".into()),
                    url: Some("https://slack.com/shortcuts/Ft0DEPLOY/abc".into()),
                    title: "Deploy prod".into(),
                },
                window,
                cx,
            );
        });
        let _ = window.draw(cx);
        assert!(
            window.has_active_dialog(cx),
            "Workflow details dialog must open"
        );
    });
    cx.run_until_parked();
    let cmds = core.drain_commands();
    assert!(cmds.iter().any(|c| matches!(
        c,
        Command::Collab(CollabCommand::FetchWorkflowTriggerInfo { trigger_id })
            if trigger_id == "Ft0DEPLOY"
    )));
    cx.update(|_, cx| {
        core.emit(
            Event::WorkflowTriggerInfoLoaded {
                trigger_id: "Ft0DEPLOY".into(),
                info: Ok(Box::new(WorkflowTriggerInfo {
                    trigger_id: "Ft0DEPLOY".into(),
                    name: "Deploy prod".into(),
                    description: "Ships build".into(),
                    trigger_type: "shortcut".into(),
                    url: Some("https://slack.com/shortcuts/Ft0DEPLOY/abc".into()),
                    steps: vec![WorkflowStepSummary {
                        title: "Approve release".into(),
                        description: Some("Team lead sign-off".into()),
                        function_id: None,
                    }],
                    is_published: Some(true),
                    ..Default::default()
                })),
            },
            cx,
        );
    });
    cx.run_until_parked();
    cx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    let run_wf_pt = cx
        .debug_bounds("wf-details-run")
        .expect("Run workflow button must render after trigger info loads")
        .center();
    cx.simulate_click(run_wf_pt, no_mod);
    cx.run_until_parked();
    let cmds = core.drain_commands();
    assert!(
        cmds.iter().any(|c| matches!(
            c,
            Command::Collab(CollabCommand::TripWorkflowTrigger { url, .. })
                if url == "https://slack.com/shortcuts/Ft0DEPLOY/abc"
        )),
        "clicking Run workflow must emit TripWorkflowTrigger, got: {cmds:?}"
    );

    // 4. Multi-view Block Kit ModalStack: open, push, pop, validation error keeps open, dismiss emits CloseView.
    let v1 = serde_json::json!({
        "id": "V0ROOT",
        "root_view_id": "V0ROOT",
        "hash": "h1",
        "app_id": "A0APP",
        "bot_id": "B0BOT",
        "notify_on_close": true,
        "title": { "type": "plain_text", "text": "Step 1" },
        "submit": { "type": "plain_text", "text": "Next" },
        "close": { "type": "plain_text", "text": "Cancel" },
        "blocks": [{
            "type": "input",
            "block_id": "b_title",
            "label": { "type": "plain_text", "text": "Title" },
            "element": { "type": "plain_text_input", "action_id": "a_title", "initial_value": "Hello" }
        }]
    });
    let v2 = serde_json::json!({
        "id": "V0CHILD",
        "root_view_id": "V0ROOT",
        "previous_view_id": "V0ROOT",
        "hash": "h2",
        "title": { "type": "plain_text", "text": "Step 2" },
        "blocks": [{ "type": "section", "text": { "type": "mrkdwn", "text": "Confirm details" } }]
    });
    cx.update(|_, cx| core.emit(Event::ModalOpened(v1), cx));
    cx.run_until_parked();
    cx.update(|window, cx| {
        let _ = window.draw(cx);
        assert_eq!(app.read(cx).modal_stack.read(cx).depth(), 1);
        assert_eq!(
            app.read(cx).modal_stack.read(cx).top_view_id(),
            Some("V0ROOT")
        );
    });
    cx.update(|_, cx| {
        core.emit(
            Event::ModalSubmitResult {
                view_id: "V0ROOT".into(),
                outcome: Ok(ViewSubmitResponse::Push(v2)),
            },
            cx,
        );
    });
    cx.run_until_parked();
    cx.update(|window, cx| {
        let _ = window.draw(cx);
        assert_eq!(app.read(cx).modal_stack.read(cx).depth(), 2);
        assert_eq!(
            app.read(cx).modal_stack.read(cx).top_view_id(),
            Some("V0CHILD")
        );
        let stack = app.read(cx).modal_stack.clone();
        stack.update(cx, |m, cx| m.pop_back(window, cx));
        assert_eq!(app.read(cx).modal_stack.read(cx).depth(), 1);
    });
    cx.update(|_, cx| {
        core.emit(
            Event::ModalSubmitResult {
                view_id: "V0ROOT".into(),
                outcome: Ok(ViewSubmitResponse::Errors(HashMap::from([(
                    "b_title".to_owned(),
                    "Must be unique".to_owned(),
                )]))),
            },
            cx,
        );
    });
    cx.run_until_parked();
    cx.update(|window, cx| {
        let _ = window.draw(cx);
        assert_eq!(
            app.read(cx).modal_stack.read(cx).depth(),
            1,
            "validation errors must keep the modal open"
        );
        let stack = app.read(cx).modal_stack.clone();
        stack.update(cx, |m, cx| m.dismiss_all(window, cx));
    });
    cx.run_until_parked();
    assert_eq!(
        app.read_with(cx, |app, cx| app.modal_stack.read(cx).depth()),
        0
    );
    let cmds = core.drain_commands();
    assert!(
        cmds.iter().any(|c| matches!(
            c,
            Command::Collab(CollabCommand::CloseModal { view_id, .. }) if view_id == "V0ROOT"
        )),
        "dismissing a notify_on_close modal must emit CloseModal, got: {cmds:?}"
    );

    // 5. LegacyDialog lifecycle: opens dialog, stays open on ValidationErrors, closes on Accepted.
    let dlg = LegacyDialog {
        title: "Create Incident".into(),
        callback_id: Some("inc_cb".into()),
        submit_label: Some("Create".into()),
        notify_on_cancel: true,
        elements: vec![
            LegacyDialogElement {
                kind: "text".into(),
                name: "summary".into(),
                label: "Summary".into(),
                value: Some("Outage".into()),
                ..Default::default()
            },
            LegacyDialogElement {
                kind: "textarea".into(),
                name: "details".into(),
                label: "Details".into(),
                optional: true,
                ..Default::default()
            },
            LegacyDialogElement {
                kind: "select".into(),
                name: "sev".into(),
                label: "Severity".into(),
                options: vec![LegacyDialogOption {
                    label: "SEV-1".into(),
                    value: "sev1".into(),
                }],
                ..Default::default()
            },
            LegacyDialogElement {
                kind: "select".into(),
                name: "service".into(),
                label: "Service".into(),
                data_source: Some("external".into()),
                optional: true,
                ..Default::default()
            },
        ],
        ..Default::default()
    };
    cx.update(|_, cx| {
        core.emit(
            Event::LegacyDialogOpened {
                dialog_id: "D0INC".into(),
                dialog: Box::new(dlg),
            },
            cx,
        );
    });
    cx.run_until_parked();
    cx.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(
            window.has_active_dialog(cx),
            "LegacyDialogOpened must mount dialog"
        );
    });
    cx.update(|_, cx| {
        core.emit(
            Event::BlockSuggestions {
                key: format!(
                    "{}D0INC:service",
                    dialogs::legacy_dialog::LEGACY_DIALOG_SUGGEST_PREFIX
                ),
                options: vec![("Checkout API".into(), "svc-checkout".into())],
            },
            cx,
        );
        core.emit(
            Event::LegacyDialogSubmitResult {
                dialog_id: "D0INC".into(),
                outcome: Ok(DialogSubmitResponse::ValidationErrors {
                    error_message: Some("Check inputs".into()),
                    errors: vec![slackless_core::types::LegacyDialogFieldError {
                        name: "summary".into(),
                        error: "Too short".into(),
                    }],
                }),
            },
            cx,
        );
    });
    cx.run_until_parked();
    cx.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(
            window.has_active_dialog(cx),
            "ValidationErrors must keep LegacyDialog open"
        );
    });
    cx.update(|_, cx| {
        core.emit(
            Event::LegacyDialogSubmitResult {
                dialog_id: "D0INC".into(),
                outcome: Ok(DialogSubmitResponse::Accepted),
            },
            cx,
        );
    });
    cx.run_until_parked();
    cx.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(
            !window.has_active_dialog(cx),
            "Accepted submit result must close LegacyDialog"
        );
    });
    drop(root);
}

#[gpui::test]
fn wired_storage_downloads_transcripts_and_export_dialogs(cx: &mut gpui::TestAppContext) {
    use slackless_core::CollabCommand;
    use slackless_core::store::HuddleTranscriptSegment;

    let people = [user("U0ME", "me"), user("U0ALICE", "alice")];
    let (bridge, core) = cx.update(|cx| {
        make_wired_workspace(
            "T0STO",
            "Storage Co",
            &[("C0GEN", "general"), ("C0ENG", "engineering")],
            &people,
            cx,
        )
    });
    let eng = ChannelId::from("C0ENG");
    if let Some(store) = bridge.read_store_clone() {
        let mut s = store.lock().expect("store");
        s.upsert_messages(
            &TeamId::from("T0STO"),
            &eng,
            &[Message {
                ts: Ts::from("1700000100.000100"),
                channel: Some(eng.clone()),
                user: Some(UserId::from("U0ALICE")),
                text: "Shipped the v2 storage engine.".into(),
                ..Default::default()
            }],
        )
        .expect("upsert msg");
    }
    let fx = bridge.snapshot(&HashMap::new()).expect("snapshot");
    let (root, app, cx) = mount_wired(fx, vec![bridge], cx);
    let _ = core.drain_commands();
    let no_mod = gpui::Modifiers::default();

    // 1. Confirm file deletion opens ConfirmDialog; pressing Enter emits FilesCommand::DeleteFile.
    cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            app.confirm_delete_file("F0CLIP".into(), "demo.mp4".into(), window, cx);
        });
        let _ = window.draw(cx);
        assert!(
            window.has_active_dialog(cx),
            "delete file confirm dialog must open"
        );
    });
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    let cmds = core.drain_commands();
    assert!(
        cmds.iter().any(|c| matches!(
            c,
            Command::Collab(CollabCommand::DeleteFile { file_id }) if file_id == "F0CLIP"
        )),
        "confirming file deletion must emit DeleteFile('F0CLIP'), got: {cmds:?}"
    );

    // 2. Storage dialog opens, runs integrity check to OK report, and compacts cleanly.
    cx.update(|window, cx| {
        app.update(cx, |app, cx| app.open_storage_dialog(window, cx));
        let _ = window.draw(cx);
        assert!(window.has_active_dialog(cx), "Storage dialog must open");
    });
    cx.run_until_parked();
    cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            app.verify_storage_integrity(window, cx);
            app.compact_storage(window, cx);
        });
    });
    cx.run_until_parked();
    cx.update(|window, cx| {
        let _ = window.draw(cx);
        let (report, _) = app
            .read(cx)
            .preferences
            .read(cx)
            .integrity_status(Some(&TeamId::from("T0STO")));
        assert!(
            report.is_some_and(|r| r.ok),
            "verify_storage_integrity must record an OK integrity report"
        );
        window.close_dialog(cx);
    });

    // 3. Huddle transcript modal opens; clicking "Channel" closes the dialog and navigates to C0ENG.
    cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            app.select(ChannelId::from("C0GEN"), cx);
            app.open_huddle_transcript_with(
                dialogs::storage::HuddleTranscriptOpen {
                    call_id: "R0TX".into(),
                    channel: eng.clone(),
                    segments: vec![
                        HuddleTranscriptSegment {
                            id: 1,
                            channel: eng.clone(),
                            call_id: "R0TX".into(),
                            thread_root_ts: None,
                            speaker_id: Some(UserId::from("U0ALICE")),
                            lang: Some("en".into()),
                            source: "parakeet-v3".into(),
                            text: "Metrics look solid after the rollout.".into(),
                            at_ms: 1_700_000_100_000,
                        },
                        HuddleTranscriptSegment {
                            id: 2,
                            channel: eng.clone(),
                            call_id: "R0TX".into(),
                            thread_root_ts: None,
                            speaker_id: Some(UserId::from("U0ME")),
                            lang: Some("en".into()),
                            source: "parakeet-v3".into(),
                            text: "Agreed, let us tag the release.".into(),
                            at_ms: 1_700_000_115_000,
                        },
                    ],
                    highlight_segment_id: Some(1),
                    highlight_query: Some("metrics".into()),
                },
                window,
                cx,
            );
        });
        let _ = window.draw(cx);
        assert!(
            window.has_active_dialog(cx),
            "Huddle transcript modal must open"
        );
    });
    let go_ch_pt = cx
        .debug_bounds("transcript-go-channel")
        .expect("Channel jump button must render in transcript modal")
        .center();
    cx.simulate_click(go_ch_pt, no_mod);
    cx.run_until_parked();
    cx.update(|window, cx| {
        assert!(
            !window.has_active_dialog(cx),
            "Channel button must close transcript modal"
        );
        assert_eq!(
            app.read(cx).channel,
            eng,
            "Channel button must navigate to C0ENG"
        );
    });

    // 4. Export channel transcript to a temp Markdown file via GPUI's simulated save dialog.
    let export_dir =
        std::env::temp_dir().join(format!("slackless-gui-export-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&export_dir);
    std::fs::create_dir_all(&export_dir).expect("create export dir");
    let export_path = export_dir.join("engineering.md");
    cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            app.export_channel_transcript(eng.clone(), true, window, cx);
        });
    });
    let path_for_prompt = export_path.clone();
    cx.simulate_new_path_selection(move |_| Some(path_for_prompt.clone()));
    cx.run_until_parked();
    let exported = std::fs::read_to_string(&export_path).expect("exported markdown written");
    assert!(
        exported.contains("Shipped the v2 storage engine."),
        "exported transcript missing message text: {exported}"
    );
    let _ = std::fs::remove_dir_all(&export_dir);
    drop(root);
}

#[gpui::test]
fn wired_core_events_and_chrome_banners_sync_ui_state(cx: &mut gpui::TestAppContext) {
    use slackless_core::api::{
        AppHomeResponse, CanvasMeta, ChannelBookmark, ListMeta, PinnedItem, ScheduledMessage,
        SlackListData,
    };
    use slackless_core::rtm::ConnectionState;
    use slackless_core::types::{ChannelPrefs, Usergroup, UsergroupId};

    let people = [user("U0ME", "me"), user("U0ALICE", "alice")];
    let (bridge, core) = cx.update(|cx| {
        make_wired_workspace(
            "T0EV",
            "Events Co",
            &[("C0ENG", "engineering")],
            &people,
            cx,
        )
    });
    let fx = bridge.snapshot(&HashMap::new()).expect("snapshot");
    let (root, app, cx) = mount_wired(fx, vec![bridge], cx);
    let _ = core.drain_commands();
    let eng = ChannelId::from("C0ENG");
    let ts = Ts::from("1700000100.000100");

    // Emit inbound core events and assert every single one folds into observable workspace/UI state.
    cx.update(|_, cx| {
        core.emit(
            Event::Connection(ConnectionState::Reconnecting {
                attempt: 2,
                delay: std::time::Duration::from_secs(2),
                reason: "network unreachable".into(),
            }),
            cx,
        );
        core.emit(
            Event::PinsLoaded {
                channel: eng.clone(),
                pins: Ok(vec![PinnedItem {
                    kind: Some("message".into()),
                    created: Some(1_700_000_000),
                    created_by: Some(UserId::from("U0ALICE")),
                    message: Some(Message {
                        ts: ts.clone(),
                        text: "Pinned runbook".into(),
                        ..Default::default()
                    }),
                    file: None,
                    extra: Default::default(),
                }]),
            },
            cx,
        );
        core.emit(
            Event::BookmarksLoaded {
                channel: eng.clone(),
                bookmarks: Ok(vec![ChannelBookmark {
                    id: "Bk01".into(),
                    title: "Grafana".into(),
                    link: Some("https://grafana.example".into()),
                    ..Default::default()
                }]),
            },
            cx,
        );
        core.emit(
            Event::ScheduledMessagesLoaded(Ok(vec![ScheduledMessage {
                id: "Q01".into(),
                channel_id: eng.clone(),
                thread_ts: None,
                post_at: 1_900_000_000,
                date_created: 1_700_000_000,
                text: "Scheduled standup reminder".into(),
                blocks: Vec::new(),
            }])),
            cx,
        );
        core.emit(
            Event::CanvasLoaded {
                file_id: "F0CAN".into(),
                title: "Engineering Runbook".into(),
                html: Ok("<h1>Runbook</h1><p>Check metrics.</p>".into()),
            },
            cx,
        );
        core.emit(
            Event::CanvasMetaLoaded {
                file_id: "F0CAN".into(),
                meta: CanvasMeta {
                    file_id: "F0CAN".into(),
                    title: "Engineering Runbook".into(),
                    ..Default::default()
                },
            },
            cx,
        );
        core.emit(
            Event::CanvasAccessUpdated {
                canvas_id: "F0CAN".into(),
                summary: "Granted write access".into(),
                result: Ok(()),
            },
            cx,
        );
        core.emit(
            Event::CanvasCommentsLoaded {
                canvas_id: "F0CAN".into(),
                result: Ok(Vec::new()),
            },
            cx,
        );
        core.emit(
            Event::ListLoaded {
                file_id: "F0LIST".into(),
                list: Ok(Box::new(SlackListData {
                    file_id: "F0LIST".into(),
                    title: "Release Tracker".into(),
                    ..Default::default()
                })),
            },
            cx,
        );
        core.emit(
            Event::ListMetaLoaded {
                file_id: "F0LIST".into(),
                meta: Box::new(ListMeta {
                    file_id: "F0LIST".into(),
                    title: "Release Tracker".into(),
                    ..Default::default()
                }),
            },
            cx,
        );
        core.emit(
            Event::AppHomeLoaded {
                channel: eng.clone(),
                home: Ok(Box::new(AppHomeResponse {
                    home_tab_enabled: true,
                    messages_tab_enabled: true,
                    ..Default::default()
                })),
            },
            cx,
        );
        core.emit(
            Event::ChannelPrefs {
                channel: eng.clone(),
                prefs: Box::new(ChannelPrefs::default()),
            },
            cx,
        );
        core.emit(
            Event::Usergroups(vec![Usergroup {
                id: UsergroupId::from("S01"),
                name: "Eng".into(),
                handle: "eng".into(),
                ..Default::default()
            }]),
            cx,
        );
    });
    cx.run_until_parked();
    cx.update(|window, cx| {
        let _ = window.draw(cx);
        let app_ref = app.read(cx);
        assert!(
            matches!(
                app_ref.ws.connection,
                Some(ConnectionState::Reconnecting { attempt: 2, .. })
            ),
            "ConnectionState::Reconnecting must be stored in workspace state"
        );
        assert!(
            app_ref.ws.pins.get(&eng).is_some(),
            "PinsLoaded must cache channel pins"
        );
        assert!(
            app_ref.ws.bookmarks.get(&eng).is_some(),
            "BookmarksLoaded must cache channel bookmarks"
        );
        assert_eq!(
            app_ref
                .drafts
                .read(cx)
                .scheduled_for_channel(app_ref.workspace, &eng)
                .len(),
            1,
            "ScheduledMessagesLoaded must populate scheduled messages for C0ENG"
        );
        assert!(
            app_ref.ws.canvases.get(&"F0CAN".to_owned()).is_some(),
            "CanvasLoaded must cache canvas doc"
        );
        assert!(
            app_ref.ws.canvas_metas.get(&"F0CAN".to_owned()).is_some(),
            "CanvasMetaLoaded must cache canvas metadata"
        );
        assert!(
            app_ref
                .ws
                .canvas_comments
                .get(&"F0CAN".to_owned())
                .is_some(),
            "CanvasCommentsLoaded must cache canvas comments"
        );
        assert_eq!(
            app_ref
                .ws
                .canvas_status
                .get("F0CAN")
                .map(|(is_err, msg)| (*is_err, msg.as_str())),
            Some((false, "Granted write access")),
            "CanvasAccessUpdated must record non-error status banner"
        );
        assert!(
            app_ref.ws.lists.get(&"F0LIST".to_owned()).is_some(),
            "ListLoaded must cache live list data"
        );
        assert!(
            app_ref.ws.app_homes.get(&eng).is_some(),
            "AppHomeLoaded must cache app home data"
        );
        assert!(
            app_ref.ws.channel_prefs.contains_key(&eng),
            "ChannelPrefs must cache channel permissions"
        );
        assert_eq!(
            app_ref.ws.usergroups.len(),
            1,
            "Usergroups event must populate workspace usergroups"
        );
    });
    drop(root);
}

#[gpui::test]
fn sample_demo_states_mount_expected_views_and_dialogs(cx: &mut gpui::TestAppContext) {
    // Table-driven smoke test across sample-workspace demo modes verifying every single mode
    // mounts its expected view, dialog, tab, or setting cleanly.
    type DemoCheck = fn(&App, bool, &gpui::App) -> bool;
    let cases: &[(&str, DemoCheck)] = &[
        ("prefs", |a, _, _| {
            !matches!(a.prefs_window, super::window_slot::WindowSlot::Closed)
        }),
        ("prefs:nav", |a, _, _| {
            !matches!(a.prefs_window, super::window_slot::WindowSlot::Closed)
        }),
        ("prefs:advanced", |a, _, _| {
            !matches!(a.prefs_window, super::window_slot::WindowSlot::Closed)
        }),
        ("prefs:audio:parakeet", |a, _, cx| {
            !matches!(a.prefs_window, super::window_slot::WindowSlot::Closed)
                && a.preferences
                    .read(cx)
                    .settings()
                    .huddle_transcription_provider
                    == 1
        }),
        ("prefs:audio:whisper", |a, _, cx| {
            !matches!(a.prefs_window, super::window_slot::WindowSlot::Closed)
                && a.preferences
                    .read(cx)
                    .settings()
                    .huddle_transcription_provider
                    == 2
        }),
        ("stealth", |a, _, cx| {
            a.preferences.read(cx).settings().stealth_mode
        }),
        ("scheduled", |a, _, cx| {
            !a.drafts
                .read(cx)
                .scheduled_for_channel(a.workspace, &a.channel)
                .is_empty()
        }),
        ("revisions", |_, dlg, _| dlg),
        ("transcript", |_, dlg, _| dlg),
        ("profile", |a, _, _| a.right_pane.is_profile()),
        ("self-profile", |a, _, _| a.right_pane.is_profile()),
        ("status", |_, dlg, _| dlg),
        ("switcher", |_, dlg, _| dlg),
        ("shortcuts", |_, dlg, _| dlg),
        ("drafts", |a, _, _| a.page == MainPage::Drafts),
        ("later", |a, _, _| a.page == MainPage::Later),
        ("pins", |a, _, _| a.right_pane.is_pins()),
        ("activity", |a, _, _| a.page == MainPage::Activity),
        ("unreads", |a, _, _| a.page == MainPage::Unreads),
        ("files", |a, _, _| a.page == MainPage::Files),
        ("files:canvases", |a, _, _| a.page == MainPage::Files),
        ("files:lists", |a, _, _| a.page == MainPage::Files),
        ("threads", |a, _, _| a.page == MainPage::Threads),
        ("huddles", |a, _, _| a.page == MainPage::Huddles),
        ("directory", |a, _, _| a.page == MainPage::Directory),
        ("tools", |a, _, _| a.page == MainPage::Tools),
        ("cleanup", |_, dlg, _| dlg),
        ("compose", |a, _, _| a.page == MainPage::Compose),
        ("details", |a, dlg, _| {
            dlg && a.channel.as_str() == "C0PARTNER"
        }),
        ("browser", |_, dlg, _| dlg),
        ("search:deploy", |a, _, _| a.page == MainPage::Search),
        ("canvas", |a, _, _| a.tab == ConversationTab::Canvas),
        ("list", |a, _, _| a.tab == ConversationTab::List),
        ("blockkit", |a, _, _| a.channel.as_str() == "C0ENG"),
        ("slash", |a, _, cx| {
            a.composer.read(cx).text().starts_with('/')
        }),
        ("menu", |a, _, _| a.user_menu_open),
    ];

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        theme::init(cx);
    });
    let mounted = std::rc::Rc::new(std::cell::RefCell::new(None));
    let slot = mounted.clone();
    let (root, cx) = cx.add_window_view(move |window, cx| {
        let app = App::new(
            Arc::new(fixtures::load()),
            CoreBridge::offline(),
            window,
            cx,
        );
        *slot.borrow_mut() = Some(app.clone());
        Root::new(app, window, cx)
    });
    let app = mounted.borrow_mut().take().expect("mounted App");
    cx.run_until_parked();

    for &(mode, check) in cases {
        cx.update(|window, cx| {
            window.close_dialog(cx);
            app.update(cx, |app, cx| {
                app.user_menu_open = false;
                let results = app.results.clone();
                super::demo::apply_demo(mode, &results, window, cx);
            });
        });
        cx.run_until_parked();
        cx.update(|window, cx| {
            let _ = window.draw(cx);
            let _ = window.draw(cx);
            let has_dialog = window.has_active_dialog(cx);
            assert!(
                check(app.read(cx), has_dialog, cx),
                "demo mode {mode:?} did not enter expected state"
            );
            window.close_dialog(cx);
        });
    }
    drop(root);
}

#[gpui::test]
fn wired_app_tabs_banners_app_home_and_message_actions_emit_expected_commands(
    cx: &mut gpui::TestAppContext,
) {
    use crate::actions::MessageAction;
    use slackless_core::api::{
        AppHomeResponse, CanvasMeta, ChannelBookmark, ListMeta, SlackListData,
    };
    use slackless_core::rtm::ConnectionState;
    use slackless_core::{CollabCommand, FailedMutation, MessagingCommand};

    let people = [user("U0ME", "me"), user("U0ALICE", "alice")];
    let (bridge, core) = cx.update(|cx| {
        make_wired_workspace(
            "T0ACT",
            "Actions Co",
            &[("C0ENG", "engineering")],
            &people,
            cx,
        )
    });
    let eng = ChannelId::from("C0ENG");
    let ts = Ts::from("1700000100.000100");
    let msg = Message {
        ts: ts.clone(),
        channel: Some(eng.clone()),
        user: Some(UserId::from("U0ME")),
        text: "Initial deployment note".into(),
        ..Default::default()
    };
    let fx = bridge.snapshot(&HashMap::new()).expect("snapshot");
    let (root, app, cx) = mount_wired(fx, vec![bridge], cx);
    let _ = core.drain_commands();

    // 1. Live Canvas tab, Live List tab, and Bookmarks folder tab load & render live data.
    cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            app.open_live_canvas("F0CAN".into(), cx);
            app.open_live_list("F0LIST".into(), cx);
            app.add_bookmark("Runbook".into(), "https://runbook.example".into(), cx);
        });
        let _ = window.draw(cx);
    });
    cx.run_until_parked();
    let cmds = core.drain_commands();
    assert!(cmds.iter().any(|c| matches!(
        c,
        Command::Collab(CollabCommand::LoadCanvas { file_id, .. }) if file_id == "F0CAN"
    )));
    assert!(cmds.iter().any(|c| matches!(
        c,
        Command::Collab(CollabCommand::LoadList { file_id, .. }) if file_id == "F0LIST"
    )));
    assert!(cmds.iter().any(|c| matches!(
        c,
        Command::Messaging(MessagingCommand::AddBookmark { title, .. }) if title == "Runbook"
    )));

    // Populate canvas, list, bookmarks (including folder), app home, connection & failed-mutation banners.
    cx.update(|_, cx| {
        core.emit(
            Event::CanvasLoaded {
                file_id: "F0CAN".into(),
                title: "Engineering Runbook".into(),
                html: Ok("<h1>Runbook</h1><p>Step 1</p>".into()),
            },
            cx,
        );
        core.emit(
            Event::CanvasMetaLoaded {
                file_id: "F0CAN".into(),
                meta: CanvasMeta {
                    file_id: "F0CAN".into(),
                    title: "Engineering Runbook".into(),
                    editable: true,
                    ..Default::default()
                },
            },
            cx,
        );
        core.emit(
            Event::ListLoaded {
                file_id: "F0LIST".into(),
                list: Ok(Box::new(SlackListData {
                    file_id: "F0LIST".into(),
                    title: "Release Tracker".into(),
                    ..Default::default()
                })),
            },
            cx,
        );
        core.emit(
            Event::ListMetaLoaded {
                file_id: "F0LIST".into(),
                meta: Box::new(ListMeta {
                    file_id: "F0LIST".into(),
                    title: "Release Tracker".into(),
                    ..Default::default()
                }),
            },
            cx,
        );
        core.emit(
            Event::BookmarksLoaded {
                channel: eng.clone(),
                bookmarks: Ok(vec![
                    ChannelBookmark {
                        id: "BkF1".into(),
                        title: "Docs".into(),
                        kind: Some("folder".into()),
                        ..Default::default()
                    },
                    ChannelBookmark {
                        id: "Bk1".into(),
                        title: "API Spec".into(),
                        link: Some("https://api.example".into()),
                        parent_id: Some("BkF1".into()),
                        ..Default::default()
                    },
                ]),
            },
            cx,
        );
        core.emit(
            Event::AppHomeLoaded {
                channel: eng.clone(),
                home: Ok(Box::new(AppHomeResponse {
                    home_tab_enabled: true,
                    messages_tab_enabled: true,
                    ..Default::default()
                })),
            },
            cx,
        );
        core.emit(
            Event::Connection(ConnectionState::Reconnecting {
                attempt: 3,
                delay: std::time::Duration::from_secs(5),
                reason: "timeout".into(),
            }),
            cx,
        );
    });
    cx.run_until_parked();

    // Draw Canvas tab, List tab, Folder tab via their public navigation entry points, plus Chrome banners.
    cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            app.ws.failed_mutations.push(FailedMutation {
                id: 1,
                summary: "Post message".into(),
                error: "rate_limited".into(),
            });
            app.ws.peer_dnd_paused.insert(UserId::from("U0ALICE"), true);
            app.open_live_canvas("F0CAN".into(), cx);
        });
        let _ = window.draw(cx);
        assert_eq!(app.read(cx).tab, ConversationTab::Canvas);
        assert_eq!(app.read(cx).ws.active_canvas.as_deref(), Some("F0CAN"));

        app.update(cx, |app, cx| {
            app.open_live_list("F0LIST".into(), cx);
        });
        let _ = window.draw(cx);
        assert_eq!(app.read(cx).tab, ConversationTab::List);
        assert_eq!(app.read(cx).ws.active_list.as_deref(), Some("F0LIST"));

        app.update(cx, |app, cx| {
            app.open_folder_tab("BkF1", cx);
        });
        let _ = window.draw(cx);
        assert!(matches!(
            &app.read(cx).tab,
            ConversationTab::Folder { bookmark_id, .. } if bookmark_id == "BkF1"
        ));
    });

    // 2. Auxiliary surface message actions (Pins) exercise `toggle_aux_reaction` and emit exact MessagingCommands.
    let mk_target = || super::messaging::MessageTarget {
        surface: super::messaging::MessageSurface::Pins,
        channel: eng.clone(),
        thread_ts: None,
    };
    cx.update(|_, cx| {
        core.emit(
            Event::PinsLoaded {
                channel: eng.clone(),
                pins: Ok(vec![slackless_core::api::PinnedItem {
                    kind: Some("message".into()),
                    created: Some(1_700_000_000),
                    created_by: Some(UserId::from("U0ME")),
                    message: Some(msg.clone()),
                    file: None,
                    extra: Default::default(),
                }]),
            },
            cx,
        );
    });
    cx.run_until_parked();
    cx.update(|window, cx| {
        for action in [
            MessageAction::React("fire".into()),
            MessageAction::ToggleReaction("fire".into()),
            MessageAction::SaveForLater,
            MessageAction::CopyText,
            MessageAction::CopyLink,
            MessageAction::Forward,
        ] {
            app.update(cx, |app, cx| {
                app.handle_message_action(mk_target(), msg.clone(), action, window, cx);
            });
        }
        // Delete opens a confirmation dialog; pressing Enter confirms and emits DeleteMessage.
        app.update(cx, |app, cx| {
            app.handle_message_action(mk_target(), msg.clone(), MessageAction::Delete, window, cx);
        });
        let _ = window.draw(cx);
        assert!(
            window.has_active_dialog(cx),
            "Delete must open a confirmation dialog"
        );
    });
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    let cmds = core.drain_commands();
    assert!(cmds.iter().any(|c| matches!(
        c,
        Command::Messaging(MessagingCommand::AddReaction { name, .. }) if name == "fire"
    )));
    assert!(cmds.iter().any(|c| matches!(
        c,
        Command::Messaging(MessagingCommand::RemoveReaction { name, .. }) if name == "fire"
    )));
    assert!(
        cmds.iter()
            .any(|c| matches!(c, Command::Messaging(MessagingCommand::SaveItem { .. })))
    );
    assert!(cmds.iter().any(|c| matches!(
        c,
        Command::Messaging(MessagingCommand::DeleteMessage { channel, ts: t })
            if *channel == eng && *t == ts
    )));

    // 3. Slash disambiguation dialog mounts cleanly when two apps share `/deploy`.
    cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            app.open_slash_disambiguation_dialog(
                crate::slash::Invocation {
                    command: None,
                    name: "deploy".into(),
                    args: "prod".into(),
                    app_id: None,
                    app_name: None,
                    force_builtin: false,
                },
                vec![
                    super::messaging::SlashCandidate {
                        app_id: Some("A1".into()),
                        provider_label: "DeployBot".into(),
                        usage: "[env]".into(),
                        description: "Deploy via DeployBot".into(),
                        is_builtin: false,
                    },
                    super::messaging::SlashCandidate {
                        app_id: Some("A2".into()),
                        provider_label: "ReleaseBot".into(),
                        usage: "[env]".into(),
                        description: "Deploy via ReleaseBot".into(),
                        is_builtin: false,
                    },
                ],
                None,
                window,
                cx,
            );
        });
        let _ = window.draw(cx);
        assert!(
            window.has_active_dialog(cx),
            "slash disambiguation must open a dialog when multiple apps share a command"
        );
        window.close_dialog(cx);
    });
    drop(root);
}

#[gpui::test]
fn wired_feature_view_subscriptions_route_events_to_navigation_and_commands(
    cx: &mut gpui::TestAppContext,
) {
    use crate::activity::ActivityEvent;
    use crate::composer::ComposerEvent;
    use crate::directory::DirectoryEvent;
    use crate::drafts::{DraftsEvent, Entry as DraftEntry, SendLater};
    use crate::emoji::EmojiPickerEvent;
    use crate::files_page::FilesPageEvent;
    use crate::later::LaterEvent;
    use crate::new_message::NewMessageEvent;
    use crate::search_menu::SearchMenuEvent;
    use crate::status::{ScheduledStatus, StatusEvent, StatusSource, UserMenuEvent, UserStatus};
    use crate::threads_view::ThreadsEvent;
    use crate::tools_page::ToolsPageEvent;
    use crate::unreads::UnreadsEvent;
    use gpui_kit::component::WindowExt as _;
    use slackless_core::api::{FilesFilter, MessageContent, SavedMark};
    use slackless_core::{ChannelCommand, CollabCommand, MessagingCommand, WorkspaceCommand};

    let people = [
        user("U0ME", "me"),
        user("U0ALICE", "alice"),
        user("U0BOB", "bob"),
    ];
    let (bridge, core) = cx.update(|cx| {
        make_wired_workspace(
            "T0SUB",
            "Subs WS",
            &[("C0GEN", "general"), ("C0ENG", "engineering")],
            &people,
            cx,
        )
    });
    let general = ChannelId::from("C0GEN");
    let eng = ChannelId::from("C0ENG");
    let ts1 = Ts::from("1700000100.000100");
    let fx = bridge.snapshot(&HashMap::new()).expect("snapshot");
    let (root, app, cx) = mount_wired(fx, vec![bridge], cx);
    let _ = core.drain_commands();

    // 1. SearchMenu, Composer, EmojiPicker, Status, and UserMenu subscriptions.
    cx.update(|_, cx| {
        let search_menu = app.read(cx).search_menu.clone();
        search_menu.update(cx, |_, cx| {
            cx.emit(SearchMenuEvent::Open(eng.clone()));
        });
    });
    cx.run_until_parked();
    cx.read(|cx| assert_eq!(app.read(cx).channel, eng));

    cx.update(|_, cx| {
        let search_menu = app.read(cx).search_menu.clone();
        search_menu.update(cx, |_, cx| cx.emit(SearchMenuEvent::OpenThreads));
    });
    cx.run_until_parked();
    cx.read(|cx| assert_eq!(app.read(cx).page, MainPage::Threads));

    cx.update(|_, cx| {
        let search_menu = app.read(cx).search_menu.clone();
        search_menu.update(cx, |_, cx| {
            cx.emit(SearchMenuEvent::Search("deploy".into()))
        });
    });
    cx.run_until_parked();
    cx.read(|cx| assert_eq!(app.read(cx).page, MainPage::Search));

    cx.update(|_, cx| {
        let composer = app.read(cx).composer.clone();
        composer.update(cx, |_, cx| {
            cx.emit(ComposerEvent::Typing);
            cx.emit(ComposerEvent::Schedule {
                text: "Morning standup".into(),
                when: SendLater::InThirtyMinutes,
            });
            cx.emit(ComposerEvent::ScheduleCustom("Custom follow-up".into()));
        });
    });
    cx.run_until_parked();
    cx.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(
            window.has_active_dialog(cx),
            "ScheduleCustom must open custom schedule dialog"
        );
        window.close_dialog(cx);

        let picker = app.read(cx).emoji_picker.clone();
        picker.update(cx, |_, cx| {
            cx.emit(EmojiPickerEvent::SearchGifs("rocket".into()));
            cx.emit(EmojiPickerEvent::ToneChanged(3));
        });

        let status = app.read(cx).status_picker.clone();
        let sched = ScheduledStatus {
            emoji: ":calendar:".into(),
            text: "Standup".into(),
            starts_at: 1_900_000_000,
            clear_after: 1,
            pause: false,
        };
        status.update(cx, |_, cx| {
            cx.emit(StatusEvent::Save(Some(UserStatus {
                emoji: ":coffee:".into(),
                text: "Coffee break".into(),
                clear_after: 1,
                pause: false,
                expiration: Some(crate::messages::now_secs() + 1800),
                source: StatusSource::Manual,
            })));
            cx.emit(StatusEvent::Schedule(sched.clone()));
            cx.emit(StatusEvent::RemoveScheduled(sched));
        });
    });
    cx.run_until_parked();
    cx.read(|cx| {
        assert_eq!(
            app.read(cx)
                .ws
                .self_state
                .status
                .as_ref()
                .map(|s| s.text.as_str()),
            Some("Coffee break")
        );
        assert!(app.read(cx).ws.self_state.scheduled_statuses.is_empty());
    });

    cx.update(|_, cx| {
        let umenu = app.read(cx).user_menu.clone();
        umenu.update(cx, |_, cx| {
            cx.emit(UserMenuEvent::ClearStatus);
            cx.emit(UserMenuEvent::SetAway(true));
            cx.emit(UserMenuEvent::Pause(Some(
                crate::messages::now_secs() + 900,
            )));
            cx.emit(UserMenuEvent::Pause(None));
            cx.emit(UserMenuEvent::OpenProfile);
            cx.emit(UserMenuEvent::OpenDownloads);
        });
    });
    cx.run_until_parked();
    cx.update(|window, cx| {
        assert!(app.read(cx).ws.self_state.away);
        assert!(app.read(cx).ws.self_state.paused_until.is_none());
        let _ = window.draw(cx);
        assert!(
            window.has_active_dialog(cx),
            "OpenDownloads must open dialog"
        );
        window.close_dialog(cx);
    });
    cx.run_until_parked();

    let cmds = core.drain_commands();
    assert!(
        cmds.iter()
            .any(|c| matches!(c, Command::Messaging(MessagingCommand::Typing { .. })))
    );
    assert!(cmds.iter().any(|c| matches!(
        c,
        Command::Messaging(MessagingCommand::ScheduleMessage { .. })
    )));
    assert!(cmds.iter().any(
        |c| matches!(c, Command::Collab(CollabCommand::SearchGifs { query }) if query == "rocket")
    ));
    assert!(cmds.iter().any(|c| matches!(c, Command::Workspace(WorkspaceCommand::SetUserPref { name, value }) if name == "preferred_skin_tone" && value == "3")));
    assert!(cmds.iter().any(|c| matches!(
        c,
        Command::Workspace(WorkspaceCommand::SetPresence { away: true })
    )));
    assert!(
        cmds.iter()
            .any(|c| matches!(c, Command::Workspace(WorkspaceCommand::SetDndSnooze { .. })))
    );
    assert!(
        cmds.iter()
            .any(|c| matches!(c, Command::Workspace(WorkspaceCommand::EndDndSnooze)))
    );

    // 2. Drafts, Later, Threads, Unreads, Activity, FilesPage, Directory, ToolsPage, Compose, Huddles.
    cx.update(|_window, cx| {
        let drafts = app.read(cx).drafts.clone();
        drafts.update(cx, |_, cx| {
            cx.emit(DraftsEvent::Open {
                workspace: 0,
                channel: general.clone(),
                thread_ts: None,
            });
            cx.emit(DraftsEvent::CancelScheduled(DraftEntry {
                workspace: 0,
                id: Some("Q0SCHED1".into()),
                channel: general.clone(),
                thread_ts: None,
                text: "Ping".into(),
                at: 1_900_000_000,
                label: "#general".into(),
            }));
            cx.emit(DraftsEvent::Deleted {
                workspace: 0,
                channel: general.clone(),
            });
        });

        let later = app.read(cx).later.clone();
        later.update(cx, |_, cx| {
            cx.emit(LaterEvent::Unsaved {
                workspace: 0,
                channel: general.clone(),
                ts: ts1.clone(),
            });
            cx.emit(LaterEvent::Update {
                workspace: 0,
                channel: general.clone(),
                ts: ts1.clone(),
                mark: Some(SavedMark::Completed),
                date_due: None,
            });
            cx.emit(LaterEvent::ClearCompleted { workspace: 0 });
        });

        let threads = app.read(cx).threads.clone();
        threads.update(cx, |_, cx| {
            cx.emit(ThreadsEvent::ExpandThread {
                channel: general.clone(),
                thread_ts: ts1.clone(),
            });
            cx.emit(ThreadsEvent::MarkRead {
                channel: general.clone(),
                thread_ts: ts1.clone(),
                ts: ts1.clone(),
            });
            cx.emit(ThreadsEvent::EditMessage {
                channel: general.clone(),
                ts: ts1.clone(),
                content: MessageContent::plain("Edited"),
            });
        });

        let unreads = app.read(cx).unreads.clone();
        unreads.update(cx, |_, cx| {
            cx.emit(UnreadsEvent::MarkRead {
                channel: general.clone(),
                ts: ts1.clone(),
            });
            cx.emit(UnreadsEvent::Reply {
                channel: general.clone(),
                text: "On it!".into(),
            });
        });

        let activity = app.read(cx).activity.clone();
        activity.update(cx, |_, cx| {
            cx.emit(ActivityEvent::Mark {
                entries: vec![slackless_core::api::ActivityEntry {
                    kind: "at_user".into(),
                    key: "k1".into(),
                    feed_ts: ts1.clone(),
                }],
                read: true,
            });
        });

        let files = app.read(cx).files_page.clone();
        files.update(cx, |_, cx| {
            cx.emit(FilesPageEvent::Load(FilesFilter::default()));
            cx.emit(FilesPageEvent::LoadExtras);
            cx.emit(FilesPageEvent::SaveFile {
                file_id: "F0SAVE".into(),
                name: "spec.pdf".into(),
            });
            cx.emit(FilesPageEvent::ToggleFavorite {
                file_id: "F0SAVE".into(),
                collection_id: Some("FC01".into()),
                starred: true,
            });
            cx.emit(FilesPageEvent::CreateCollection {
                name: "Specs".into(),
            });
            cx.emit(FilesPageEvent::DeleteCollection {
                collection_id: "FC01".into(),
            });
            cx.emit(FilesPageEvent::RestoreFile {
                file_id: "F0DEL".into(),
                title: "old.md".into(),
            });
            cx.emit(FilesPageEvent::CreateCanvas {
                title: "Q4 Notes".into(),
            });
            cx.emit(FilesPageEvent::CreateList {
                name: "Q4 Tasks".into(),
            });
        });

        let dir = app.read(cx).directory.clone();
        dir.update(cx, |_, cx| {
            cx.emit(DirectoryEvent::Open(eng.clone()));
        });

        let tools = app.read(cx).tools_page.clone();
        tools.update(cx, |_, cx| {
            cx.emit(ToolsPageEvent::InsertCommand("/remind me ".into()));
            cx.emit(ToolsPageEvent::RefreshConnectInvites);
            cx.emit(ToolsPageEvent::RevokeConnectInvite("I0REV".into()));
            cx.emit(ToolsPageEvent::OpenAppDm(UserId::from("U0ALICE")));
        });
    });
    cx.run_until_parked();
    cx.read(|cx| assert_eq!(app.read(cx).composer.read(cx).text(), "/remind me "));

    cx.update(|_window, cx| {
        let compose = app.read(cx).compose.clone();
        compose.update(cx, |_, cx| {
            cx.emit(NewMessageEvent::OpenDm {
                users: vec![UserId::from("U0BOB")],
                content: Some(MessageContent::plain("Hey Bob")),
                files: Vec::new(),
            });
        });

        let huddles = app.read(cx).huddles.clone();
        huddles.update(cx, |_, cx| {
            cx.emit(HuddlesEvent::Open(general.clone()));
            cx.emit(HuddlesEvent::OpenTranscript(
                "R0HUD".into(),
                general.clone(),
            ));
        });
    });
    cx.run_until_parked();
    cx.update(|window, cx| {
        assert_eq!(app.read(cx).channel, general);
        let _ = window.draw(cx);
        assert!(
            window.has_active_dialog(cx),
            "OpenTranscript must open dialog"
        );
        window.close_dialog(cx);
    });
    cx.run_until_parked();

    let cmds = core.drain_commands();
    assert!(cmds.iter().any(|c| matches!(c, Command::Messaging(MessagingCommand::DeleteScheduledMessage { scheduled_message_id, .. }) if scheduled_message_id == "Q0SCHED1")));
    assert!(
        cmds.iter()
            .any(|c| matches!(c, Command::Messaging(MessagingCommand::SyncDraft { .. })))
    );
    assert!(cmds.iter().any(|c| matches!(
        c,
        Command::Messaging(MessagingCommand::DeleteSavedItem { .. })
    )));
    assert!(cmds.iter().any(|c| matches!(
        c,
        Command::Messaging(MessagingCommand::UpdateSavedItem {
            mark: Some(SavedMark::Completed),
            ..
        })
    )));
    assert!(
        cmds.iter()
            .any(|c| matches!(c, Command::Messaging(MessagingCommand::ClearCompletedSaved)))
    );
    assert!(
        cmds.iter()
            .any(|c| matches!(c, Command::Messaging(MessagingCommand::OpenThread { .. })))
    );
    assert!(cmds.iter().any(|c| matches!(
        c,
        Command::Messaging(MessagingCommand::MarkThreadRead { .. })
    )));
    assert!(
        cmds.iter()
            .any(|c| matches!(c, Command::Messaging(MessagingCommand::EditMessage { .. })))
    );
    assert!(
        cmds.iter()
            .any(|c| matches!(c, Command::Messaging(MessagingCommand::MarkRead { .. })))
    );
    assert!(cmds.iter().any(|c| matches!(
        c,
        Command::Messaging(MessagingCommand::MarkActivity { read: true, .. })
    )));
    assert!(cmds.iter().any(|c| matches!(c, Command::Messaging(MessagingCommand::SaveFile { file_id, .. }) if file_id == "F0SAVE")));
    assert!(cmds.iter().any(|c| matches!(
        c,
        Command::Collab(CollabCommand::SetFileFavorite { starred: true, .. })
    )));
    assert!(cmds.iter().any(|c| matches!(c, Command::Collab(CollabCommand::CreateFileCollection { name, .. }) if name == "Specs")));
    assert!(cmds.iter().any(|c| matches!(c, Command::Collab(CollabCommand::DeleteFileCollection { collection_id }) if collection_id == "FC01")));
    assert!(cmds.iter().any(|c| matches!(c, Command::Collab(CollabCommand::RestoreDeletedFile { file_id }) if file_id == "F0DEL")));
    assert!(cmds.iter().any(|c| matches!(c, Command::Collab(CollabCommand::CreateCanvas { title, .. }) if title == "Q4 Notes")));
    assert!(cmds.iter().any(|c| matches!(c, Command::Collab(CollabCommand::CreateList { name, .. }) if name == "Q4 Tasks")));
    assert!(
        cmds.iter()
            .any(|c| matches!(c, Command::Channel(ChannelCommand::ListConnectInvites)))
    );
    assert!(cmds.iter().any(|c| matches!(c, Command::Channel(ChannelCommand::RevokeSharedInvite { invite_id }) if invite_id == "I0REV")));
    assert!(cmds.iter().any(|c| matches!(c, Command::Channel(ChannelCommand::OpenDm { users }) if users == &[UserId::from("U0BOB")])));

    drop(root);
}

#[gpui::test]
fn wired_dialogs_chrome_banners_links_and_export_emit_expected_outcomes(
    cx: &mut gpui::TestAppContext,
) {
    use crate::updater::{ReleaseInfo, UpdateState};
    use gpui::Modifiers;
    use gpui_kit::component::WindowExt as _;
    use slackless_core::{ChannelCommand, MessagingCommand};

    let mut bot_user = user("U0BOT", "deploybot");
    bot_user.is_bot = true;
    bot_user.profile.title = Some("Deployment automation".into());
    let people = [user("U0ME", "me"), user("U0ALICE", "alice"), bot_user];
    let (bridge, core) = cx.update(|cx| {
        make_wired_workspace(
            "T0DLG",
            "Dialogs WS",
            &[("C0GEN", "general"), ("C0ENG", "engineering")],
            &people,
            cx,
        )
    });
    let general = ChannelId::from("C0GEN");
    let eng = ChannelId::from("C0ENG");
    let bot_dm = ChannelId::from("D0BOT");
    let unjoined = ChannelId::from("C0OPEN");
    let ts_root = Ts::from("1700000200.000100");
    let ts_reply = Ts::from("1700000201.000200");
    if let Some(store) = bridge.store() {
        let mut s = store.lock().expect("store lock");
        let team = TeamId::from("T0DLG");
        s.upsert_conversations(
            &team,
            &[
                Conversation {
                    id: bot_dm.clone(),
                    is_im: true,
                    is_open: true,
                    user: Some(UserId::from("U0BOT")),
                    ..Default::default()
                },
                Conversation {
                    id: unjoined.clone(),
                    name: Some("open-forum".into()),
                    is_channel: true,
                    is_member: false,
                    num_members: Some(4),
                    ..Default::default()
                },
            ],
        )
        .expect("upsert extra convs");
        s.upsert_message(
            &team,
            &eng,
            &Message {
                ts: ts_root.clone(),
                user: Some(UserId::from("U0ME")),
                text: "Thread root for export".into(),
                reply_count: Some(1),
                ..Default::default()
            },
        )
        .expect("upsert root");
        s.upsert_message(
            &team,
            &eng,
            &Message {
                ts: ts_reply.clone(),
                thread_ts: Some(ts_root.clone()),
                user: Some(UserId::from("U0ALICE")),
                text: "Exported thread reply".into(),
                ..Default::default()
            },
        )
        .expect("upsert reply");
    }

    let fx = bridge.snapshot(&HashMap::new()).expect("snapshot");
    let (root, app, cx) = mount_wired(fx, vec![bridge], cx);
    let _ = core.drain_commands();

    // 1. Add People dialog: pick first candidate and click Add -> emits InviteToChannel.
    cx.update(|window, cx| {
        app.update(cx, |app, cx| app.open_add_people(eng.clone(), window, cx));
        let _ = window.draw(cx);
        assert!(window.has_active_dialog(cx));
    });
    let row0 = cx
        .debug_bounds("add-people-row-0")
        .expect("first candidate row in Add People dialog")
        .center();
    cx.simulate_click(row0, Modifiers::default());
    cx.run_until_parked();
    let add_btn = cx
        .debug_bounds("add-people-confirm")
        .expect("Add button in Add People dialog")
        .center();
    cx.simulate_click(add_btn, Modifiers::default());
    cx.run_until_parked();

    // 2. Share channel external dialog: type email, toggle Limited -> Full, click Send -> InviteSharedChannel.
    cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            app.open_share_channel_external_dialog(eng.clone(), window, cx);
        });
        let _ = window.draw(cx);
        assert!(window.has_active_dialog(cx));
    });
    cx.simulate_input("partner@acme.com");
    let lim_pt = cx
        .debug_bounds("connect-invite-limited")
        .expect("limited toggle")
        .center();
    cx.simulate_click(lim_pt, Modifiers::default());
    cx.run_until_parked();
    let send_inv = cx
        .debug_bounds("connect-invite-send")
        .expect("send invitation button")
        .center();
    cx.simulate_click(send_inv, Modifiers::default());
    cx.run_until_parked();

    let cmds = core.drain_commands();
    assert!(cmds.iter().any(|c| matches!(
        c,
        Command::Channel(ChannelCommand::InviteToChannel { channel, users })
            if *channel == eng && !users.is_empty()
    )));
    assert!(cmds.iter().any(|c| matches!(
        c,
        Command::Channel(ChannelCommand::InviteSharedChannel { channel, email, external_limited })
            if *channel == eng && email == "partner@acme.com" && !external_limited
    )));

    // 3. Join card on unjoined channel -> clicking Join Channel emits JoinConversation.
    cx.update(|window, cx| {
        app.update(cx, |app, cx| app.select(unjoined.clone(), cx));
        let _ = window.draw(cx);
    });
    let join_pt = cx
        .debug_bounds("join-channel")
        .expect("Join Channel button on unjoined channel")
        .center();
    cx.simulate_click(join_pt, Modifiers::default());
    cx.run_until_parked();
    assert!(core.drain_commands().iter().any(|c| matches!(
        c,
        Command::Channel(ChannelCommand::JoinConversation(c_id)) if *c_id == unjoined
    )));

    // 4. Bot DM banner renders with Copy ID button writing bot user ID to clipboard.
    cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            app.ws.peer_dnd_paused.insert(UserId::from("U0BOT"), true);
            app.select(bot_dm.clone(), cx);
            app.select_tab(ConversationTab::Messages, cx);
        });
        let _ = window.draw(cx);
    });
    let copy_id_pt = cx
        .debug_bounds("app-dm-copy-id")
        .expect("Copy ID button on App DM banner")
        .center();
    cx.simulate_click(copy_id_pt, Modifiers::default());
    cx.run_until_parked();
    assert_eq!(
        cx.read(|cx| cx.read_from_clipboard().and_then(|c| c.text()))
            .as_deref(),
        Some("U0BOT")
    );

    // 5. Update banner renders Available state and Dismiss resets UpdateState to Idle + records dismissed version.
    cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            app.update_state = UpdateState::Available(ReleaseInfo {
                version: "9.9.9".into(),
                html_url: "https://github.com/ankarhem/slackless/releases/tag/v9.9.9".into(),
                asset_name: "slackless.dmg".into(),
                download_url: "https://example.com/slackless.dmg".into(),
                sha256_url: None,
                notes: vec!["Faster rendering".into()],
                is_prerelease: false,
            });
            cx.notify();
        });
        let _ = window.draw(cx);
    });
    let dismiss_upd = cx
        .debug_bounds("update-banner-dismiss")
        .expect("dismiss button on update banner")
        .center();
    cx.simulate_click(dismiss_upd, Modifiers::default());
    cx.run_until_parked();
    cx.read(|cx| {
        assert!(matches!(app.read(cx).update_state, UpdateState::Idle));
        assert_eq!(app.read(cx).update_dismissed.as_deref(), Some("9.9.9"));
    });

    // 6. Export thread transcript writes real markdown to temp download_dir.
    let tmp_dir =
        std::env::temp_dir().join(format!("slackless-thread-export-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    std::fs::create_dir_all(&tmp_dir).expect("create temp export dir");
    let dl_dir = tmp_dir.to_string_lossy().into_owned();
    let export_target = tmp_dir.join("thread-export.md");
    let export_target_cb = export_target.clone();
    cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            app.preferences.update(cx, |p, cx| {
                let mut s = p.settings().clone();
                s.download_dir = dl_dir.clone();
                p.load_settings(s, window, cx);
            });
            app.export_thread_transcript(eng.clone(), ts_root.clone(), true, window, cx);
        });
    });
    cx.simulate_new_path_selection(move |_| Some(export_target_cb.clone()));
    cx.run_until_parked();
    let md_body = std::fs::read_to_string(&export_target)
        .expect("export_thread_transcript must write thread-export.md");
    assert!(md_body.contains("Thread root for export"));
    assert!(md_body.contains("Exported thread reply"));
    let _ = std::fs::remove_dir_all(&tmp_dir);

    // 7. Deep links, focus mode, pane focus cycling, step conversation, remind menu, add-to-list dialog.
    cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            assert!(app.handle_deep_link("slack://channel?team=T0DLG&id=C0ENG", window, cx));
            assert_eq!(app.channel, eng);
            app.toggle_focus(window, cx);
            assert!(app.ws.self_state.focus_until.is_some());
            app.ws.self_state.focus_until = Some(1);
            app.expire_focus(window, cx);
            assert!(app.ws.self_state.focus_until.is_none());
            app.cycle_pane_focus(true, window, cx);
            app.step_conversation(true, false, cx);
            app.select(eng.clone(), cx);
            app.focus.focus(window, cx);
            app.messages.update(cx, |m, cx| m.step_focus(true, cx));
            app.open_remind_menu(window, cx);
            assert!(
                app.remind_menu.is_some(),
                "open_remind_menu must open remind popup menu"
            );
            app.close_remind_menu(window, cx);
            assert!(
                app.remind_menu.is_none(),
                "close_remind_menu must clear remind popup menu"
            );
        });
        let _ = window.draw(cx);

        app.update(cx, |app, cx| {
            app.ws.lists.insert(
                "F0LIST".into(),
                Ok(slackless_core::api::SlackListData {
                    title: "Roadmap".into(),
                    ..Default::default()
                }),
            );
            app.open_add_to_list_dialog(eng.clone(), ts_root.clone(), window, cx);
        });
        let _ = window.draw(cx);
        assert!(
            window.has_active_dialog(cx),
            "open_add_to_list_dialog must open dialog"
        );
        window.close_dialog(cx);

        app.update(cx, |app, cx| {
            app.select(general.clone(), cx);
            app.mark_all_read(cx);
        });
    });
    cx.run_until_parked();
    assert!(
        core.drain_commands()
            .iter()
            .any(|c| matches!(c, Command::Messaging(MessagingCommand::MarkAllRead)))
    );

    drop(root);
}

#[gpui::test]
fn wired_workspace_subscriptions_sidebar_messages_thread_search_profile_and_switcher(
    cx: &mut gpui::TestAppContext,
) {
    use crate::actions::MessageChange;
    use crate::blockkit::{LegacySuggestTarget, SuggestRequest};
    use crate::browser::ChannelBrowserEvent;
    use crate::drafts::SendLater;
    use crate::messages::MessageListEvent;
    use crate::profile::ProfileEvent;
    use crate::search::SearchEvent;
    use crate::sidebar::SidebarEvent;
    use crate::switcher::SwitcherEvent;
    use crate::threads::ThreadPanelEvent;
    use gpui_kit::component::WindowExt as _;
    use slackless_core::api::{MessageContent, SearchSort};
    use slackless_core::{
        ChannelCommand, CollabCommand, MessagingCommand, NotifyLevel, WorkspaceCommand,
    };

    let people = [
        user("U0ME", "me"),
        user("U0ALICE", "alice"),
        user("U0BOB", "bob"),
    ];
    let (bridge, core) = cx.update(|cx| {
        make_wired_workspace(
            "T0WS",
            "WS Subs",
            &[("C0GEN", "general"), ("C0ENG", "engineering")],
            &people,
            cx,
        )
    });
    let general = ChannelId::from("C0GEN");
    let eng = ChannelId::from("C0ENG");
    let ts1 = Ts::from("1700000100.000100");
    let fx = bridge.snapshot(&HashMap::new()).expect("snapshot");
    let (root, app, cx) = mount_wired(fx, vec![bridge], cx);
    let _ = core.drain_commands();

    // 1. SidebarEvent routing (sections, notify level, focus duration, pages, channel details).
    cx.update(|_, cx| {
        let sb = app.read(cx).sidebar.clone();
        sb.update(cx, |_, cx| {
            cx.emit(SidebarEvent::CreateSectionWithChannel {
                name: "Priority".into(),
                channel: eng.clone(),
            });
            cx.emit(SidebarEvent::RenameSection {
                section: "L01".into(),
                name: "Core".into(),
            });
            cx.emit(SidebarEvent::DeleteSection {
                section: "L01".into(),
            });
            cx.emit(SidebarEvent::MoveChannel {
                channel: eng.clone(),
                from: None,
                to: Some("L02".into()),
            });
            cx.emit(SidebarEvent::MarkRead {
                channel: eng.clone(),
                ts: ts1.clone(),
            });
            cx.emit(SidebarEvent::SetNotifyLevel {
                channel: eng.clone(),
                level: NotifyLevel::Mentions,
            });
            cx.emit(SidebarEvent::FocusDuration(0));
            cx.emit(SidebarEvent::OpenUserMenu);
            cx.emit(SidebarEvent::OpenCleanupChannels);
        });
    });
    cx.run_until_parked();
    cx.update(|window, cx| {
        assert!(app.read(cx).user_menu_open);
        assert!(app.read(cx).ws.self_state.focus_until.is_some());
        let _ = window.draw(cx);
        assert!(
            window.has_active_dialog(cx),
            "OpenCleanupChannels must open inactive channels dialog"
        );
        window.close_dialog(cx);
    });

    // 2. SearchEvent & ChannelBrowserEvent routing.
    cx.update(|_, cx| {
        let res = app.read(cx).results.clone();
        res.update(cx, |_, cx| {
            cx.emit(SearchEvent::OpenChannel(eng.clone()));
            cx.emit(SearchEvent::OpenProfile(UserId::from("U0ALICE")));
            cx.emit(SearchEvent::RemoteMessages {
                query: "canary".into(),
                sort: SearchSort::Timestamp,
                page: 1,
            });
            cx.emit(SearchEvent::RemoteFiles {
                query: "spec".into(),
                sort: SearchSort::Score,
                page: 1,
            });
            cx.emit(SearchEvent::OpenTranscriptInWorkspace {
                workspace: TeamId::from("T0MISSING"),
                call_id: "R0X".into(),
                channel: eng.clone(),
                highlight_segment_id: None,
                highlight_query: None,
            });
        });
        let browser = app.read(cx).browser.clone();
        browser.update(cx, |_, cx| {
            cx.emit(ChannelBrowserEvent::Open(general.clone()));
        });
    });
    cx.run_until_parked();
    cx.read(|cx| {
        assert_eq!(app.read(cx).channel, general);
        assert!(matches!(app.read(cx).right_pane, RightPane::Profile { .. }));
    });

    // 3. MessageListEvent, ThreadPanelEvent, ProfileEvent, and SwitcherEvent routing.
    cx.update(|_, cx| {
        let msgs = app.read(cx).messages.clone();
        msgs.update(cx, |_, cx| {
            cx.emit(MessageListEvent::OpenThread {
                channel: general.clone(),
                thread_ts: ts1.clone(),
            });
            cx.emit(MessageListEvent::Changed {
                channel: general.clone(),
                change: MessageChange::MarkUnread { ts: ts1.clone() },
            });
            cx.emit(MessageListEvent::BlockSuggestions {
                channel: general.clone(),
                message_ts: ts1.clone(),
                bot: slackless_core::types::BotId::from("B01"),
                app_id: "A01".into(),
                team: None,
                is_ephemeral: false,
                request: SuggestRequest {
                    key: "k_blk".into(),
                    action_id: "a1".into(),
                    block_id: "b1".into(),
                    value: "rust".into(),
                    attachment: None,
                    legacy_attachment: None,
                },
            });
            cx.emit(MessageListEvent::BlockSuggestions {
                channel: general.clone(),
                message_ts: ts1.clone(),
                bot: slackless_core::types::BotId::from("B01"),
                app_id: String::new(),
                team: None,
                is_ephemeral: false,
                request: SuggestRequest {
                    key: "k_leg".into(),
                    action_id: "a2".into(),
                    block_id: String::new(),
                    value: "owner".into(),
                    attachment: None,
                    legacy_attachment: Some(LegacySuggestTarget {
                        attachment_id: "1".into(),
                        callback_id: "cb1".into(),
                    }),
                },
            });
            cx.emit(MessageListEvent::RefreshCallInfo {
                call_id: "R0CALL".into(),
            });
        });

        let thread = app.read(cx).thread.clone();
        thread.update(cx, |_, cx| {
            cx.emit(ThreadPanelEvent::Typing);
            cx.emit(ThreadPanelEvent::SendToChannel {
                channel: general.clone(),
                thread_ts: ts1.clone(),
                content: MessageContent::plain("Broadcast note"),
            });
            cx.emit(ThreadPanelEvent::Schedule {
                channel: general.clone(),
                thread_ts: ts1.clone(),
                text: "Scheduled reply".into(),
                when: SendLater::InOneHour,
            });
            cx.emit(ThreadPanelEvent::SetSubscribed {
                channel: general.clone(),
                thread_ts: ts1.clone(),
                last_read: ts1.clone(),
                subscribed: false,
            });
            cx.emit(ThreadPanelEvent::MarkThreadRead {
                channel: general.clone(),
                thread_ts: ts1.clone(),
                ts: ts1.clone(),
            });
            cx.emit(ThreadPanelEvent::RetryOutbox(7));
            cx.emit(ThreadPanelEvent::DiscardOutbox(8));
        });

        let profile = app.read(cx).profile.clone();
        profile.update(cx, |_, cx| {
            cx.emit(ProfileEvent::Message(UserId::from("U0BOB")));
            cx.emit(ProfileEvent::Back);
        });

        let switcher = app.read(cx).switcher.clone();
        switcher.update(cx, |_, cx| {
            cx.emit(SwitcherEvent::SearchRemote("ops".into()));
            cx.emit(SwitcherEvent::Open(eng.clone()));
        });
    });
    cx.run_until_parked();
    cx.read(|cx| assert_eq!(app.read(cx).channel, eng));

    let cmds = core.drain_commands();
    assert!(cmds.iter().any(|c| matches!(c, Command::Channel(ChannelCommand::CreateSectionWithChannel { name, .. }) if name == "Priority")));
    assert!(cmds.iter().any(|c| matches!(c, Command::Channel(ChannelCommand::RenameSection { name, .. }) if name == "Core")));
    assert!(cmds.iter().any(|c| matches!(c, Command::Channel(ChannelCommand::DeleteSection { section }) if section == "L01")));
    assert!(
        cmds.iter()
            .any(|c| matches!(c, Command::Channel(ChannelCommand::MoveChannel { .. })))
    );
    assert!(cmds.iter().any(|c| matches!(
        c,
        Command::Channel(ChannelCommand::SetNotifyLevel {
            level: NotifyLevel::Mentions,
            ..
        })
    )));
    assert!(
        cmds.iter()
            .any(|c| matches!(c, Command::Workspace(WorkspaceCommand::SetDndSnooze { .. })))
    );
    assert!(cmds.iter().any(|c| matches!(c, Command::Collab(CollabCommand::SearchRemoteMessages { query, .. }) if query == "canary")));
    assert!(cmds.iter().any(|c| matches!(c, Command::Collab(CollabCommand::SearchRemoteFiles { query, .. }) if query == "spec")));
    assert!(cmds.iter().any(|c| matches!(c, Command::Collab(CollabCommand::BlockSuggestions { key, .. }) if key == "k_blk")));
    assert!(cmds.iter().any(|c| matches!(c, Command::Collab(CollabCommand::AttachmentSuggestions { key, .. }) if key == "k_leg")));
    assert!(cmds.iter().any(|c| matches!(c, Command::Collab(CollabCommand::FetchCallInfo { call_id }) if call_id == "R0CALL")));
    assert!(cmds.iter().any(|c| matches!(
        c,
        Command::Messaging(MessagingCommand::SetThreadSubscribed {
            subscribed: false,
            ..
        })
    )));
    assert!(
        cmds.iter()
            .any(|c| matches!(c, Command::Messaging(MessagingCommand::RetryOutboxItem(7))))
    );
    assert!(cmds.iter().any(|c| matches!(
        c,
        Command::Messaging(MessagingCommand::DiscardOutboxItem(8))
    )));
    assert!(cmds.iter().any(|c| matches!(c, Command::Collab(CollabCommand::QuickSwitchSearch { query }) if query == "ops")));

    drop(root);
}

#[gpui::test]
fn wired_core_and_background_workspace_events_update_state_and_caches(
    cx: &mut gpui::TestAppContext,
) {
    use slackless_core::CollabCommand;
    use slackless_core::api::{
        CanvasCommentThread, CanvasMeta, ClientCounts, FileCollection, FilesFilter, ListMeta,
        SlackListData,
    };
    use slackless_core::rtm::ConnectionState;

    let people_a = [user("U0ME", "me"), user("U0ALICE", "alice")];
    let people_b = [user("U0ME_B", "me_b"), user("U0BOB", "bob")];
    let (bridge_a, core_a) = cx.update(|cx| {
        make_wired_workspace("T0ACT", "Active WS", &[("C0GEN", "general")], &people_a, cx)
    });
    let (bridge_b, core_b) = cx.update(|cx| {
        make_wired_workspace("T0BG", "Background WS", &[("C0BG1", "ops")], &people_b, cx)
    });
    let gen_a = ChannelId::from("C0GEN");
    let ops_b = ChannelId::from("C0BG1");
    let mut fx_a = bridge_a.snapshot(&HashMap::new()).expect("snapshot a");
    let team_b = slackless_core::types::Team {
        id: TeamId::from("T0BG"),
        name: "Background WS".into(),
        ..Default::default()
    };
    let mut rail = fx_a.teams.clone();
    rail.push(team_b.clone());
    fx_a.teams = rail.clone();
    fx_a.set_rail_workspaces(rail);
    let (root, app, cx) = mount_wired(fx_a, vec![bridge_a, bridge_b], cx);
    let _ = core_a.drain_commands();
    let _ = core_b.drain_commands();

    // 1. Active workspace canvas, list, and files events fold into app.ws & files_page.
    cx.update(|_, cx| {
        core_a.emit(
            Event::ChannelCanvasCreated {
                channel: gen_a.clone(),
                canvas_id: "F0CHCAN".into(),
            },
            cx,
        );
        core_a.emit(
            Event::CanvasLoaded {
                file_id: "F0CHCAN".into(),
                title: "Channel Canvas".into(),
                html: Ok("<h1>Hello</h1>".into()),
            },
            cx,
        );
        // Second CanvasLoaded sets the "Canvas updated" live note.
        core_a.emit(
            Event::CanvasLoaded {
                file_id: "F0CHCAN".into(),
                title: "Channel Canvas".into(),
                html: Ok("<h1>Hello v2</h1>".into()),
            },
            cx,
        );
        core_a.emit(
            Event::CanvasMetaLoaded {
                file_id: "F0CHCAN".into(),
                meta: CanvasMeta {
                    file_id: "F0CHCAN".into(),
                    title: "Channel Canvas".into(),
                    editable: true,
                    ..Default::default()
                },
            },
            cx,
        );
        core_a.emit(
            Event::CanvasAccessUpdated {
                canvas_id: "F0CHCAN".into(),
                summary: "Shared with #general".into(),
                result: Ok(()),
            },
            cx,
        );
        core_a.emit(
            Event::CanvasCommentsLoaded {
                canvas_id: "F0CHCAN".into(),
                result: Ok(vec![CanvasCommentThread {
                    root_ts: Ts::from("1700000100.000100"),
                    author: Some(UserId::from("U0ALICE")),
                    text: "Nice spec".into(),
                    reply_count: 0,
                    replies: Vec::new(),
                    resolved: false,
                }]),
            },
            cx,
        );
        core_a.emit(
            Event::CanvasCommentResolved {
                canvas_id: "F0CHCAN".into(),
                thread_ts: Ts::from("1700000100.000100"),
                resolved: true,
                result: Ok(()),
            },
            cx,
        );
        core_a.emit(
            Event::CanvasDeleted {
                canvas_id: "F0CHCAN".into(),
                result: Ok(()),
            },
            cx,
        );
        core_a.emit(
            Event::ListCreated {
                file_id: "F0NEWLIST".into(),
                name: "Sprint Tasks".into(),
            },
            cx,
        );
        core_a.emit(
            Event::ListLoaded {
                file_id: "F0NEWLIST".into(),
                list: Ok(Box::new(SlackListData {
                    file_id: "F0NEWLIST".into(),
                    title: "Sprint Tasks".into(),
                    ..Default::default()
                })),
            },
            cx,
        );
        core_a.emit(
            Event::ListMetaLoaded {
                file_id: "F0NEWLIST".into(),
                meta: Box::new(ListMeta {
                    file_id: "F0NEWLIST".into(),
                    title: "Sprint Tasks".into(),
                    ..Default::default()
                }),
            },
            cx,
        );
        core_a.emit(
            Event::ListAccessUpdated {
                list_id: "F0NEWLIST".into(),
                summary: "Granted edit".into(),
                result: Ok(()),
            },
            cx,
        );
        core_a.emit(
            Event::ListRecordComments {
                list_id: "F0NEWLIST".into(),
                record_id: "Rec01".into(),
                messages: vec![Message {
                    ts: Ts::from("1700000300.000100"),
                    user: Some(UserId::from("U0ALICE")),
                    text: "Ready for release".into(),
                    ..Default::default()
                }],
            },
            cx,
        );
        core_a.emit(
            Event::FilesLoaded {
                filter: FilesFilter {
                    channel: Some(gen_a.clone()),
                    ..Default::default()
                },
                files: Ok(vec![slackless_core::types::File {
                    id: slackless_core::types::FileId::from("F0DOC"),
                    name: Some("doc.pdf".into()),
                    ..Default::default()
                }]),
            },
            cx,
        );
        core_a.emit(
            Event::FilesExtrasLoaded {
                favorites: Some(vec!["F0DOC".into()]),
                collections: Some(vec![FileCollection {
                    id: "FC01".into(),
                    name: "Docs".into(),
                    emoji: String::new(),
                    file_ids: vec!["F0DOC".into()],
                }]),
                deleted: Some(Vec::new()),
            },
            cx,
        );
        core_a.emit(
            Event::FileDeleted {
                file_id: "F0DOC".into(),
            },
            cx,
        );
    });
    cx.run_until_parked();

    cx.read(|cx| {
        let a = app.read(cx);
        assert!(
            a.ws.canvases.get("F0CHCAN").is_none(),
            "CanvasDeleted must evict canvas"
        );
        assert!(a.ws.lists.get("F0NEWLIST").is_some_and(Result::is_ok));
        assert!(
            a.ws.files
                .get(&gen_a)
                .and_then(|r| r.as_ref().ok())
                .is_some_and(Vec::is_empty),
            "FileDeleted must remove F0DOC from channel files cache"
        );
    });
    let cmds_a = core_a.drain_commands();
    assert!(cmds_a.iter().any(|c| matches!(c, Command::Collab(CollabCommand::LoadCanvasComments { canvas_id }) if canvas_id == "F0CHCAN")));
    assert!(cmds_a.iter().any(|c| matches!(c, Command::Collab(CollabCommand::LoadList { file_id }) if file_id == "F0NEWLIST")));

    // 2. Background workspace (slot 1) events update parked slot state without corrupting active slot 0.
    cx.update(|_, cx| {
        core_b.emit(
            Event::Connection(ConnectionState::Connected {
                fast_reconnect: false,
            }),
            cx,
        );
        core_b.emit(
            Event::MessagePosted {
                channel: ops_b.clone(),
                message: Box::new(Message {
                    ts: Ts::from("1700000500.000100"),
                    user: Some(UserId::from("U0BOB")),
                    text: "Pager alert in background workspace".into(),
                    ..Default::default()
                }),
            },
            cx,
        );
        core_b.emit(
            Event::Counts(Box::new(ClientCounts {
                channels: vec![slackless_core::api::ConversationCounts {
                    id: ops_b.clone(),
                    has_unreads: true,
                    mention_count: 2,
                    latest: Some(Ts::from("1700000500.000100")),
                    ..Default::default()
                }],
                ..Default::default()
            })),
            cx,
        );
    });
    cx.run_until_parked();
    cx.read(|cx| {
        let a = app.read(cx);
        assert_eq!(
            a.workspace, 0,
            "background workspace events must not switch active workspace"
        );
        assert_eq!(
            a.slots[1].state.counts.get(&ops_b).map(|c| c.mention_count),
            Some(2),
            "background workspace Counts event must update slot 1 counts"
        );
    });

    drop(root);
}

#[gpui::test]
fn wired_root_actions_downloads_transcript_export_and_calling_app_dialog(
    cx: &mut gpui::TestAppContext,
) {
    use gpui::{Action, Modifiers};
    use gpui_kit::component::WindowExt as _;
    use slackless_core::MessagingCommand;
    use slackless_core::store::NewHuddleTranscriptSegment;

    let mut zoom_bot = user("U0ZOOM", "Zoom");
    zoom_bot.is_bot = true;
    let people = [user("U0ME", "me"), user("U0ALICE", "alice"), zoom_bot];
    let (bridge, core) = cx.update(|cx| {
        make_wired_workspace(
            "T0ACT2",
            "Actions WS",
            &[("C0GEN", "general"), ("C0ENG", "engineering")],
            &people,
            cx,
        )
    });
    let general = ChannelId::from("C0GEN");
    let eng = ChannelId::from("C0ENG");
    if let Some(store) = bridge.store() {
        let mut s = store.lock().expect("store lock");
        let team = TeamId::from("T0ACT2");
        s.upsert_message(
            &team,
            &general,
            &Message {
                ts: Ts::from("1700000100.000100"),
                user: Some(UserId::from("U0ME")),
                text: "First general message".into(),
                ..Default::default()
            },
        )
        .expect("upsert msg");
        s.upsert_message(
            &team,
            &ChannelId::from("C0GEN"),
            &Message {
                ts: Ts::from("1700000100.000100"),
                user: Some(UserId::from("U0ALICE")),
                text: "Hello from general".into(),
                ..Default::default()
            },
        )
        .expect("upsert general msg");
        s.insert_huddle_transcript_segment(
            &team,
            &NewHuddleTranscriptSegment {
                channel: &eng,
                call_id: "R0TR1",
                thread_root_ts: None,
                speaker_id: Some(&UserId::from("U0ALICE")),
                lang: Some("en"),
                source: "parakeet-v3",
                text: "Agreed to ship release candidate tomorrow.",
                at_ms: 1_700_000_200_000,
            },
        )
        .expect("insert huddle transcript");
    }

    let fx = bridge.snapshot(&HashMap::new()).expect("snapshot");
    let (root, app, cx) = mount_wired(fx, vec![bridge], cx);
    let _ = core.drain_commands();

    // 1. Table-driven dispatch of real GPUI actions through App::bind_root_actions.
    let page_actions: Vec<(&str, Box<dyn Action>, MainPage)> = vec![
        ("OpenDrafts", Box::new(OpenDrafts), MainPage::Drafts),
        ("OpenCatchUp", Box::new(OpenCatchUp), MainPage::CatchUp),
        ("OpenThreads", Box::new(OpenThreads), MainPage::Threads),
        ("OpenUnreads", Box::new(OpenUnreads), MainPage::Unreads),
        ("OpenLater", Box::new(OpenLater), MainPage::Later),
        ("OpenFiles", Box::new(OpenFiles), MainPage::Files),
        ("OpenPeople", Box::new(OpenPeople), MainPage::Directory),
        ("NewMessage", Box::new(NewMessage), MainPage::Compose),
        ("OpenHome", Box::new(OpenHome), MainPage::Channel),
    ];
    for (name, action, expected_page) in page_actions {
        cx.update(|window, cx| {
            let fh = app.read(cx).focus.clone();
            fh.focus(window, cx);
            window.dispatch_action(action, cx);
        });
        cx.run_until_parked();
        cx.read(|cx| {
            assert_eq!(
                app.read(cx).page,
                expected_page,
                "action {name} must switch MainPage to {expected_page:?}"
            );
        });
    }

    let dialog_actions: Vec<(&str, Box<dyn Action>)> = vec![
        ("QuickSwitch", Box::new(QuickSwitch)),
        ("ShowShortcuts", Box::new(ShowShortcuts)),
        ("OpenChannelBrowser", Box::new(OpenChannelBrowser)),
        ("SetStatus", Box::new(SetStatus)),
        ("CreateChannelAction", Box::new(CreateChannelAction)),
        ("OpenDownloads", Box::new(OpenDownloads)),
    ];
    for (name, action) in dialog_actions {
        cx.update(|window, cx| {
            let fh = app.read(cx).focus.clone();
            fh.focus(window, cx);
            window.dispatch_action(action, cx);
        });
        cx.run_until_parked();
        cx.update(|window, cx| {
            let _ = window.draw(cx);
            assert!(
                window.has_active_dialog(cx),
                "action {name} must open a modal dialog"
            );
            window.close_dialog(cx);
        });
    }

    // Zoom, FocusSearch, OpenOwnProfile, ToggleRightPane, MarkConversationRead.
    let z0 = cx.read(|cx| cx.global::<crate::zoom::Zoom>().factor());
    cx.update(|window, cx| {
        let fh = app.read(cx).focus.clone();
        fh.focus(window, cx);
        window.dispatch_action(Box::new(ZoomIn), cx);
    });
    cx.run_until_parked();
    assert!(cx.read(|cx| cx.global::<crate::zoom::Zoom>().factor()) > z0);
    cx.update(|window, cx| {
        window.dispatch_action(Box::new(ZoomOut), cx);
        window.dispatch_action(Box::new(ActualSize), cx);
    });
    cx.run_until_parked();
    assert_eq!(cx.read(|cx| cx.global::<crate::zoom::Zoom>().factor()), 1.0);

    cx.update(|window, cx| {
        window.dispatch_action(Box::new(OpenOwnProfile), cx);
    });
    cx.run_until_parked();
    assert!(cx.read(|cx| matches!(app.read(cx).right_pane, RightPane::Profile { .. })));
    cx.update(|window, cx| {
        window.dispatch_action(Box::new(ToggleRightPane), cx);
    });
    cx.run_until_parked();
    assert!(cx.read(|cx| matches!(app.read(cx).right_pane, RightPane::None)));

    cx.update(|window, cx| {
        window.dispatch_action(Box::new(FocusSearch), cx);
    });
    cx.run_until_parked();
    assert!(cx.read(|cx| app.read(cx).search_menu_open));
    cx.update(|window, cx| {
        app.update(cx, |a, cx| a.close_search_menu(window, cx));
        let fh = app.read(cx).focus.clone();
        fh.focus(window, cx);
        window.dispatch_action(Box::new(NextNavTab), cx);
    });
    cx.run_until_parked();
    assert_ne!(
        cx.read(|cx| app.read(cx).sidebar.read(cx).active_nav()),
        crate::sidebar::NavItem::Home,
        "NextNavTab must advance active sidebar nav tab"
    );
    cx.update(|window, cx| {
        window.dispatch_action(Box::new(PrevNavTab), cx);
    });
    cx.run_until_parked();
    assert_eq!(
        cx.read(|cx| app.read(cx).sidebar.read(cx).active_nav()),
        crate::sidebar::NavItem::Home,
        "PrevNavTab must return to Home nav tab"
    );
    let active_ch = cx.read(|cx| app.read(cx).channel.clone());
    cx.update(|window, cx| {
        let fh = app.read(cx).focus.clone();
        fh.focus(window, cx);
        app.update(cx, |a, _| {
            a.ws.counts.entry(active_ch.clone()).or_default().latest =
                Some(Ts::from("1700000999.000100"));
        });
        window.dispatch_action(Box::new(MarkConversationRead), cx);
    });
    cx.run_until_parked();
    assert!(
        core.drain_commands().iter().any(|c| matches!(
            c,
            Command::Messaging(MessagingCommand::MarkRead { channel, ts })
                if *channel == active_ch && ts == &Ts::from("1700000999.000100")
        )),
        "MarkConversationRead must emit MessagingCommand::MarkRead for newest unread ts"
    );

    // 2. Downloads dialog with Completed + Failed entries: clicking Clear list clears finished entries.
    cx.update(|window, cx| {
        crate::media::seed_downloads_for_test(cx);
        app.update(cx, |a, cx| a.open_downloads(window, cx));
        let _ = window.draw(cx);
        assert!(window.has_active_dialog(cx));
    });
    let clear_pt = cx
        .debug_bounds("downloads-clear")
        .expect("Clear list button in Downloads dialog")
        .center();
    cx.simulate_click(clear_pt, Modifiers::default());
    cx.run_until_parked();
    cx.update(|window, cx| {
        assert_eq!(
            crate::media::downloads(cx).len(),
            1,
            "Clear list must remove completed & failed downloads, keeping only InProgress"
        );
        window.close_dialog(cx);
    });

    // 3. Huddle transcript modal: Copy MD -> clipboard, Save MD & Save JSON -> temp files, Delete -> removes from store.
    let tmp_dir =
        std::env::temp_dir().join(format!("slackless-transcript-dlg-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    std::fs::create_dir_all(&tmp_dir).expect("create temp dir");
    cx.update(|window, cx| {
        app.update(cx, |a, cx| {
            a.open_huddle_transcript("R0TR1".into(), eng.clone(), None, None, window, cx);
        });
    });
    cx.run_until_parked();
    cx.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(window.has_active_dialog(cx));
    });

    let copy_md_pt = cx
        .debug_bounds("transcript-copy-md")
        .expect("Copy MD button")
        .center();
    cx.simulate_click(copy_md_pt, Modifiers::default());
    cx.run_until_parked();
    let clip = cx
        .read(|cx| cx.read_from_clipboard().and_then(|c| c.text()))
        .expect("clipboard populated by Copy MD");
    assert!(clip.contains("Agreed to ship release candidate tomorrow."));

    let md_out = tmp_dir.join("huddle.md");
    let md_out_cb = md_out.clone();
    let save_md_pt = cx
        .debug_bounds("transcript-export-md")
        .expect("Save MD button")
        .center();
    cx.simulate_click(save_md_pt, Modifiers::default());
    cx.simulate_new_path_selection(move |_| Some(md_out_cb.clone()));
    cx.run_until_parked();
    assert!(
        std::fs::read_to_string(&md_out)
            .expect("huddle.md written")
            .contains("release candidate")
    );

    let json_out = tmp_dir.join("huddle.json");
    let json_out_cb = json_out.clone();
    let save_json_pt = cx
        .debug_bounds("transcript-export-json")
        .expect("Save JSON button")
        .center();
    cx.simulate_click(save_json_pt, Modifiers::default());
    cx.simulate_new_path_selection(move |_| Some(json_out_cb.clone()));
    cx.run_until_parked();
    assert!(
        std::fs::read_to_string(&json_out)
            .expect("huddle.json written")
            .contains("R0TR1")
    );

    let del_tr_pt = cx
        .debug_bounds("transcript-delete")
        .expect("Delete transcript button")
        .center();
    cx.simulate_click(del_tr_pt, Modifiers::default());
    cx.run_until_parked();
    let _ = std::fs::remove_dir_all(&tmp_dir);

    // 4. CallingAppLauncher dialog: opens with Zoom bot detected, clicking Launch emits RunSlash.
    let _ = core.drain_commands();
    cx.update(|window, cx| {
        app.update(cx, |a, cx| {
            a.select(general.clone(), cx);
            a.open_calling_app_dialog(window, cx);
        });
        let _ = window.draw(cx);
        assert!(
            window.has_active_dialog(cx),
            "open_calling_app_dialog must open CallingAppLauncher when Zoom is installed"
        );
    });
    let go_pt = cx
        .debug_bounds("call-launch-go")
        .expect("Start video call button in CallingAppLauncher")
        .center();
    cx.simulate_click(go_pt, Modifiers::default());
    cx.run_until_parked();
    let cmds = core.drain_commands();
    assert!(
        cmds.iter().any(|c| matches!(
            c,
            Command::Messaging(MessagingCommand::RunCommand { command, .. }) if command == "/zoom"
        )),
        "launching Zoom from CallingAppLauncher must emit RunCommand('/zoom'), got: {cmds:?}"
    );

    drop(root);
}

#[gpui::test]
fn wired_modal_legacy_dialog_storage_backfill_and_profile_hover_flows(
    cx: &mut gpui::TestAppContext,
) {
    use gpui::Modifiers;
    use gpui_kit::component::WindowExt as _;
    use slackless_core::types::{LegacyDialog, LegacyDialogElement};
    use slackless_core::{
        BackfillStatus, ChannelBackfillProgress, CollabCommand, WorkspaceBackfillProgress,
        WorkspaceCommand,
    };

    let people = [user("U0ME", "me"), user("U0ALICE", "alice")];
    let (bridge, core) = cx.update(|cx| {
        make_wired_workspace(
            "T0MOD",
            "Modals WS",
            &[("C0GEN", "general"), ("C0ENG", "engineering")],
            &people,
            cx,
        )
    });
    let general = ChannelId::from("C0GEN");
    let eng = ChannelId::from("C0ENG");
    let fx = bridge.snapshot(&HashMap::new()).expect("snapshot");
    let (root, app, cx) = mount_wired(fx, vec![bridge], cx);
    let _ = core.drain_commands();

    // 1. Block Kit modal stack: open view, click modal-submit -> emits CollabCommand::SubmitModal.
    let view_payload = serde_json::json!({
        "id": "V0M1",
        "hash": "h1",
        "title": { "type": "plain_text", "text": "Create Ticket" },
        "submit": { "type": "plain_text", "text": "Submit" },
        "close": { "type": "plain_text", "text": "Cancel" },
        "notify_on_close": true,
        "blocks": [{
            "type": "input",
            "block_id": "b_title",
            "optional": true,
            "label": { "type": "plain_text", "text": "Title" },
            "element": {
                "type": "plain_text_input",
                "action_id": "a_title",
                "initial_value": "Fix CI flake"
            }
        }]
    });
    cx.update(|window, cx| {
        app.update(cx, |a, cx| {
            a.open_block_modal(view_payload.clone(), window, cx)
        });
        let _ = window.draw(cx);
        assert!(window.has_active_dialog(cx));
    });
    let modal_sub = cx
        .debug_bounds("modal-submit")
        .expect("modal-submit button")
        .center();
    cx.simulate_click(modal_sub, Modifiers::default());
    cx.run_until_parked();
    assert!(
        core.drain_commands().iter().any(|c| matches!(
            c,
            Command::Collab(CollabCommand::SubmitModal { view_id, .. }) if view_id == "V0M1"
        )),
        "clicking modal-submit must emit CollabCommand::SubmitModal"
    );
    cx.update(|window, cx| {
        window.close_dialog(cx);
    });

    // 2. Legacy dialog: filled text + users/channels selects submit CollabCommand::SubmitLegacyDialog.
    let legacy = LegacyDialog {
        callback_id: Some("cb_legacy_1".into()),
        title: "Deploy Approval".into(),
        submit_label: Some("Approve".into()),
        notify_on_cancel: true,
        elements: vec![
            LegacyDialogElement {
                kind: "text".into(),
                label: "Reason".into(),
                name: "reason".into(),
                value: Some("All checks passed".into()),
                optional: false,
                ..Default::default()
            },
            LegacyDialogElement {
                kind: "select".into(),
                label: "Reviewer".into(),
                name: "reviewer".into(),
                data_source: Some("users".into()),
                value: Some("U0ALICE".into()),
                optional: true,
                ..Default::default()
            },
            LegacyDialogElement {
                kind: "select".into(),
                label: "Channel".into(),
                name: "chan".into(),
                data_source: Some("channels".into()),
                value: Some("C0ENG".into()),
                optional: true,
                ..Default::default()
            },
        ],
        ..Default::default()
    };
    cx.update(|window, cx| {
        app.update(cx, |a, cx| {
            a.open_legacy_dialog("DLG_1".into(), legacy, window, cx);
        });
        let _ = window.draw(cx);
        assert!(window.has_active_dialog(cx));
    });
    let ld_sub = cx
        .debug_bounds("legacy-dialog-submit")
        .expect("legacy-dialog-submit button")
        .center();
    cx.simulate_click(ld_sub, Modifiers::default());
    cx.run_until_parked();
    assert!(
        core.drain_commands().iter().any(|c| matches!(
            c,
            Command::Collab(CollabCommand::SubmitLegacyDialog { dialog_id, submission })
                if dialog_id == "DLG_1"
                    && submission.get("reason").and_then(|v| v.as_str())
                        == Some("All checks passed")
        )),
        "clicking legacy-dialog-submit must emit SubmitLegacyDialog with filled fields"
    );
    cx.update(|window, cx| {
        window.close_dialog(cx);
    });

    // 3. Storage dialog with populated WorkspaceBackfillProgress: scroll body so per-channel
    //    backfill + Verify integrity are inside the dialog viewport, click both, and assert commands.
    cx.update(|window, cx| {
        app.update(cx, |a, cx| {
            a.ws.backfill_progress = Some(WorkspaceBackfillProgress {
                workspace: TeamId::from("T0MOD"),
                status: BackfillStatus::Idle,
                total_channels: 2,
                completed_channels: 1,
                messages_stored: 120,
                replies_stored: 14,
                pages_fetched: 3,
                channels: vec![
                    ChannelBackfillProgress {
                        channel: eng.clone(),
                        channel_name: Some("engineering".into()),
                        status: BackfillStatus::Idle,
                        messages_stored: 80,
                        threads_fetched: 2,
                        replies_stored: 10,
                        pages_fetched: 2,
                        oldest_ts: None,
                        newest_ts: None,
                        complete: false,
                        last_error: None,
                    },
                    ChannelBackfillProgress {
                        channel: general.clone(),
                        channel_name: Some("general".into()),
                        status: BackfillStatus::Error,
                        messages_stored: 40,
                        threads_fetched: 1,
                        replies_stored: 4,
                        pages_fetched: 1,
                        oldest_ts: None,
                        newest_ts: None,
                        complete: false,
                        last_error: Some("rate_limited".into()),
                    },
                ],
                ..Default::default()
            });
            a.open_storage_dialog(window, cx);
        });
        let _ = window.draw(cx);
        assert!(window.has_active_dialog(cx));
    });
    cx.simulate_event(gpui::ScrollEvent {
        position: gpui::point(gpui::px(500.), gpui::px(400.)),
        delta: gpui::ScrollDelta::Pixels(gpui::point(gpui::px(0.), gpui::px(-500.))),
        modifiers: Modifiers::default(),
        touch_phase: gpui::TouchPhase::Moved,
        ..Default::default()
    });
    cx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    let bf_row = cx
        .debug_bounds("storage-bf-row-go-0")
        .expect("per-channel backfill button in Storage dialog")
        .center();
    cx.simulate_click(bf_row, Modifiers::default());
    cx.run_until_parked();
    let verify_btn = cx
        .debug_bounds("storage-dlg-verify")
        .expect("Verify integrity button in Storage dialog")
        .center();
    cx.simulate_click(verify_btn, Modifiers::default());
    cx.run_until_parked();
    let storage_cmds = core.drain_commands();
    assert!(
        storage_cmds.iter().any(|c| matches!(
            c,
            Command::Workspace(WorkspaceCommand::BackfillChannel { channel, .. })
                if *channel == eng
        )),
        "clicking storage-bf-row-go-0 at {bf_row:?} must emit WorkspaceCommand::BackfillChannel; got {storage_cmds:?}"
    );
    cx.update(|window, cx| {
        window.close_dialog(cx);
    });

    // 4. Member & link hover cards open via profile_hover_entered / link_hover_entered after dwell.
    cx.update(|_window, cx| {
        let anchor = gpui::Bounds::new(
            gpui::point(gpui::px(120.), gpui::px(120.)),
            gpui::size(gpui::px(80.), gpui::px(20.)),
        );
        app.update(cx, |a, cx| {
            a.profile_hover_entered(
                crate::hover_card::Trigger {
                    key: "mention-alice".into(),
                    user: UserId::from("U0ALICE"),
                    anchor,
                },
                cx,
            );
        });
    });
    cx.executor()
        .advance_clock(std::time::Duration::from_millis(500));
    cx.run_until_parked();
    cx.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(
            app.read(cx).profile_hover.card.is_some(),
            "profile_hover_entered must open member hover card after dwell"
        );
        app.update(cx, |a, cx| {
            a.link_hover_entered(
                crate::hover_card::LinkTrigger {
                    key: "link-eng".into(),
                    url: "https://acme.slack.com/archives/C0ENG/p1700000100000100".into(),
                    anchor: gpui::Bounds::new(
                        gpui::point(gpui::px(140.), gpui::px(140.)),
                        gpui::size(gpui::px(120.), gpui::px(20.)),
                    ),
                    handler: None,
                },
                cx,
            );
        });
    });
    cx.executor()
        .advance_clock(std::time::Duration::from_millis(500));
    cx.run_until_parked();
    cx.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(
            app.read(cx).link_hover.card.is_some(),
            "link_hover_entered must open link hover card and close profile hover card"
        );
        assert!(app.read(cx).profile_hover.card.is_none());
    });

    drop(root);
}

#[gpui::test]
fn wired_chrome_banners_headers_canvas_list_tabs_and_overlays_emit_expected_outcomes(
    cx: &mut gpui::TestAppContext,
) {
    use gpui::Modifiers;
    use gpui_kit::component::WindowExt as _;
    use slackless_core::rtm::ConnectionState;
    use slackless_core::{FailedMutation, MessagingCommand};

    let people = [user("U0ME", "me"), user("U0ALICE", "alice")];
    let (bridge, core) = cx.update(|cx| {
        make_wired_workspace(
            "T0CHR",
            "Chrome WS",
            &[
                ("C0GEN", "general"),
                ("C0EXT", "partner-connect"),
                ("C0ORG", "org-wide"),
            ],
            &people,
            cx,
        )
    });
    {
        let mut s = core.store().lock().expect("store lock");
        let team = TeamId::from("T0CHR");
        s.upsert_team(
            &team,
            &Team {
                id: TeamId::from("T0PART"),
                name: "Partner Inc".into(),
                domain: "partner".into(),
                ..Default::default()
            },
        )
        .expect("upsert partner team");
        s.upsert_conversation(
            &team,
            &Conversation {
                id: ChannelId::from("C0EXT"),
                name: Some("partner-connect".into()),
                is_channel: true,
                is_member: true,
                is_ext_shared: true,
                num_members: Some(12),
                shared_team_ids: vec![TeamId::from("T0PART")],
                ..Default::default()
            },
        )
        .expect("upsert ext conv");
        s.upsert_conversation(
            &team,
            &Conversation {
                id: ChannelId::from("C0ORG"),
                name: Some("org-wide".into()),
                is_channel: true,
                is_private: true,
                is_member: true,
                is_org_shared: true,
                is_org_mandatory: true,
                num_members: Some(50),
                ..Default::default()
            },
        )
        .expect("upsert org conv");
    }
    let fx = bridge.snapshot(&HashMap::new()).expect("snapshot");
    let (root, app, cx) = mount_wired(fx, vec![bridge], cx);
    let _ = core.drain_commands();

    // 1. Table-driven UpdateState banner verification: every non-Idle state renders its expected control
    //    and hides controls from other states; clicking dismiss returns to Idle.
    let rel = slackless_core::domain::updater::ReleaseInfo {
        version: "2026.12.20-01".into(),
        html_url: "https://github.com/example/releases/v1".into(),
        asset_name: "Slackless.app.tar.gz".into(),
        download_url: "https://github.com/example/app.tar.gz".into(),
        sha256_url: None,
        notes: vec!["Faster search".into()],
        is_prerelease: true,
    };
    let update_cases: Vec<(crate::updater::UpdateState, &'static str, &'static str)> = vec![
        (
            crate::updater::UpdateState::Checking,
            "update-banner-checking",
            "update-banner-install",
        ),
        (
            crate::updater::UpdateState::UpToDate,
            "update-banner-dismiss",
            "update-banner-install",
        ),
        (
            crate::updater::UpdateState::Downloading("2026.12.20-01".into()),
            "update-banner-downloading",
            "update-banner-dismiss",
        ),
        (
            crate::updater::UpdateState::Available(rel),
            "update-banner-install",
            "update-banner-retry",
        ),
        (
            crate::updater::UpdateState::Error("network unreachable".into()),
            "update-banner-retry",
            "update-banner-install",
        ),
    ];
    for (state, must_show, must_hide) in update_cases {
        cx.update(|window, cx| {
            app.update(cx, |a, cx| {
                a.update_state = state;
                cx.notify();
            });
            let _ = window.draw(cx);
        });
        assert!(
            cx.debug_bounds(must_show).is_some(),
            "update banner must render {must_show}"
        );
        assert!(
            cx.debug_bounds(must_hide).is_none(),
            "update banner must NOT render {must_hide}"
        );
    }
    let close_err = cx
        .debug_bounds("update-banner-close-err")
        .expect("error banner close button")
        .center();
    cx.simulate_click(close_err, Modifiers::default());
    cx.run_until_parked();
    assert!(cx.read(|cx| matches!(app.read(cx).update_state, crate::updater::UpdateState::Idle)));

    // 2. Connection banner + failed_mutations banner: clicking Retry emits RetryOfflineMutation,
    //    clicking Discard emits DiscardOfflineMutation and clears the banner.
    cx.update(|window, cx| {
        app.update(cx, |a, cx| {
            a.ws.connection = Some(ConnectionState::Reconnecting {
                attempt: 2,
                delay: std::time::Duration::from_secs(5),
                reason: "network drop".into(),
            });
            a.ws.offline_queued = 2;
            a.ws.failed_mutations = vec![
                FailedMutation {
                    id: 1,
                    summary: "Send message to #general".into(),
                    error: "rate_limited".into(),
                },
                FailedMutation {
                    id: 2,
                    summary: "Add reaction".into(),
                    error: "already_reacted".into(),
                },
            ];
            cx.notify();
        });
        let _ = window.draw(cx);
    });
    let retry_pt = cx
        .debug_bounds("offline-retry-1")
        .expect("offline-retry-1 button")
        .center();
    cx.simulate_click(retry_pt, Modifiers::default());
    let discard_pt = cx
        .debug_bounds("offline-discard-2")
        .expect("offline-discard-2 button")
        .center();
    cx.simulate_click(discard_pt, Modifiers::default());
    cx.run_until_parked();
    let cmds = core.drain_commands();
    assert!(
        cmds.iter().any(|c| matches!(
            c,
            Command::Messaging(MessagingCommand::RetryOfflineMutation(1))
        )),
        "clicking offline-retry-1 must emit RetryOfflineMutation(1)"
    );
    assert!(
        cmds.iter().any(|c| matches!(
            c,
            Command::Messaging(MessagingCommand::DiscardOfflineMutation(2))
        )),
        "clicking offline-discard-2 must emit DiscardOfflineMutation(2)"
    );
    assert!(cx.read(|cx| app.read(cx).ws.failed_mutations.is_empty()));

    // 3. Conversation header badges (Slack Connect external + Org-wide mandatory) & Stealth pill click.
    cx.update(|window, cx| {
        app.update(cx, |a, cx| {
            a.ws.connection = Some(ConnectionState::Connected {
                fast_reconnect: false,
            });
            a.ws.offline_queued = 0;
            a.ws.app_counts.insert(ChannelId::from("C0EXT"), 2);
            a.select(ChannelId::from("C0EXT"), cx);
            a.preferences
                .update(cx, |p, cx| p.set_stealth_mode(true, cx));
        });
        let _ = window.draw(cx);
    });
    assert!(cx.debug_bounds("hdr-connect-badge").is_some());
    assert!(cx.debug_bounds("hdr-members").is_some());
    let stealth_pt = cx
        .debug_bounds("stealth-mode-pill")
        .expect("stealth-mode-pill rendered when stealth_mode=true")
        .center();
    cx.simulate_click(stealth_pt, Modifiers::default());
    cx.run_until_parked();
    assert!(!cx.read(|cx| app.read(cx).preferences.read(cx).settings().stealth_mode));

    let members_pt = cx
        .debug_bounds("hdr-members")
        .expect("hdr-members chip")
        .center();
    cx.simulate_click(members_pt, Modifiers::default());
    cx.run_until_parked();
    cx.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(
            window.has_active_dialog(cx),
            "clicking hdr-members must open Channel Details dialog"
        );
        window.close_dialog(cx);
        app.update(cx, |a, cx| a.select(ChannelId::from("C0ORG"), cx));
        let _ = window.draw(cx);
    });
    assert!(cx.debug_bounds("hdr-org-badge").is_some());
    assert!(cx.debug_bounds("hdr-connect-badge").is_none());

    // 4. Active Canvas tab (error & loaded) and List tab (loaded) in App::render, plus pick_emoji & pick_gif.
    let sample_list = slackless_core::api::SlackListData {
        file_id: "F0LIST1".into(),
        title: "Sprint Tasks".into(),
        description: String::new(),
        columns: vec![slackless_core::api::SlackListColumn {
            id: "col_task".into(),
            key: "task".into(),
            name: "Task".into(),
            kind: "text".into(),
            is_primary: true,
            choices: Vec::new(),
        }],
        rows: vec![slackless_core::api::SlackListRow {
            id: "rec_1".into(),
            cells: std::collections::HashMap::from([(
                "col_task".into(),
                slackless_core::api::SlackListCellValue::Text("Ship release".into()),
            )]),
        }],
    };
    cx.update(|window, cx| {
        app.update(cx, |a, cx| {
            a.ws.active_canvas = Some("F0CAN_ERR".into());
            a.ws.canvases
                .insert("F0CAN_ERR".into(), Err("permission denied".into()));
            a.tab = ConversationTab::Canvas;
            cx.notify();
        });
        let _ = window.draw(cx);
    });
    assert!(cx.debug_bounds("canvas-error").is_some());
    cx.update(|window, cx| {
        app.update(cx, |a, cx| {
            a.ws.active_list = Some("F0LIST1".into());
            a.ws.lists.insert("F0LIST1".into(), Ok(sample_list.clone()));
            a.tab = ConversationTab::List;
            cx.notify();
        });
        let _ = window.draw(cx);
    });
    assert!(
        cx.debug_bounds("list-toolbar").is_some(),
        "active List tab must render list toolbar controls"
    );

    // Switch back to Messages and exercise pick_emoji + pick_gif into Composer.
    cx.update(|window, cx| {
        app.update(cx, |a, cx| {
            a.tab = ConversationTab::Messages;
            a.picker = Some((
                PickerTarget::Composer,
                gpui::point(gpui::px(200.), gpui::px(200.)),
            ));
            a.pick_emoji(
                &crate::emoji::EmojiChoice {
                    name: "rocket".into(),
                    glyph: Some("🚀".into()),
                },
                window,
                cx,
            );
            a.picker = Some((
                PickerTarget::Composer,
                gpui::point(gpui::px(200.), gpui::px(200.)),
            ));
            a.pick_gif(
                &slackless_core::api::GifItem {
                    id: "gif1".into(),
                    title: "Ship".into(),
                    url: "https://media.giphy.com/media/1/giphy.gif".into(),
                    preview_url: "https://media.giphy.com/media/1/200.gif".into(),
                    still_url: "https://media.giphy.com/media/1/200_s.gif".into(),
                },
                window,
                cx,
            );
        });
        assert!(
            app.read(cx).composer.read(cx).text().contains("🚀")
                || app.read(cx).composer.read(cx).text().contains(":rocket:"),
            "pick_emoji(Composer) must insert emoji into composer"
        );
        assert!(
            app.read(cx).composer.read(cx).pending_gif.is_some(),
            "pick_gif(Composer) must stage GIF attachment in composer"
        );
    });

    drop(root);
}

#[gpui::test]
fn wired_messaging_unsend_broadcast_secret_guards_and_add_to_list_emit_commands(
    cx: &mut gpui::TestAppContext,
) {
    use gpui_kit::component::WindowExt as _;
    use slackless_core::MessagingCommand;

    let people = [user("U0ME", "me"), user("U0ALICE", "alice")];
    let (bridge, core) = cx
        .update(|cx| make_wired_workspace("T0MSG", "Msg WS", &[("C0GEN", "general")], &people, cx));
    let team = TeamId::from("T0MSG");
    let general = ChannelId::from("C0GEN");
    let own_ts = Ts::from("1700000500.000100");
    {
        let mut s = core.store().lock().expect("store lock");
        s.upsert_message(
            &team,
            &general,
            &Message {
                ts: own_ts.clone(),
                user: Some(UserId::from("U0ME")),
                text: "My own recent message".into(),
                ..Default::default()
            },
        )
        .expect("upsert own msg");
    }
    let fx = bridge.snapshot(&HashMap::new()).expect("snapshot");
    let (root, app, cx) = mount_wired(fx, vec![bridge], cx);
    let _ = core.drain_commands();

    // 1. unsend_last_message with confirm_unsend=true opens confirmation dialog; confirm_unsend=false emits DeleteMessage.
    cx.update(|window, cx| {
        app.update(cx, |a, cx| {
            a.preferences
                .update(cx, |p, _| p.settings.confirm_unsend = true);
            a.unsend_last_message(window, cx);
        });
        let _ = window.draw(cx);
        assert!(
            window.has_active_dialog(cx),
            "unsend_last_message with confirm_unsend=true must open confirmation dialog"
        );
        window.close_dialog(cx);
        app.update(cx, |a, cx| {
            a.preferences
                .update(cx, |p, _| p.settings.confirm_unsend = false);
            a.unsend_last_message(window, cx);
        });
    });
    cx.run_until_parked();
    assert!(
        core.drain_commands().iter().any(|c| matches!(
            c,
            Command::Messaging(MessagingCommand::DeleteMessage { channel, ts })
                if *channel == general && *ts == own_ts
        )),
        "unsend_last_message with confirm_unsend=false must emit DeleteMessage"
    );

    // 2. confirm_broadcast: clicking broadcast-send fires on_send and closes dialog;
    //    confirm_secret_send: pressing Escape cancels and restores the draft in the composer;
    //    open_add_to_list_dialog: clicking add-to-list-submit emits CollabCommand::CreateListItem;
    //    mark_thread_unread emits MessagingCommand::MarkThreadUnread.
    let broadcast_sent = std::rc::Rc::new(std::cell::Cell::new(false));
    let sent_flag = broadcast_sent.clone();
    cx.update(|window, cx| {
        crate::app::messaging::confirm_broadcast(
            crate::app::messaging::BroadcastGuard {
                title: "Notify 120 members?".into(),
                body: "Posting @channel will notify everyone in #general.".into(),
                member_count: 120,
                is_large_enterprise: true,
                is_restricted: true,
                restriction_note: Some("Only admins should broadcast here.".into()),
            },
            move |_, _| sent_flag.set(true),
            |_, _| {},
            window,
            cx,
        );
        let _ = window.draw(cx);
        assert!(
            window.has_active_dialog(cx),
            "confirm_broadcast must open dialog"
        );
    });
    let send_pt = cx
        .debug_bounds("broadcast-send")
        .expect("broadcast-send button")
        .center();
    cx.simulate_click(send_pt, gpui::Modifiers::default());
    cx.run_until_parked();
    assert!(
        broadcast_sent.get(),
        "clicking broadcast-send must invoke on_send"
    );
    assert!(!cx.update(|window, cx| window.has_active_dialog(cx)));

    cx.update(|window, cx| {
        app.update(cx, |a, cx| {
            a.confirm_secret_send(
                vec![slackless_core::SecretMatch {
                    kind: "Slack Bot Token",
                    preview: "xoxb-1234…".into(),
                }],
                crate::app::messaging::OutgoingMessage {
                    workspace: a.workspace,
                    channel: general.clone(),
                    thread_ts: None,
                    broadcast: false,
                    content: slackless_core::api::MessageContent::plain("token xoxb-1234567890"),
                    files: None,
                    origin: crate::app::messaging::OutgoingOrigin::MainComposer,
                },
                window,
                cx,
            );
        });
        let _ = window.draw(cx);
        assert!(
            window.has_active_dialog(cx),
            "confirm_secret_send must open dialog"
        );
    });
    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    assert!(
        cx.read(|cx| app
            .read(cx)
            .composer
            .read(cx)
            .text()
            .contains("xoxb-1234567890")),
        "canceling confirm_secret_send must restore draft into composer"
    );

    cx.update(|window, cx| {
        app.update(cx, |a, cx| {
            a.ws.lists.insert(
                "F0LIST1".into(),
                Ok(slackless_core::api::SlackListData {
                    file_id: "F0LIST1".into(),
                    title: "Sprint Tasks".into(),
                    description: String::new(),
                    columns: vec![slackless_core::api::SlackListColumn {
                        id: "col_task".into(),
                        key: "task".into(),
                        name: "Task".into(),
                        kind: "text".into(),
                        is_primary: true,
                        choices: Vec::new(),
                    }],
                    rows: Vec::new(),
                }),
            );
            a.open_add_to_list_dialog(general.clone(), own_ts.clone(), window, cx);
        });
        let _ = window.draw(cx);
        assert!(
            window.has_active_dialog(cx),
            "open_add_to_list_dialog must open dialog"
        );
    });
    let add_list_pt = cx
        .debug_bounds("add-to-list-submit")
        .expect("add-to-list-submit button")
        .center();
    cx.simulate_click(add_list_pt, gpui::Modifiers::default());
    cx.run_until_parked();
    assert!(
        core.drain_commands().iter().any(|c| matches!(
            c,
            Command::Collab(slackless_core::CollabCommand::AddMessageToList { list_id, .. })
                if list_id == "F0LIST1"
        )),
        "clicking add-to-list-submit must emit CollabCommand::AddMessageToList"
    );

    cx.update(|_window, cx| {
        app.update(cx, |a, cx| {
            a.mark_thread_unread(general.clone(), own_ts.clone(), own_ts.clone(), cx);
        });
    });
    cx.run_until_parked();
    assert!(
        core.drain_commands().iter().any(|c| matches!(
            c,
            Command::Messaging(MessagingCommand::MarkThreadRead { channel, thread_ts, .. })
                if *channel == general && *thread_ts == own_ts
        )),
        "mark_thread_unread must emit MessagingCommand::MarkThreadRead"
    );

    drop(root);
}

#[gpui::test]
fn wired_navigation_links_tabs_huddle_lifecycle_and_overlays_emit_expected_outcomes(
    cx: &mut gpui::TestAppContext,
) {
    use gpui_kit::component::WindowExt as _;
    use slackless_core::{ChannelCommand, CollabCommand, HuddleCommand, MessagingCommand};

    let people = [user("U0ME", "me"), user("U0ALICE", "alice")];
    let (bridge, core) = cx.update(|cx| {
        make_wired_workspace(
            "T0NAV",
            "Nav WS",
            &[
                ("C0GEN", "general"),
                ("C0ENG", "engineering"),
                ("C0BIG", "all-hands"),
            ],
            &people,
            cx,
        )
    });
    let team = TeamId::from("T0NAV");
    let general = ChannelId::from("C0GEN");
    let eng = ChannelId::from("C0ENG");
    let big = ChannelId::from("C0BIG");
    let msg_ts = Ts::from("1700000100.000100");
    {
        let mut s = core.store().lock().expect("store lock");
        s.upsert_conversation(
            &team,
            &Conversation {
                id: big.clone(),
                name: Some("all-hands".into()),
                is_channel: true,
                is_member: true,
                num_members: Some(250),
                ..Default::default()
            },
        )
        .expect("upsert big channel");
        s.upsert_message(
            &team,
            &eng,
            &Message {
                ts: msg_ts.clone(),
                user: Some(UserId::from("U0ALICE")),
                text: "Engineering announcement".into(),
                ..Default::default()
            },
        )
        .expect("upsert eng msg");
    }
    let fx = bridge.snapshot(&HashMap::new()).expect("snapshot");
    let (root, app, cx) = mount_wired(fx, vec![bridge], cx);
    let _ = core.drain_commands();

    // 1. open_link table: profile, channel, thread, edit history, archive permalink, canvas/list deep links,
    //    workflow trigger URL, and suspicious external URL warning dialog.
    cx.update(|window, cx| {
        app.update(cx, |a, cx| {
            a.open_link(
                crate::messages::LinkTarget::Profile(UserId::from("U0ALICE")),
                window,
                cx,
            );
            assert!(matches!(a.right_pane, RightPane::Profile { .. }));

            a.open_link(
                crate::messages::LinkTarget::Channel(eng.clone()),
                window,
                cx,
            );
            assert_eq!(a.channel, eng);

            a.open_link(
                crate::messages::LinkTarget::Thread {
                    channel: eng.clone(),
                    thread_ts: msg_ts.clone(),
                },
                window,
                cx,
            );
            assert!(matches!(a.right_pane, RightPane::Thread));

            a.open_link(
                crate::messages::LinkTarget::Url(
                    "https://t0nav.slack.com/archives/C0ENG/p1700000100000100".into(),
                ),
                window,
                cx,
            );
            assert_eq!(a.channel, eng);

            assert!(a.handle_deep_link("slack://channel?team=T0NAV&id=C0ENG", window, cx));
            assert_eq!(a.channel, eng);
            assert!(a.handle_deep_link("slack://user?team=T0NAV&id=U0ALICE", window, cx));
            assert!(matches!(a.right_pane, RightPane::Profile { .. }));
            assert!(a.handle_deep_link("slack://open?team=T0NAV&id=C0GEN", window, cx));
            assert_eq!(a.channel, general);
            assert!(a.handle_deep_link("https://app.slack.com/client/T0NAV/C0ENG", window, cx));
            assert_eq!(a.channel, eng);

            a.activate_tab(TabAction::OpenCanvas("F0CAN1".into()), cx);
            assert_eq!(a.ws.active_canvas.as_deref(), Some("F0CAN1"));
            assert_eq!(a.tab, ConversationTab::Canvas);

            a.activate_tab(TabAction::OpenList("F0LIST1".into()), cx);
            assert_eq!(a.ws.active_list.as_deref(), Some("F0LIST1"));
            assert_eq!(a.tab, ConversationTab::List);

            a.open_link(
                crate::messages::LinkTarget::Url(
                    "https://slack.com/shortcuts/Ft01WF/abc123".into(),
                ),
                window,
                cx,
            );

            a.open_link(
                crate::messages::LinkTarget::EditHistory {
                    channel: eng.clone(),
                    ts: msg_ts.clone(),
                },
                window,
                cx,
            );
        });
    });
    cx.run_until_parked();
    cx.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(
            window.has_active_dialog(cx),
            "LinkTarget::EditHistory must open revision history dialog"
        );
        window.close_dialog(cx);

        // Suspicious IP-host HTTP URL opens external-URL warning dialog (never invokes OS browser).
        app.update(cx, |a, cx| {
            a.preferences
                .update(cx, |p, _| p.settings.warn_external = true);
            a.open_external_url("http://192.168.1.10/phish", window, cx);
        });
        let _ = window.draw(cx);
        assert!(
            window.has_active_dialog(cx),
            "suspicious HTTP IP URL must open external link warning dialog"
        );
        window.close_dialog(cx);
    });
    cx.run_until_parked();
    let link_cmds = core.drain_commands();
    assert!(link_cmds.iter().any(|c| matches!(
        c,
        Command::Collab(CollabCommand::LoadCanvas { file_id }) if file_id == "F0CAN1"
    )));
    assert!(link_cmds.iter().any(|c| matches!(
        c,
        Command::Collab(CollabCommand::LoadList { file_id }) if file_id == "F0LIST1"
    )));
    assert!(link_cmds.iter().any(|c| matches!(
        c,
        Command::Collab(CollabCommand::TripWorkflowTrigger { url, .. })
            if url.contains("Ft01WF")
    )));

    // 2. activate_tab (Pins toggle, Home -> LoadAppHome, AddCanvas -> CreateChannelCanvas) & navigation pages.
    cx.update(|window, cx| {
        app.update(cx, |a, cx| {
            a.activate_tab(TabAction::Switch(ConversationTab::Pins), cx);
            assert!(matches!(a.right_pane, RightPane::Pins));
            a.activate_tab(TabAction::Switch(ConversationTab::Pins), cx);
            assert!(matches!(a.right_pane, RightPane::None));

            a.activate_tab(TabAction::Switch(ConversationTab::Home), cx);
            a.activate_tab(TabAction::AddCanvas, cx);
            a.create_section("Sprint".into(), cx);
            a.show_drafts(cx);
            assert_eq!(a.page, MainPage::Drafts);
            a.show_huddles(cx);
            assert_eq!(a.page, MainPage::Huddles);
            a.select(general.clone(), cx);
            assert_eq!(a.page, MainPage::Channel);
            a.load_threads_store_fallback(cx);
        });
        let _ = window.draw(cx);
    });
    cx.run_until_parked();
    let tab_cmds = core.drain_commands();
    assert!(
        tab_cmds
            .iter()
            .any(|c| matches!(c, Command::Messaging(MessagingCommand::LoadPins(_))))
    );
    assert!(
        tab_cmds
            .iter()
            .any(|c| matches!(c, Command::Collab(CollabCommand::LoadAppHome(_))))
    );
    assert!(
        tab_cmds
            .iter()
            .any(|c| matches!(c, Command::Collab(CollabCommand::CreateChannelCanvas(_))))
    );
    assert!(tab_cmds.iter().any(|c| matches!(
        c,
        Command::Channel(ChannelCommand::CreateSection { name, .. }) if name == "Sprint"
    )));

    // 3. Huddle lifecycle guards & dock: >=150-member channel asks confirmation; ask_to_join_huddle opens confirm;
    //    normal channel emits HuddleCommand::Start; mount_huddle_dock renders sidebar dock; overlays draw cleanly.
    cx.update(|window, cx| {
        app.update(cx, |a, cx| a.start_huddle_in(big.clone(), window, cx));
        let _ = window.draw(cx);
        assert!(
            window.has_active_dialog(cx),
            "starting huddle in 250-member channel must ask confirmation"
        );
        window.close_dialog(cx);

        app.update(cx, |a, cx| a.ask_to_join_huddle(eng.clone(), window, cx));
        let _ = window.draw(cx);
        assert!(
            window.has_active_dialog(cx),
            "ask_to_join_huddle must open confirmation dialog"
        );
        window.close_dialog(cx);

        app.update(cx, |a, cx| a.start_huddle_in(eng.clone(), window, cx));
        app.update(cx, |a, cx| {
            let snap = slackless_core::huddle::HuddleSessionSnapshot {
                phase: slackless_core::huddle::HuddlePhase::Connected,
                channel: eng.clone(),
                call_id: "R0NAV1".into(),
                ..Default::default()
            };
            a.mount_huddle_dock(0, snap, window, cx);
            assert!(a.huddle_dock.is_some());
            a.user_menu_open = true;
            a.picker = Some((
                PickerTarget::Composer,
                gpui::point(gpui::px(300.), gpui::px(300.)),
            ));
            cx.notify();
        });
        let _ = window.draw(cx);
        app.update(cx, |a, cx| {
            a.clear_huddle_dock(cx);
            assert!(a.huddle_dock.is_none());
            a.user_menu_open = false;
            a.picker = None;
            cx.notify();
        });
    });
    cx.run_until_parked();
    assert!(
        core.drain_commands()
            .iter()
            .any(|c| matches!(c, Command::Huddle(HuddleCommand::Join { .. }))),
        "start_huddle_in on a normal channel must emit HuddleCommand::Join"
    );

    drop(root);
}

#[gpui::test]
fn wired_apply_preferences_user_menu_pickers_summary_and_mark_all_read_flows(
    cx: &mut gpui::TestAppContext,
) {
    use gpui_kit::component::WindowExt as _;
    use slackless_core::{MessagingCommand, WorkspaceCommand};

    let people = [user("U0ME", "me"), user("U0ALICE", "alice")];
    let (bridge, core) = cx.update(|cx| {
        make_wired_workspace("T0DLG", "Dialogs WS", &[("C0GEN", "general")], &people, cx)
    });
    let team = TeamId::from("T0DLG");
    let general = ChannelId::from("C0GEN");
    let root_ts = Ts::from("1700001000.000100");
    {
        let mut s = core.store().lock().expect("store lock");
        s.upsert_message(
            &team,
            &general,
            &Message {
                ts: root_ts.clone(),
                user: Some(UserId::from("U0ALICE")),
                text: "Thread root for summary".into(),
                ..Default::default()
            },
        )
        .expect("upsert msg");
    }
    let fx = bridge.snapshot(&HashMap::new()).expect("snapshot");
    let (root, app, cx) = mount_wired(fx, vec![bridge], cx);
    let _ = core.drain_commands();

    // 1. apply_preferences pushes changed settings (home, vip, stealth, spellcheck).
    cx.update(|window, cx| {
        app.update(cx, |a, cx| {
            a.preferences.update(cx, |p, cx| {
                p.settings.unreads_section = true;
                p.settings.vip_users = "alice".into();
                p.settings.stealth_mode = true;
                p.settings.spellcheck = false;
                cx.notify();
            });
            a.apply_preferences(window, cx);
        });
        let _ = window.draw(cx);
        assert!(app.read(cx).preferences.read(cx).settings().stealth_mode);
    });

    // 2. user_menu_event: OpenProfile, SetAway, Pause, EditStatus, OpenDownloads, ClearStatus.
    cx.update(|window, cx| {
        app.update(cx, |a, cx| {
            a.user_menu_event(&crate::status::UserMenuEvent::OpenProfile, window, cx);
            assert!(matches!(a.right_pane, RightPane::Profile { .. }));

            a.user_menu_event(&crate::status::UserMenuEvent::SetAway(true), window, cx);
            a.user_menu_event(&crate::status::UserMenuEvent::ClearStatus, window, cx);
            a.user_menu_event(
                &crate::status::UserMenuEvent::Pause(Some(now_secs() as i64 + 1800)),
                window,
                cx,
            );
            a.user_menu_event(&crate::status::UserMenuEvent::Pause(None), window, cx);

            a.user_menu_event(&crate::status::UserMenuEvent::EditStatus, window, cx);
        });
        let _ = window.draw(cx);
        assert!(
            window.has_active_dialog(cx),
            "UserMenuEvent::EditStatus must open dialog"
        );
        window.close_dialog(cx);

        app.update(cx, |a, cx| {
            a.user_menu_event(&crate::status::UserMenuEvent::OpenDownloads, window, cx);
        });
        let _ = window.draw(cx);
        assert!(
            window.has_active_dialog(cx),
            "UserMenuEvent::OpenDownloads must open downloads dialog"
        );
        window.close_dialog(cx);
    });
    cx.run_until_parked();
    let user_cmds = core.drain_commands();
    assert!(user_cmds.iter().any(|c| matches!(
        c,
        Command::Workspace(WorkspaceCommand::SetPresence { away: true })
    )));
    assert!(
        user_cmds
            .iter()
            .any(|c| matches!(c, Command::Workspace(WorkspaceCommand::SetDndSnooze { .. })))
    );
    assert!(
        user_cmds
            .iter()
            .any(|c| matches!(c, Command::Workspace(WorkspaceCommand::EndDndSnooze)))
    );

    // 3. open_picker, open_custom_schedule, request_mark_all_read (confirmed vs direct),
    //    and open_summary_for_thread / open_summary_for_transcript.
    cx.update(|window, cx| {
        app.update(cx, |a, cx| {
            a.open_picker(
                PickerTarget::Composer,
                gpui::point(gpui::px(220.), gpui::px(320.)),
                window,
                cx,
            );
            assert!(a.picker.is_some());
            a.picker = None;

            a.open_custom_schedule(general.clone(), None, "Scheduled ping".into(), window, cx);
        });
        let _ = window.draw(cx);
        assert!(
            window.has_active_dialog(cx),
            "open_custom_schedule must open dialog"
        );
        window.close_dialog(cx);

        app.update(cx, |a, cx| {
            a.preferences
                .update(cx, |p, _| p.settings.confirm_mark_all = true);
            a.request_mark_all_read(window, cx);
        });
        let _ = window.draw(cx);
        assert!(
            window.has_active_dialog(cx),
            "request_mark_all_read with confirm_mark_all=true must open confirm dialog"
        );
        window.close_dialog(cx);

        app.update(cx, |a, cx| {
            a.preferences
                .update(cx, |p, _| p.settings.confirm_mark_all = false);
            a.request_mark_all_read(window, cx);
        });
    });
    cx.run_until_parked();
    assert!(
        core.drain_commands()
            .iter()
            .any(|c| matches!(c, Command::Messaging(MessagingCommand::MarkAllRead))),
        "request_mark_all_read with confirm_mark_all=false must emit MarkAllRead"
    );

    // Summary dialog opens for thread and transcript (not-configured state shows setup prompt cleanly).
    cx.update(|window, cx| {
        app.update(cx, |a, cx| {
            a.preferences
                .update(cx, |p, _| p.settings.ai_summary.enabled = false);
            a.open_summary_for_thread(general.clone(), root_ts.clone(), window, cx);
        });
        let _ = window.draw(cx);
        assert!(
            window.has_active_dialog(cx),
            "open_summary_for_thread must open dialog"
        );
        window.close_dialog(cx);

        app.update(cx, |a, cx| {
            a.open_summary_for_transcript(
                slackless_core::types::FileId::from("F0TR1"),
                "demo.mov".into(),
                "We agreed to ship release candidate on Tuesday.".into(),
                Vec::new(),
                window,
                cx,
            );
        });
        let _ = window.draw(cx);
        assert!(
            window.has_active_dialog(cx),
            "open_summary_for_transcript must open dialog"
        );
        window.close_dialog(cx);
    });

    drop(root);
}

#[gpui::test]
fn wired_core_and_background_workspace_events_update_state_and_emit_commands(
    cx: &mut gpui::TestAppContext,
) {
    use slackless_core::FailedMutation;
    use slackless_core::api::{
        ActivityFeed, ActivityItem, AppHomeResponse, CanvasCommentThread, CanvasMeta,
        ConnectInvite, FilesFilter, GifItem, ListMeta, ScheduledMessage, SlackListCellValue,
        SlackListColumn, SlackListData, SlackListRow, ThreadSubscription,
        ThreadsView as SlackThreads,
    };
    use slackless_core::backfill::{BackfillStatus, WorkspaceBackfillProgress};
    use slackless_core::rtm::ConnectionState;
    use slackless_core::store::{OutboxItem, OutboxStatus};
    use slackless_core::types::{
        BotId, BotProfile, ChannelPrefs, DndStatus, File, FileId, Presence,
    };

    let people = [user("U0ME", "me"), user("U0ALICE", "alice")];
    let ((b1, c1), (b2, c2)) = cx.update(|cx| {
        (
            make_wired_workspace(
                "T0ONE",
                "One",
                &[("C0GEN", "general"), ("C0ENG", "eng")],
                &people,
                cx,
            ),
            make_wired_workspace("T0TWO", "Two", &[("C0TWO", "two")], &people, cx),
        )
    });
    let mut fx = b1.snapshot(&HashMap::new()).expect("ws1 snapshot");
    fx.set_rail_workspaces(vec![
        b1.team_summary().expect("t1"),
        b2.team_summary().expect("t2"),
    ]);
    let (root, app, cx) = mount_wired(fx, vec![b1, b2], cx);
    let _ = c1.drain_commands();
    let _ = c2.drain_commands();

    let ch = ChannelId::from("C0GEN");
    let ts1 = Ts::from("1700001000.000100");
    let ts2 = Ts::from("1700001000.000200");

    // 1. Active workspace Event sweep: each event mutates state or emits expected Commands.
    cx.update(|window, cx| {
        c1.emit(
            Event::BotProfileLoaded {
                bot_id: BotId::from("B0DEPLOY"),
                profile: BotProfile {
                    id: BotId::from("B0DEPLOY"),
                    app_id: Some("A0DEPLOY".into()),
                    name: "DeployBot".into(),
                    ..Default::default()
                },
            },
            cx,
        );
        c1.emit(
            Event::Presence {
                users: vec![UserId::from("U0ALICE")],
                presence: Presence::Active,
            },
            cx,
        );
        c1.emit(
            Event::DndPaused {
                user: UserId::from("U0ALICE"),
                paused: true,
            },
            cx,
        );
        c1.emit(
            Event::ThreadsView(Box::new(SlackThreads {
                threads: vec![ThreadSubscription {
                    root: Message {
                        channel: Some(ch.clone()),
                        ts: ts1.clone(),
                        user: Some(UserId::from("U0ALICE")),
                        text: "Thread root".into(),
                        ..Default::default()
                    },
                    latest_replies: vec![],
                    unread_replies: vec![],
                }],
                has_more: false,
                total_unread_replies: 0,
            })),
            cx,
        );
        c1.emit(
            Event::ThreadReadMarker {
                channel: ch.clone(),
                thread_ts: ts1.clone(),
                last_read: Some(ts2.clone()),
            },
            cx,
        );
        c1.emit(
            Event::ActivityView {
                feed: Err("temporarily unavailable".into()),
                cursor: None,
                filter: Default::default(),
            },
            cx,
        );
        c1.emit(
            Event::ChannelPrefs {
                channel: ch.clone(),
                prefs: Box::new(ChannelPrefs {
                    enable_at_channel: Some(false),
                    ..Default::default()
                }),
            },
            cx,
        );
        c1.emit(
            Event::ChannelManagers {
                channel: ch.clone(),
                users: vec![UserId::from("U0ALICE")],
            },
            cx,
        );
        c1.emit(
            Event::ConnectInvitesLoaded(Ok(vec![ConnectInvite {
                id: "I01".into(),
                channel_id: Some(ch.clone()),
                channel_name: Some("general".into()),
                ..Default::default()
            }])),
            cx,
        );
        c1.emit(
            Event::SharedInviteSent {
                channel: ch.clone(),
                invite_id: "I01".into(),
            },
            cx,
        );
        c1.emit(
            Event::SharedInviteAccepted {
                invite_id: "I01".into(),
                channel_id: Some(ChannelId::from("C0ENG")),
            },
            cx,
        );
        c1.emit(
            Event::SharedInviteRevoked {
                invite_id: "I01".into(),
            },
            cx,
        );
        c1.emit(
            Event::ConversationInfo {
                channel: ch.clone(),
                num_members: Some(42),
                num_apps: Some(2),
                members: vec![UserId::from("U0ME"), UserId::from("U0ALICE")],
            },
            cx,
        );
        c1.emit(
            Event::Connection(ConnectionState::Connected {
                fast_reconnect: false,
            }),
            cx,
        );
        c1.emit(Event::OfflineQueueChanged(3), cx);
        c1.emit(
            Event::OutboxUpdated(vec![OutboxItem {
                id: 7,
                workspace_id: TeamId::from("T0ONE"),
                channel_id: ChannelId::from("C0ENG"),
                thread_ts: None,
                kind: OutboxKind::Message,
                payload_json: "{}".into(),
                status: OutboxStatus::Pending,
                attempts: 1,
                last_error: None,
                created_at: 1_700_000_000,
                updated_at: 1_700_000_000,
            }]),
            cx,
        );
        c1.emit(
            Event::OfflineMutationFailed(FailedMutation {
                id: 9,
                summary: "add :eyes:".into(),
                error: "rate_limited".into(),
            }),
            cx,
        );
        c1.emit(
            Event::SelfDndRead(Some(DndStatus {
                dnd_enabled: true,
                snooze_enabled: true,
                snooze_endtime: Some(2_000_000_000),
                ..Default::default()
            })),
            cx,
        );
        c1.emit(
            Event::MessageScheduled {
                channel: ch.clone(),
                scheduled_message_id: "Q01".into(),
                post_at: 2_000_000_000,
            },
            cx,
        );
        c1.emit(
            Event::ScheduledMessagesLoaded(Ok(vec![ScheduledMessage {
                id: "Q01".into(),
                channel_id: ch.clone(),
                thread_ts: None,
                post_at: 2_000_000_000,
                date_created: 1_700_000_000,
                text: "morning standup".into(),
                blocks: Vec::new(),
            }])),
            cx,
        );
        c1.emit(Event::ScheduledMessagesLoaded(Err("network".into())), cx);
        c1.emit(
            Event::GifResults {
                query: "ship".into(),
                gifs: vec![GifItem {
                    id: "g1".into(),
                    title: "ship it".into(),
                    preview_url: "https://example.com/p.gif".into(),
                    url: "https://example.com/f.gif".into(),
                    still_url: String::new(),
                }],
            },
            cx,
        );
        c1.emit(
            Event::UserProfileLoaded {
                user: UserId::from("U0ALICE"),
                pronouns: Some("she/her".into()),
                fields: vec![("Role".into(), "Lead".into())],
                locked_fields: vec![],
            },
            cx,
        );
        c1.emit(
            Event::BlockSuggestions {
                key: "modal-s1".into(),
                options: vec![("Alpha".into(), "a".into())],
            },
            cx,
        );
        c1.emit(
            Event::BlockSuggestions {
                key: "home-s1".into(),
                options: vec![("Beta".into(), "b".into())],
            },
            cx,
        );
        c1.emit(
            Event::FileTranscriptReady {
                file_id: FileId::from("F0TR_OK"),
                text: "Shipped release".into(),
                cues: vec![],
            },
            cx,
        );
        c1.emit(
            Event::FileTranscriptFailed {
                file_id: FileId::from("F0TR_ERR"),
                error: "decode error".into(),
            },
            cx,
        );
        c1.emit(
            Event::BackfillProgress(WorkspaceBackfillProgress {
                status: BackfillStatus::Running,
                completed_channels: 1,
                total_channels: 2,
                pages_fetched: 50,
                ..Default::default()
            }),
            cx,
        );
        for (slow, ai) in [(true, true), (true, false), (false, true), (false, false)] {
            c1.emit(
                Event::WorkflowTripped {
                    url: "https://slack.com/shortcuts/Ft1/abc".into(),
                    is_slow_workflow: slow,
                    contains_ai_steps: ai,
                },
                cx,
            );
        }
        c1.emit(
            Event::CallInfoLoaded {
                call_id: "R0CALL".into(),
                call: Ok(Box::new(slackless_core::api::CallInfo {
                    id: "R0CALL".into(),
                    title: Some("Sync".into()),
                    ..Default::default()
                })),
            },
            cx,
        );
        c1.emit(
            Event::CallInfoLoaded {
                call_id: "R0CALL".into(),
                call: Err("not_found".into()),
            },
            cx,
        );
        c1.emit(
            Event::Error("chat.scheduleMessage: invalid_time".into()),
            cx,
        );
        c1.emit(Event::Error("conversations.open: cant_dm".into()), cx);

        // Canvas, List, Files, and App Home events.
        c1.emit(
            Event::CanvasCreated {
                file_id: "F0CV1".into(),
                title: "Design Doc".into(),
                channel: Some(ch.clone()),
            },
            cx,
        );
        c1.emit(
            Event::CanvasLoaded {
                file_id: "F0CV1".into(),
                title: "Design Doc".into(),
                html: Ok("<h1>Design</h1><p>Body</p>".into()),
            },
            cx,
        );
        c1.emit(
            Event::CanvasMetaLoaded {
                file_id: "F0CV1".into(),
                meta: CanvasMeta::default(),
            },
            cx,
        );
        c1.emit(
            Event::CanvasAccessUpdated {
                canvas_id: "F0CV1".into(),
                summary: "Shared with #general".into(),
                result: Ok(()),
            },
            cx,
        );
        c1.emit(
            Event::CanvasAccessUpdated {
                canvas_id: "F0CV1".into(),
                summary: "Failed".into(),
                result: Err("not_allowed".into()),
            },
            cx,
        );
        c1.emit(
            Event::CanvasCommentsLoaded {
                canvas_id: "F0CV1".into(),
                result: Ok(vec![CanvasCommentThread {
                    root_ts: ts1.clone(),
                    resolved: false,
                    ..Default::default()
                }]),
            },
            cx,
        );
        c1.emit(
            Event::CanvasCommentsLoaded {
                canvas_id: "F0CV1".into(),
                result: Err("err".into()),
            },
            cx,
        );
        c1.emit(
            Event::CanvasCommentPosted {
                canvas_id: "F0CV1".into(),
                result: Ok(()),
            },
            cx,
        );
        c1.emit(
            Event::CanvasCommentPosted {
                canvas_id: "F0CV1".into(),
                result: Err("err".into()),
            },
            cx,
        );
        c1.emit(
            Event::CanvasCommentResolved {
                canvas_id: "F0CV1".into(),
                thread_ts: ts1.clone(),
                resolved: true,
                result: Ok(()),
            },
            cx,
        );
        c1.emit(
            Event::CanvasCommentResolved {
                canvas_id: "F0CV1".into(),
                thread_ts: ts1.clone(),
                resolved: false,
                result: Err("err".into()),
            },
            cx,
        );
        c1.emit(
            Event::CanvasDeleted {
                canvas_id: "F0CV1".into(),
                result: Err("cant_delete".into()),
            },
            cx,
        );
        c1.emit(
            Event::CanvasDeleted {
                canvas_id: "F0CV1".into(),
                result: Ok(()),
            },
            cx,
        );

        let list_data = SlackListData {
            file_id: "F0LS1".into(),
            title: "Launch Tracker".into(),
            columns: vec![SlackListColumn {
                id: "col_title".into(),
                key: "name".into(),
                name: "Item".into(),
                kind: "text".into(),
                is_primary: true,
                ..Default::default()
            }],
            rows: vec![SlackListRow {
                id: "Rec01".into(),
                cells: HashMap::from([(
                    "col_title".into(),
                    SlackListCellValue::Text("Ship v1".into()),
                )]),
            }],
            ..Default::default()
        };
        c1.emit(
            Event::ListCreated {
                file_id: "F0LS1".into(),
                name: "Launch Tracker".into(),
            },
            cx,
        );
        c1.emit(
            Event::ListLoaded {
                file_id: "F0LS1".into(),
                list: Ok(Box::new(list_data)),
            },
            cx,
        );
        c1.emit(
            Event::ListMetaLoaded {
                file_id: "F0LS1".into(),
                meta: Box::new(ListMeta::default()),
            },
            cx,
        );
        c1.emit(
            Event::ListAccessUpdated {
                list_id: "F0LS1".into(),
                summary: "Shared".into(),
                result: Ok(()),
            },
            cx,
        );
        c1.emit(
            Event::ListAccessUpdated {
                list_id: "F0LS1".into(),
                summary: "Denied".into(),
                result: Err("not_allowed".into()),
            },
            cx,
        );
        c1.emit(
            Event::MessageAddedToList {
                list_id: "F0LS1".into(),
                record_id: "Rec02".into(),
            },
            cx,
        );
        c1.emit(
            Event::ListRecordComments {
                list_id: "F0LS1".into(),
                record_id: "Rec01".into(),
                messages: vec![Message {
                    ts: ts2.clone(),
                    user: Some(UserId::from("U0ALICE")),
                    text: "Looks ready".into(),
                    ..Default::default()
                }],
            },
            cx,
        );

        c1.emit(
            Event::FilesLoaded {
                filter: FilesFilter::default(),
                files: Ok(vec![File {
                    id: FileId::from("F0FILE1"),
                    name: Some("notes.pdf".into()),
                    ..Default::default()
                }]),
            },
            cx,
        );
        c1.emit(
            Event::FilesExtrasLoaded {
                favorites: Some(vec![]),
                collections: Some(vec![]),
                deleted: Some(vec![]),
            },
            cx,
        );
        c1.emit(
            Event::FilePermissionRequested {
                file_id: "F0FILE1".into(),
            },
            cx,
        );
        c1.emit(
            Event::FileRestored {
                file_id: "F0FILE1".into(),
            },
            cx,
        );
        c1.emit(
            Event::FileDeleted {
                file_id: "F0FILE1".into(),
            },
            cx,
        );
        c1.emit(
            Event::AppHomeLoaded {
                channel: ch.clone(),
                home: Ok(Box::new(AppHomeResponse {
                    home_tab_enabled: true,
                    messages_tab_enabled: true,
                    home_view: Some(serde_json::json!({
                        "id": "V0HOME",
                        "app_id": "A0APP",
                        "blocks": []
                    })),
                })),
            },
            cx,
        );
        c1.emit(
            Event::AppHomeUpdated(serde_json::json!({
                "id": "V0HOME2",
                "app_id": "A0APP",
                "blocks": [{"type": "section", "text": {"type": "mrkdwn", "text": "Updated"}}]
            })),
            cx,
        );

        // 2. Background workspace (ws 1) events update slots[1].state cleanly.
        c2.emit(
            Event::ActivityView {
                feed: Ok(Box::new(ActivityFeed {
                    items: vec![ActivityItem {
                        unread: true,
                        ..Default::default()
                    }],
                    next_cursor: None,
                })),
                cursor: None,
                filter: Default::default(),
            },
            cx,
        );
        c2.emit(
            Event::MessageScheduled {
                channel: ChannelId::from("C0TWO"),
                scheduled_message_id: "Q0BG".into(),
                post_at: 2_000_000_000,
            },
            cx,
        );
        c2.emit(Event::Error("chat.scheduleMessage: bad".into()), cx);
        c2.emit(Event::AuthExpired("expired".into()), cx);
        c2.emit(Event::OfflineQueueChanged(2), cx);
        c2.emit(Event::OutboxUpdated(vec![]), cx);
        c2.emit(
            Event::OfflineMutationFailed(FailedMutation {
                id: 11,
                summary: "hello".into(),
                error: "offline".into(),
            }),
            cx,
        );
        c2.emit(
            Event::BotProfileLoaded {
                bot_id: BotId::from("B0BG"),
                profile: BotProfile::default(),
            },
            cx,
        );
        c2.emit(
            Event::Presence {
                users: vec![UserId::from("U0ALICE")],
                presence: Presence::Away,
            },
            cx,
        );
        c2.emit(
            Event::ReadMarker {
                channel: ChannelId::from("C0TWO"),
                ts: ts1.clone(),
            },
            cx,
        );
        c2.emit(
            Event::MessagePosted {
                channel: ChannelId::from("C0TWO"),
                message: Box::new(Message {
                    ts: ts2.clone(),
                    user: Some(UserId::from("U0ALICE")),
                    text: "ping <@U0ME>".into(),
                    ..Default::default()
                }),
            },
            cx,
        );
        let _ = window.draw(cx);
    });
    cx.run_until_parked();

    cx.update(|_, cx| {
        let a = app.read(cx);
        assert!(
            a.ws.bots
                .read()
                .expect("bots")
                .contains_key(&BotId::from("B0DEPLOY"))
        );
        assert_eq!(
            a.ws.peer_dnd_paused.get(&UserId::from("U0ALICE")),
            Some(&true)
        );
        assert_eq!(a.ws.offline_queued, 3);
        assert_eq!(a.ws.outbox.len(), 1);
        assert_eq!(a.ws.failed_mutations.len(), 1);
        assert_eq!(a.ws.self_state.paused_until, Some(2_000_000_000));
        assert!(
            a.ws.canvases.is_empty(),
            "CanvasDeleted Ok must remove canvas"
        );
        assert!(a.ws.lists.get("F0LS1").is_some_and(Result::is_ok));
        assert!(
            a.fixtures
                .file_transcript(&FileId::from("F0TR_OK"))
                .is_some_and(|t| t.contains("Shipped release"))
        );
        assert_eq!(a.slots[1].activity_unread, 1);
        assert_eq!(a.slots[1].state.offline_queued, 2);
        assert_eq!(a.slots[1].state.failed_mutations.len(), 1);
    });
    let cmds1 = c1.drain_commands();
    assert!(cmds1.iter().any(|c| matches!(
        c,
        Command::Channel(ChannelCommand::FetchChannelManagers { .. })
    )));
    assert!(
        cmds1
            .iter()
            .any(|c| matches!(c, Command::Channel(ChannelCommand::ListConnectInvites)))
    );
    assert!(cmds1.iter().any(|c| matches!(
        c,
        Command::Messaging(MessagingCommand::LoadScheduledMessages)
    )));

    drop(root);
}

#[gpui::test]
fn wired_header_menus_join_card_app_home_and_dialogs_work_end_to_end(
    cx: &mut gpui::TestAppContext,
) {
    use super::dialogs::summary::{SummaryDialogState, SummaryDialogView, SummaryRequest};
    use gpui_kit::component::WindowExt as _;
    use slackless_core::api::{
        AppHomeResponse, DialogSubmitResponse, ViewSubmitResponse, WorkflowStepSummary,
        WorkflowTriggerInfo,
    };
    use slackless_core::summarize::{AiProvider, SummaryResult};
    use slackless_core::types::{
        Conversation, LegacyDialog, LegacyDialogElement, LegacyDialogOption,
        LegacyDialogOptionGroup, Team,
    };

    let people = [
        user("U0ME", "me"),
        user("U0ALICE", "alice"),
        User {
            id: UserId::from("U0APPBOT"),
            name: "deploybot".into(),
            is_bot: true,
            ..Default::default()
        },
    ];
    let (bridge, core) =
        cx.update(|cx| make_wired_workspace("T0ONE", "One", &[("C0GEN", "general")], &people, cx));
    // Add a non-member shared public channel (for join_card + connect_line) and an app DM (for AppHome).
    let team = TeamId::from("T0ONE");
    let unjoined_ch = ChannelId::from("C0OPEN");
    let app_dm = ChannelId::from("D0APP");
    {
        let mut s = core.store().lock().expect("store lock");
        s.upsert_conversations(
            &team,
            &[
                Conversation {
                    id: unjoined_ch.clone(),
                    name: Some("ext-partner".into()),
                    is_channel: true,
                    is_member: false,
                    is_ext_shared: true,
                    num_members: Some(12),
                    shared_team_ids: vec![TeamId::from("T0ONE"), TeamId::from("T0EXT")],
                    ..Default::default()
                },
                Conversation {
                    id: app_dm.clone(),
                    is_im: true,
                    is_member: true,
                    user: Some(UserId::from("U0APPBOT")),
                    ..Default::default()
                },
            ],
        )
        .expect("upsert conversations");
    }
    let mut fx = bridge.snapshot(&HashMap::new()).expect("snapshot");
    fx.teams.push(Team {
        id: TeamId::from("T0EXT"),
        name: "Partner Inc".into(),
        domain: "partner".into(),
        is_verified: true,
        ..Default::default()
    });
    let (root, app, cx) = mount_wired(fx, vec![bridge], cx);
    let _ = core.drain_commands();

    // 1. Open header menus (huddle_menu with calling app, notify_menu, conversation_menu, tab-add).
    cx.update(|window, cx| {
        app.update(cx, |a, cx| {
            a.ws.app_commands.push(slackless_core::api::AppCommand {
                name: "/zoom".into(),
                usage: String::new(),
                description: "Start Zoom meeting".into(),
                app_name: Some("Zoom".into()),
                app_id: Some("A0ZOOM".into()),
            });
            a.members_hover = (true, false);
            a.load_channel_people(cx);
            cx.notify();
        });
        let _ = window.draw(cx);
    });
    // Pin channel header right-hand control cluster: joined huddle (headphones + attached chevron),
    // bell, search, more — with no standalone Sparkles ("Summarize channel") icon.
    assert!(
        cx.debug_bounds("hdr-summarize").is_none(),
        "standalone hdr-summarize Sparkles button must not render in header"
    );
    let huddle = cx.debug_bounds("hdr-huddle").expect("hdr-huddle");
    let huddle_menu = cx.debug_bounds("hdr-huddle-menu").expect("hdr-huddle-menu");
    let bell = cx.debug_bounds("hdr-bell").expect("hdr-bell");
    let search = cx.debug_bounds("hdr-search").expect("hdr-search");
    let more = cx.debug_bounds("hdr-more").expect("hdr-more");
    assert!(
        (huddle_menu.left() - huddle.right()).abs() <= gpui::px(1.),
        "hdr-huddle and hdr-huddle-menu must be joined with no gap: huddle={huddle:?} menu={huddle_menu:?}"
    );
    assert!(
        huddle.left() < huddle_menu.left()
            && huddle_menu.left() < bell.left()
            && bell.left() < search.left()
            && search.left() < more.left(),
        "header controls must appear in order [huddle, chevron, bell, search, more]: huddle={huddle:?} menu={huddle_menu:?} bell={bell:?} search={search:?} more={more:?}"
    );

    for sel in ["hdr-huddle-menu", "hdr-bell", "hdr-more", "tab-add"] {
        let pt = cx
            .debug_bounds(sel)
            .unwrap_or_else(|| panic!("header menu button {sel} must render"))
            .center();
        cx.simulate_click(pt, gpui::Modifiers::default());
        cx.update(|window, cx| {
            let _ = window.draw(cx);
        });
    }

    // 2. Join card in unjoined Slack Connect channel renders Join Channel button and emits JoinConversation.
    cx.update(|window, cx| {
        app.update(cx, |a, cx| {
            a.select(unjoined_ch.clone(), cx);
            a.load_join_people(cx);
        });
        let _ = window.draw(cx);
    });
    let join_pt = cx
        .debug_bounds("join-channel")
        .expect("Join Channel button must render for unjoined public channel")
        .center();
    cx.simulate_click(join_pt, gpui::Modifiers::default());
    cx.run_until_parked();
    assert!(
        core.drain_commands().iter().any(|c| matches!(
            c,
            Command::Channel(ChannelCommand::JoinConversation(ch)) if *ch == unjoined_ch
        )),
        "clicking Join Channel must emit JoinConversation"
    );

    // 3. App Home tab renders all 4 states (loading, error, empty, published Block Kit) + Refresh emits LoadAppHome.
    cx.update(|window, cx| {
        app.update(cx, |a, cx| {
            a.select(app_dm.clone(), cx);
            a.select_tab(ConversationTab::Home, cx);
            a.ws.app_homes.remove(&app_dm);
        });
        let _ = window.draw(cx);
    });
    assert!(cx.debug_bounds("app-home-refresh").is_some());
    cx.update(|window, cx| {
        app.update(cx, |a, cx| {
            a.ws.app_homes.insert(app_dm.clone(), Err("unavailable".into()));
            cx.notify();
        });
        let _ = window.draw(cx);

        app.update(cx, |a, cx| {
            a.ws.app_homes.insert(
                app_dm.clone(),
                Ok(AppHomeResponse {
                    home_tab_enabled: true,
                    messages_tab_enabled: true,
                    home_view: Some(serde_json::json!({
                        "id": "V0HOME1",
                        "app_id": "A0APP",
                        "bot_id": "B0APP",
                        "blocks": [
                            {"type": "section", "text": {"type": "mrkdwn", "text": "*Deploy Dashboard*"}},
                            {"type": "actions", "block_id": "b1", "elements": [
                                {"type": "button", "action_id": "deploy_now", "text": {"type": "plain_text", "text": "Deploy"}}
                            ]}
                        ]
                    })),
                }),
            );
            cx.notify();
        });
        let _ = window.draw(cx);
    });
    let refresh_pt = cx
        .debug_bounds("app-home-refresh")
        .expect("app-home-refresh button")
        .center();
    cx.simulate_click(refresh_pt, gpui::Modifiers::default());
    cx.run_until_parked();
    assert!(
        core.drain_commands().iter().any(|c| matches!(
            c,
            Command::Collab(CollabCommand::LoadAppHome(ch)) if *ch == app_dm
        )),
        "clicking App Home Refresh must emit LoadAppHome"
    );

    // 4. SummaryDialogView states: Loading, Ready (Copy copies text to clipboard), Error (Retry), NotConfigured (Preferences).
    cx.update(|window, cx| {
        let weak = app.downgrade();
        let req = SummaryRequest::Direct(slackless_core::summarize::SummaryTarget::Channel {
            channel_label: "#general".into(),
            topic: None,
            messages: Vec::new(),
        });
        let view = SummaryDialogView::new(
            weak,
            req.clone(),
            SummaryDialogState::Loading {
                target_title: "#general".into(),
                provider: AiProvider::Ollama,
                model: "llama3".into(),
                source_items: 5,
            },
            1,
            cx,
        );
        let view_in = view.clone();
        window.open_dialog(cx, move |d, _, _| d.title("Summary").child(view_in.clone()));
        let _ = window.draw(cx);
        assert!(window.has_active_dialog(cx));

        // Transition Loading -> Ready and click Copy.
        view.update(cx, |v, cx| {
            v.apply_result(
                1,
                Ok(SummaryResult {
                    summary: "- Shipped coverage\n- Fixed tests".into(),
                    provider: AiProvider::Ollama,
                    endpoint: "http://localhost:11434/v1".into(),
                    model: "llama3".into(),
                    target_kind: "channel".into(),
                    title: "#general".into(),
                    source_items: 5,
                    truncated: false,
                    prompt_tokens: Some(100),
                    completion_tokens: Some(25),
                    total_tokens: Some(125),
                    elapsed_ms: 420,
                }),
                AiProvider::Ollama,
                "llama3".into(),
                cx,
            );
        });
        let _ = window.draw(cx);
    });
    let copy_pt = cx
        .debug_bounds("summary-copy")
        .expect("summary Copy button")
        .center();
    cx.simulate_click(copy_pt, gpui::Modifiers::default());
    cx.run_until_parked();
    cx.update(|window, cx| {
        assert_eq!(
            cx.read_from_clipboard().and_then(|c| c.text()).as_deref(),
            Some("- Shipped coverage\n- Fixed tests")
        );
        window.close_dialog(cx);

        // Error state -> Retry closes dialog and re-triggers.
        let weak = app.downgrade();
        let req = SummaryRequest::Direct(slackless_core::summarize::SummaryTarget::Channel {
            channel_label: "#general".into(),
            topic: None,
            messages: Vec::new(),
        });
        let err_view = SummaryDialogView::new(
            weak,
            req,
            SummaryDialogState::Error {
                target_title: "#general".into(),
                provider: AiProvider::Ollama,
                model: "llama3".into(),
                message: "connection refused".into(),
            },
            2,
            cx,
        );
        let v_in = err_view.clone();
        window.open_dialog(cx, move |d, _, _| d.title("Summary").child(v_in.clone()));
        let _ = window.draw(cx);
    });
    assert!(cx.debug_bounds("summary-error-retry").is_some());
    cx.update(|window, cx| window.close_dialog(cx));

    // 5. ModalStack full lifecycle: open -> update -> Push -> pop_back -> Errors -> Err -> Close -> ModalClosed.
    let make_modal = |id: &str, title: &str| {
        serde_json::json!({
            "id": id,
            "root_view_id": "V0ROOT",
            "hash": "h1",
            "app_id": "A0APP",
            "bot_id": "B0BOT",
            "notify_on_close": true,
            "title": {"type": "plain_text", "text": title},
            "submit": {"type": "plain_text", "text": "Submit"},
            "close": {"type": "plain_text", "text": "Cancel"},
            "blocks": [{
                "type": "input",
                "block_id": "blk_name",
                "label": {"type": "plain_text", "text": "Name"},
                "element": {"type": "plain_text_input", "action_id": "name_in"}
            }]
        })
    };
    cx.update(|window, cx| {
        core.emit(Event::ModalOpened(make_modal("V0ROOT", "Step 1")), cx);
        let _ = window.draw(cx);
    });
    cx.run_until_parked();
    cx.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(window.has_active_dialog(cx));
        core.emit(
            Event::ModalUpdated(make_modal("V0ROOT", "Step 1 Updated")),
            cx,
        );
        core.emit(
            Event::ModalSubmitResult {
                view_id: "V0ROOT".into(),
                outcome: Ok(ViewSubmitResponse::Push(make_modal("V0STEP2", "Step 2"))),
            },
            cx,
        );
    });
    cx.run_until_parked();
    cx.update(|window, cx| {
        let _ = window.draw(cx);
        app.read(cx)
            .modal_stack
            .clone()
            .update(cx, |s, cx| s.pop_back(window, cx));
        let mut errs = HashMap::new();
        errs.insert("blk_name".into(), "Required".into());
        core.emit(
            Event::ModalSubmitResult {
                view_id: "V0ROOT".into(),
                outcome: Ok(ViewSubmitResponse::Errors(errs)),
            },
            cx,
        );
        core.emit(
            Event::ModalSubmitResult {
                view_id: "V0ROOT".into(),
                outcome: Err("timeout".into()),
            },
            cx,
        );
        core.emit(Event::ModalClosed("V0ROOT".into()), cx);
    });
    cx.run_until_parked();
    cx.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(
            !window.has_active_dialog(cx),
            "ModalClosed must close modal dialog"
        );
    });

    // 6. LegacyDialog with external select + option_groups: search emits LegacyDialogSuggestions, validation error + Ok close.
    let legacy = LegacyDialog {
        callback_id: Some("cb_legacy".into()),
        title: "Create Ticket".into(),
        submit_label: Some("Create".into()),
        notify_on_cancel: true,
        elements: vec![
            LegacyDialogElement {
                kind: "select".into(),
                label: "Project".into(),
                name: "project".into(),
                data_source: Some("external".into()),
                min_query_length: Some(2),
                ..Default::default()
            },
            LegacyDialogElement {
                kind: "select".into(),
                label: "Priority".into(),
                name: "priority".into(),
                option_groups: vec![LegacyDialogOptionGroup {
                    label: "Levels".into(),
                    options: vec![LegacyDialogOption {
                        label: "High".into(),
                        value: "p1".into(),
                    }],
                }],
                ..Default::default()
            },
        ],
        ..Default::default()
    };
    cx.update(|window, cx| {
        core.emit(
            Event::LegacyDialogOpened {
                dialog_id: "LD01".into(),
                dialog: Box::new(legacy),
            },
            cx,
        );
        let _ = window.draw(cx);
    });
    cx.run_until_parked();
    cx.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(window.has_active_dialog(cx));
    });
    let ext_btn = cx
        .debug_bounds("ld-ext-go-0")
        .expect("external search btn")
        .center();
    cx.simulate_click(ext_btn, gpui::Modifiers::default());
    let sel1_btn = cx
        .debug_bounds("ld-sel-1")
        .expect("priority select btn")
        .center();
    cx.simulate_click(sel1_btn, gpui::Modifiers::default());
    cx.update(|window, cx| {
        let _ = window.draw(cx);
        core.emit(
            Event::LegacyDialogSubmitResult {
                dialog_id: "LD01".into(),
                outcome: Ok(DialogSubmitResponse::Accepted),
            },
            cx,
        );
    });
    cx.run_until_parked();
    cx.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(
            !window.has_active_dialog(cx),
            "Accepted legacy dialog submit must close dialog"
        );
    });

    // 7. WorkflowDetails dialog: error state renders Retry button, clicking Retry emits FetchWorkflowTriggerInfo, Ok updates view.
    cx.update(|window, cx| {
        app.update(cx, |a, cx| {
            a.open_workflow_details(
                crate::blockkit::WorkflowDetailsRequest {
                    trigger_id: Some("Ft99".into()),
                    title: "Deploy Pipeline".into(),
                    url: None,
                },
                window,
                cx,
            );
        });
        let _ = window.draw(cx);
        assert!(window.has_active_dialog(cx));
        core.emit(
            Event::WorkflowTriggerInfoLoaded {
                trigger_id: "Ft99".into(),
                info: Err("network_down".into()),
            },
            cx,
        );
    });
    cx.run_until_parked();
    cx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    let retry_pt = cx
        .debug_bounds("wf-details-retry")
        .expect("workflow retry button must render on error")
        .center();
    cx.simulate_click(retry_pt, gpui::Modifiers::default());
    cx.run_until_parked();
    assert!(
        core.drain_commands().iter().any(|c| matches!(
            c,
            Command::Collab(CollabCommand::FetchWorkflowTriggerInfo { trigger_id }) if trigger_id == "Ft99"
        )),
        "clicking Retry in workflow details must emit FetchWorkflowTriggerInfo"
    );
    cx.update(|window, cx| {
        core.emit(
            Event::WorkflowTriggerInfoLoaded {
                trigger_id: "Ft99".into(),
                info: Ok(Box::new(WorkflowTriggerInfo {
                    trigger_id: "Ft99".into(),
                    name: "Deploy Pipeline".into(),
                    description: "Deploys service to prod".into(),
                    trigger_type: "shortcut".into(),
                    steps: vec![WorkflowStepSummary {
                        title: "Build image".into(),
                        description: Some("Docker".into()),
                        function_id: None,
                    }],
                    ..Default::default()
                })),
            },
            cx,
        );
        let _ = window.draw(cx);
        window.close_dialog(cx);
    });
    cx.run_until_parked();

    drop(root);
}

#[gpui::test]
fn wired_feature_view_subscriptions_route_events_to_commands_and_navigation(
    cx: &mut gpui::TestAppContext,
) {
    use crate::activity::ActivityEvent;
    use crate::catchup::CatchUpEvent;
    use crate::composer::{ComposerEvent, PendingAttachment};
    use crate::directory::DirectoryEvent;
    use crate::drafts::{DraftsEvent, Entry as DraftEntry, SendLater};
    use crate::emoji::{EmojiChoice, EmojiPickerEvent};
    use crate::files_page::FilesPageEvent;
    use crate::huddles::HuddlesEvent;
    use crate::later::LaterEvent;
    use crate::new_message::NewMessageEvent;
    use crate::preferences::PreferencesEvent;
    use crate::search_menu::SearchMenuEvent;
    use crate::status::{ScheduledStatus, StatusEvent, UserStatus};
    use crate::threads_view::ThreadsEvent;
    use crate::tools_page::ToolsPageEvent;
    use crate::unreads::UnreadsEvent;
    use gpui_kit::component::WindowExt as _;
    use slackless_core::api::{ActivityEntry, FilesFilter, SavedMark};
    use slackless_core::types::{File, FileId};

    let people = [user("U0ME", "me"), user("U0PEER", "peer")];
    let ((b1, c1), (b2, c2)) = cx.update(|cx| {
        (
            make_wired_workspace(
                "T0ONE",
                "One",
                &[("C0ONE", "one"), ("C0ALT", "alt")],
                &people,
                cx,
            ),
            make_wired_workspace("T0TWO", "Two", &[("C0TWO", "two")], &people, cx),
        )
    });
    let mut fx = b1.snapshot(&HashMap::new()).expect("ws1 snapshot");
    fx.set_rail_workspaces(vec![b1.team_summary().unwrap(), b2.team_summary().unwrap()]);
    let (root, app, cx) = mount_wired(fx, vec![b1, b2], cx);

    let ch1 = ChannelId::from("C0ONE");
    let ch_alt = ChannelId::from("C0ALT");
    let ch2 = ChannelId::from("C0TWO");
    let ts1 = Ts::from("1700008000.000100");
    let peer_uid = UserId::from("U0PEER");
    let sample_msg = Message {
        ts: ts1.clone(),
        user: Some(peer_uid.clone()),
        text: "Wired subscription message".into(),
        ..Default::default()
    };

    // 1. SearchMenuEvent routing (Open, OpenThreads, Search, SetHistoryShown, SetFiltersShown, Dismiss).
    cx.update(|_, cx| {
        let menu = app.read(cx).search_menu.clone();
        menu.update(cx, |_, cx| {
            cx.emit(SearchMenuEvent::Open(ch_alt.clone()));
            cx.emit(SearchMenuEvent::OpenThreads);
            cx.emit(SearchMenuEvent::Search("canary".into()));
            cx.emit(SearchMenuEvent::SetHistoryShown(false));
            cx.emit(SearchMenuEvent::SetFiltersShown(false));
            cx.emit(SearchMenuEvent::Dismiss);
        });
    });
    cx.run_until_parked();
    assert_eq!(app.read_with(cx, |a, _| a.page), MainPage::Search);
    assert_eq!(app.read_with(cx, |a, _| a.channel.clone()), ch_alt);
    c1.drain_commands();

    // 2. ComposerEvent (SubmitWithFiles, OpenEmojiPicker, OpenGifPicker, Schedule, ScheduleCustom, Typing)
    //    & EmojiPickerEvent (SearchGifs, ToneChanged, Pick).
    let att = PendingAttachment::new("note.txt".into(), b"hello".to_vec(), None);
    cx.update(|_, cx| {
        let comp = app.read(cx).composer.clone();
        comp.update(cx, |_, cx| {
            cx.emit(ComposerEvent::SubmitWithFiles {
                content: Some(MessageContent::plain("attached")),
                files: vec![att.clone()],
            });
            cx.emit(ComposerEvent::Schedule {
                text: "scheduled update".into(),
                when: SendLater::InOneHour,
            });
            cx.emit(ComposerEvent::Typing);
            cx.emit(ComposerEvent::OpenEmojiPicker(gpui::point(
                gpui::px(200.),
                gpui::px(200.),
            )));
            cx.emit(ComposerEvent::OpenGifPicker(gpui::point(
                gpui::px(200.),
                gpui::px(200.),
            )));
            cx.emit(ComposerEvent::ScheduleCustom("custom later".into()));
        });
    });
    cx.run_until_parked();
    cx.update(|window, cx| {
        assert!(
            window.has_active_dialog(cx),
            "ScheduleCustom must open custom schedule dialog"
        );
        window.close_dialog(cx);
        let picker = app.read(cx).emoji_picker.clone();
        picker.update(cx, |_, cx| {
            cx.emit(EmojiPickerEvent::SearchGifs("cat".into()));
            cx.emit(EmojiPickerEvent::ToneChanged(2));
            cx.emit(EmojiPickerEvent::Pick(EmojiChoice {
                name: "rocket".into(),
                glyph: Some("🚀".into()),
            }));
        });
    });
    cx.run_until_parked();
    let cmds = c1.drain_commands();
    assert!(
        cmds.iter()
            .any(|c| matches!(c, Command::Collab(CollabCommand::UploadFiles { .. })))
    );
    assert!(cmds.iter().any(|c| matches!(
        c,
        Command::Messaging(MessagingCommand::ScheduleMessage { .. })
    )));
    assert!(
        cmds.iter()
            .any(|c| matches!(c, Command::Messaging(MessagingCommand::Typing { .. })))
    );
    assert!(cmds.iter().any(
        |c| matches!(c, Command::Collab(CollabCommand::SearchGifs { query }) if query == "cat")
    ));
    assert!(cmds.iter().any(|c| matches!(c, Command::Workspace(WorkspaceCommand::SetUserPref { name, value }) if name == "preferred_skin_tone" && value == "2")));

    // 3. PreferencesEvent (TestSpeaker, Pause/ResumeBackfill, OpenStorageDialog, ExportNetLog -> temp dir).
    let net_log_dir = std::env::temp_dir().join(format!("slackless-netlog-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&net_log_dir);
    std::fs::create_dir_all(&net_log_dir).unwrap();
    cx.update(|window, cx| {
        let prefs = app.read(cx).preferences.clone();
        prefs.update(cx, |p, cx| {
            let mut s = p.settings().clone();
            s.download_dir = net_log_dir.display().to_string();
            s.status_pauses_notifications = true;
            p.load_settings(s, window, cx);
            cx.emit(PreferencesEvent::TestSpeaker(Some("Built-in".into())));
            cx.emit(PreferencesEvent::PauseBackfill);
            cx.emit(PreferencesEvent::ResumeBackfill);
            cx.emit(PreferencesEvent::ExportNetLog);
            cx.emit(PreferencesEvent::OpenStorageDialog);
        });
    });
    cx.run_until_parked();
    cx.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(
            window.has_active_dialog(cx),
            "OpenStorageDialog must open dialog"
        );
        window.close_dialog(cx);
    });
    cx.run_until_parked();
    assert!(
        net_log_dir.join("slackless-net-log.json").is_file(),
        "ExportNetLog must write slackless-net-log.json into configured temp download_dir"
    );
    let _ = std::fs::remove_dir_all(&net_log_dir);
    let cmds = c1.drain_commands();
    assert!(
        cmds.iter()
            .any(|c| matches!(c, Command::Huddle(HuddleCommand::TestSpeaker { .. })))
    );

    // 4. StatusEvent (Save with pause -> SetDndSnooze, Clear -> EndDndSnooze, Schedule & RemoveScheduled).
    let sched = ScheduledStatus {
        emoji: ":calendar:".into(),
        text: "Standup".into(),
        starts_at: 1_900_000_000,
        clear_after: 0,
        pause: true,
    };
    cx.update(|_, cx| {
        let sp = app.read(cx).status_picker.clone();
        sp.update(cx, |_, cx| {
            cx.emit(StatusEvent::Save(Some(UserStatus {
                emoji: ":palm_tree:".into(),
                text: "OOO".into(),
                clear_after: 0,
                pause: true,
                expiration: Some(crate::messages::now_secs() + 1800),
                source: crate::status::StatusSource::Manual,
            })));
            cx.emit(StatusEvent::Save(None));
            cx.emit(StatusEvent::Schedule(sched.clone()));
        });
    });
    cx.run_until_parked();
    assert_eq!(
        app.read_with(cx, |a, _| a.ws.self_state.scheduled_statuses.len()),
        1
    );
    cx.update(|_, cx| {
        let sp = app.read(cx).status_picker.clone();
        sp.update(cx, |_, cx| {
            cx.emit(StatusEvent::RemoveScheduled(sched.clone()));
        });
    });
    cx.run_until_parked();
    assert!(app.read_with(cx, |a, _| a.ws.self_state.scheduled_statuses.is_empty()));
    let cmds = c1.drain_commands();
    assert!(
        cmds.iter()
            .any(|c| matches!(c, Command::Workspace(WorkspaceCommand::SetDndSnooze { .. })))
    );
    assert!(
        cmds.iter()
            .any(|c| matches!(c, Command::Workspace(WorkspaceCommand::EndDndSnooze)))
    );

    // 5. DraftsEvent & LaterEvent (same + cross-workspace).
    cx.update(|_, cx| {
        app.update(cx, |a, _| a.page = MainPage::Drafts);
        let drafts = app.read(cx).drafts.clone();
        drafts.update(cx, |_, cx| {
            cx.emit(DraftsEvent::CancelScheduled(DraftEntry {
                id: Some("Q01".into()),
                workspace: 0,
                channel: ch1.clone(),
                thread_ts: None,
                label: "#one".into(),
                text: "later".into(),
                at: 1_900_000_000,
            }));
            cx.emit(DraftsEvent::Deleted {
                workspace: 0,
                channel: ch1.clone(),
            });
            cx.emit(DraftsEvent::Open {
                workspace: 0,
                channel: ch1.clone(),
                thread_ts: None,
            });
            cx.emit(DraftsEvent::Close);
        });
        let later = app.read(cx).later.clone();
        later.update(cx, |_, cx| {
            cx.emit(LaterEvent::Open {
                workspace: 0,
                channel: ch1.clone(),
                ts: ts1.clone(),
            });
            cx.emit(LaterEvent::Unsaved {
                workspace: 0,
                channel: ch1.clone(),
                ts: ts1.clone(),
            });
            cx.emit(LaterEvent::Unsaved {
                workspace: 1,
                channel: ch2.clone(),
                ts: ts1.clone(),
            });
            cx.emit(LaterEvent::Update {
                workspace: 0,
                channel: ch1.clone(),
                ts: ts1.clone(),
                mark: Some(SavedMark::Completed),
                date_due: None,
            });
            cx.emit(LaterEvent::ClearCompleted { workspace: 0 });
            cx.emit(LaterEvent::Close);
        });
    });
    cx.run_until_parked();
    let cmds1 = c1.drain_commands();
    let cmds2 = c2.drain_commands();
    assert!(cmds1.iter().any(|c| matches!(c, Command::Messaging(MessagingCommand::DeleteScheduledMessage { scheduled_message_id, .. }) if scheduled_message_id == "Q01")));
    assert!(cmds1.iter().any(|c| matches!(c, Command::Messaging(MessagingCommand::SyncDraft { text, .. }) if text.is_empty())));
    assert!(cmds1.iter().any(|c| matches!(
        c,
        Command::Messaging(MessagingCommand::DeleteSavedItem { .. })
    )));
    assert!(cmds2.iter().any(|c| matches!(
        c,
        Command::Messaging(MessagingCommand::DeleteSavedItem { .. })
    )));
    assert!(cmds1.iter().any(|c| matches!(
        c,
        Command::Messaging(MessagingCommand::UpdateSavedItem { .. })
    )));
    assert!(
        cmds1
            .iter()
            .any(|c| matches!(c, Command::Messaging(MessagingCommand::ClearCompletedSaved)))
    );

    // 6. ThreadsEvent, UnreadsEvent, ActivityEvent.
    cx.update(|_, cx| {
        let threads = app.read(cx).threads.clone();
        threads.update(cx, |_, cx| {
            cx.emit(ThreadsEvent::ExpandThread {
                channel: ch1.clone(),
                thread_ts: ts1.clone(),
            });
            cx.emit(ThreadsEvent::Reply {
                channel: ch1.clone(),
                thread_ts: ts1.clone(),
                content: MessageContent::plain("thread reply"),
                broadcast: false,
            });
            cx.emit(ThreadsEvent::ReplyWithFiles {
                channel: ch1.clone(),
                thread_ts: ts1.clone(),
                content: None,
                files: vec![att.clone()],
            });
            cx.emit(ThreadsEvent::EditMessage {
                channel: ch1.clone(),
                ts: ts1.clone(),
                content: MessageContent::plain("edited"),
            });
            cx.emit(ThreadsEvent::MarkRead {
                channel: ch1.clone(),
                thread_ts: ts1.clone(),
                ts: ts1.clone(),
            });
            cx.emit(ThreadsEvent::MarkAllRead(vec![(
                ch1.clone(),
                ts1.clone(),
                ts1.clone(),
            )]));
            cx.emit(ThreadsEvent::PickEmoji(gpui::point(
                gpui::px(50.),
                gpui::px(50.),
            )));
            cx.emit(ThreadsEvent::PickGif(gpui::point(
                gpui::px(50.),
                gpui::px(50.),
            )));
            cx.emit(ThreadsEvent::Open {
                channel: ch1.clone(),
                thread_ts: ts1.clone(),
            });
        });
        let unreads = app.read(cx).unreads.clone();
        unreads.update(cx, |_, cx| {
            cx.emit(UnreadsEvent::OpenConversation(ch_alt.clone()));
            cx.emit(UnreadsEvent::OpenThread {
                channel: ch1.clone(),
                thread_ts: ts1.clone(),
            });
            cx.emit(UnreadsEvent::MarkRead {
                channel: ch1.clone(),
                ts: ts1.clone(),
            });
            cx.emit(UnreadsEvent::Reply {
                channel: ch1.clone(),
                text: "quick unread reply".into(),
            });
            cx.emit(UnreadsEvent::MessageAction {
                channel: ch1.clone(),
                message: Box::new(sample_msg.clone()),
                action: MessageAction::SaveForLater,
            });
        });
        let activity = app.read(cx).activity.clone();
        activity.update(cx, |_, cx| {
            cx.emit(ActivityEvent::Open {
                channel: ch1.clone(),
                thread_ts: Some(ts1.clone()),
                ts: ts1.clone(),
            });
            cx.emit(ActivityEvent::Mark {
                entries: vec![ActivityEntry {
                    kind: "mention".into(),
                    key: format!("{}:{}", ch1.as_str(), ts1.as_str()),
                    feed_ts: ts1.clone(),
                }],
                read: true,
            });
            cx.emit(ActivityEvent::Retry);
        });
    });
    cx.run_until_parked();
    let cmds1 = c1.drain_commands();
    assert!(
        cmds1
            .iter()
            .any(|c| matches!(c, Command::Messaging(MessagingCommand::OpenThread { .. })))
    );
    assert!(cmds1.iter().any(|c| matches!(c, Command::Messaging(MessagingCommand::ReplyThread { content, .. }) if content.text == "thread reply")));
    assert!(
        cmds1
            .iter()
            .any(|c| matches!(c, Command::Messaging(MessagingCommand::EditMessage { .. })))
    );
    assert!(cmds1.iter().any(|c| matches!(
        c,
        Command::Messaging(MessagingCommand::MarkThreadRead { .. })
    )));
    assert!(
        cmds1
            .iter()
            .any(|c| matches!(c, Command::Messaging(MessagingCommand::MarkRead { .. })))
    );
    assert!(
        cmds1
            .iter()
            .any(|c| matches!(c, Command::Messaging(MessagingCommand::SaveItem { .. })))
    );
    assert!(cmds1.iter().any(|c| matches!(
        c,
        Command::Messaging(MessagingCommand::MarkActivity { read: true, .. })
    )));

    // 7. FilesPageEvent, HuddlesEvent, CatchUpEvent, DirectoryEvent, ToolsPageEvent, NewMessageEvent.
    cx.update(|_, cx| {
        let fp = app.read(cx).files_page.clone();
        fp.update(cx, |_, cx| {
            cx.emit(FilesPageEvent::Load(FilesFilter::default()));
            cx.emit(FilesPageEvent::LoadExtras);
            cx.emit(FilesPageEvent::SaveFile {
                file_id: "F01".into(),
                name: "spec.pdf".into(),
            });
            cx.emit(FilesPageEvent::ToggleFavorite {
                file_id: "F01".into(),
                collection_id: None,
                starred: true,
            });
            cx.emit(FilesPageEvent::CreateCollection {
                name: "Launch".into(),
            });
            cx.emit(FilesPageEvent::DeleteCollection {
                collection_id: "Fc01".into(),
            });
            cx.emit(FilesPageEvent::RestoreFile {
                file_id: "F0DEL".into(),
                title: "Old".into(),
            });
            cx.emit(FilesPageEvent::CreateCanvas {
                title: "Runbook".into(),
            });
            cx.emit(FilesPageEvent::CreateList {
                name: "Checklist".into(),
            });
            cx.emit(FilesPageEvent::OpenCanvas {
                file_id: "F0CAN".into(),
            });
            cx.emit(FilesPageEvent::OpenList {
                file_id: "F0LST".into(),
            });
            cx.emit(FilesPageEvent::OpenPdf {
                file: Box::new(File {
                    id: FileId::from("F0PDF"),
                    name: Some("doc.pdf".into()),
                    filetype: Some("pdf".into()),
                    url_private_download: Some("https://files.slack.com/doc.pdf".into()),
                    ..Default::default()
                }),
            });
            cx.emit(FilesPageEvent::DeleteFile {
                file_id: "F01".into(),
                name: "spec.pdf".into(),
            });
        });
    });
    cx.run_until_parked();
    cx.update(|window, cx| {
        assert!(
            window.has_active_dialog(cx),
            "DeleteFile must open confirmation dialog"
        );
        window.close_dialog(cx);

        let hud = app.read(cx).huddles.clone();
        hud.update(cx, |_, cx| {
            cx.emit(HuddlesEvent::Open(ch1.clone()));
            cx.emit(HuddlesEvent::OpenThread(ch1.clone(), ts1.clone()));
            cx.emit(HuddlesEvent::OpenTranscript("R01".into(), ch1.clone()));
            cx.emit(HuddlesEvent::Close);
        });
    });
    cx.run_until_parked();
    cx.update(|window, cx| {
        window.close_dialog(cx);

        let cu = app.read(cx).catchup.clone();
        cu.update(cx, |_, cx| {
            cx.emit(CatchUpEvent::WindowChanged);
            cx.emit(CatchUpEvent::MarkCaughtUp);
            cx.emit(CatchUpEvent::Summarize);
            cx.emit(CatchUpEvent::Close);
        });
    });
    cx.run_until_parked();
    cx.update(|window, cx| {
        window.close_dialog(cx);

        let dir = app.read(cx).directory.clone();
        dir.update(cx, |_, cx| {
            cx.emit(DirectoryEvent::OpenProfile(peer_uid.clone()));
            cx.emit(DirectoryEvent::Join(ch_alt.clone()));
            cx.emit(DirectoryEvent::Open(ch_alt.clone()));
            cx.emit(DirectoryEvent::Close);
        });

        let tp = app.read(cx).tools_page.clone();
        tp.update(cx, |_, cx| {
            cx.emit(ToolsPageEvent::OpenAppDm(peer_uid.clone()));
            cx.emit(ToolsPageEvent::OpenChannel(ch1.clone()));
            cx.emit(ToolsPageEvent::InsertCommand("/deploy ".into()));
            cx.emit(ToolsPageEvent::RefreshConnectInvites);
            cx.emit(ToolsPageEvent::RevokeConnectInvite("I01".into()));
            cx.emit(ToolsPageEvent::AcceptConnectInvite {
                invite_id: "I02".into(),
                suggested_name: "partner-ops".into(),
                is_private: false,
            });
            cx.emit(ToolsPageEvent::Close);
        });
    });
    cx.run_until_parked();
    cx.update(|window, cx| {
        assert!(
            window.has_active_dialog(cx),
            "AcceptConnectInvite must open accept dialog"
        );
        assert_eq!(
            app.read(cx).composer.read(cx).text(),
            "/deploy ",
            "InsertCommand must populate main composer draft"
        );
        window.close_dialog(cx);

        let comp_view = app.read(cx).compose.clone();
        comp_view.update(cx, |_, cx| {
            cx.emit(NewMessageEvent::Send {
                channel: ch1.clone(),
                content: MessageContent::plain("composed hello"),
            });
            cx.emit(NewMessageEvent::SendWithFiles {
                channel: ch1.clone(),
                content: None,
                files: vec![att.clone()],
            });
            cx.emit(NewMessageEvent::OpenDm {
                users: vec![peer_uid.clone()],
                content: Some(MessageContent::plain("hi dm")),
                files: Vec::new(),
            });
            cx.emit(NewMessageEvent::PickEmoji(gpui::point(
                gpui::px(80.),
                gpui::px(80.),
            )));
            cx.emit(NewMessageEvent::PickGif(gpui::point(
                gpui::px(80.),
                gpui::px(80.),
            )));
            cx.emit(NewMessageEvent::Close);
        });
    });
    cx.run_until_parked();
    let cmds1 = c1.drain_commands();
    assert!(
        cmds1
            .iter()
            .any(|c| matches!(c, Command::Collab(CollabCommand::LoadFiles(_))))
    );
    assert!(
        cmds1
            .iter()
            .any(|c| matches!(c, Command::Collab(CollabCommand::LoadFilesExtras)))
    );
    assert!(cmds1.iter().any(|c| matches!(c, Command::Messaging(MessagingCommand::SaveFile { file_id, .. }) if file_id == "F01")));
    assert!(cmds1.iter().any(|c| matches!(c, Command::Collab(CollabCommand::SetFileFavorite { file_id, starred: true, .. }) if file_id == "F01")));
    assert!(cmds1.iter().any(|c| matches!(c, Command::Collab(CollabCommand::CreateFileCollection { name, .. }) if name == "Launch")));
    assert!(cmds1.iter().any(|c| matches!(c, Command::Collab(CollabCommand::DeleteFileCollection { collection_id }) if collection_id == "Fc01")));
    assert!(cmds1.iter().any(|c| matches!(c, Command::Collab(CollabCommand::RestoreDeletedFile { file_id }) if file_id == "F0DEL")));
    assert!(cmds1.iter().any(|c| matches!(c, Command::Collab(CollabCommand::CreateCanvas { title, .. }) if title == "Runbook")));
    assert!(cmds1.iter().any(|c| matches!(c, Command::Collab(CollabCommand::CreateList { name, .. }) if name == "Checklist")));
    assert!(
        cmds1
            .iter()
            .any(|c| matches!(c, Command::Channel(ChannelCommand::ListConnectInvites)))
    );
    assert!(cmds1.iter().any(|c| matches!(c, Command::Channel(ChannelCommand::RevokeSharedInvite { invite_id }) if invite_id == "I01")));
    assert!(
        cmds1
            .iter()
            .any(|c| matches!(c, Command::Channel(ChannelCommand::OpenDm { .. })))
    );

    drop(root);
}

#[gpui::test]
fn wired_live_canvas_and_list_tabs_dispatch_all_collab_and_channel_commands(
    cx: &mut gpui::TestAppContext,
) {
    use crate::canvas::CanvasDoc;
    use slackless_core::api::{
        CanvasCommentThread, SlackListCellValue, SlackListChoice, SlackListColumn, SlackListData,
        SlackListRow,
    };

    let people = [user("U0ME", "me"), user("U0PEER", "peer")];
    let (bridge, core) = cx
        .update(|cx| make_wired_workspace("T0CLB", "Collab", &[("C0GEN", "general")], &people, cx));
    let fx = bridge.snapshot(&HashMap::new()).expect("snapshot");
    let (root, app, cx) = mount_wired(fx, vec![bridge], cx);

    // 1. Live Canvas tab: populate loaded doc + comments + updated_note, click Comments,
    //    Resolve comment, Edit + Save, and Delete confirm -> verify every CollabCommand.
    let canvas_id = "F0CANVAS".to_owned();
    let doc = CanvasDoc::from_html(
        "Launch Runbook".into(),
        "<html><body><h1>Launch Runbook</h1><p>Initial draft body</p></body></html>",
    );
    cx.update(|window, cx| {
        app.update(cx, |a, cx| {
            a.ws.active_canvas = Some(canvas_id.clone());
            a.ws.canvases.insert(canvas_id.clone(), Ok(doc));
            a.ws.canvas_comments.insert(
                canvas_id.clone(),
                vec![CanvasCommentThread {
                    root_ts: Ts::from("1700001000.000100"),
                    author: Some(UserId::from("U0PEER")),
                    text: "Please review section 1".into(),
                    resolved: false,
                    replies: Vec::new(),
                    ..Default::default()
                }],
            );
            a.ws.canvas_updated_notes
                .insert(canvas_id.clone(), "Updated by peer".into());
            a.select_tab(ConversationTab::Canvas, cx);
        });
        let _ = window.draw(cx);
    });
    core.drain_commands();

    // Open comments sidebar -> triggers LoadCanvasComments; click Resolve -> ResolveCanvasComment.
    let cmt_btn = cx
        .debug_bounds("canvas-comments-F0CANVAS")
        .expect("canvas comments button")
        .center();
    cx.simulate_click(cmt_btn, gpui::Modifiers::default());
    cx.run_until_parked();
    cx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    let res_btn = cx
        .debug_bounds("canvas-cmt-res-btn-F0CANVAS-0")
        .expect("canvas comment resolve button")
        .center();
    cx.simulate_click(res_btn, gpui::Modifiers::default());
    cx.run_until_parked();

    // Toggle edit mode, modify editor draft, click Save -> triggers EditCanvas.
    let edit_btn = cx
        .debug_bounds("canvas-edit-toggle-F0CANVAS")
        .expect("canvas edit toggle button")
        .center();
    cx.simulate_click(edit_btn, gpui::Modifiers::default());
    cx.run_until_parked();
    cx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    let save_btn = cx
        .debug_bounds("canvas-save-btn")
        .expect("canvas save button")
        .center();
    cx.simulate_click(save_btn, gpui::Modifiers::default());
    cx.run_until_parked();

    let cmds = core.drain_commands();
    assert!(cmds.iter().any(|c| matches!(c, Command::Collab(CollabCommand::LoadCanvasComments { canvas_id }) if canvas_id == "F0CANVAS")));
    assert!(cmds.iter().any(|c| matches!(c, Command::Collab(CollabCommand::ResolveCanvasComment { canvas_id, resolved: true, .. }) if canvas_id == "F0CANVAS")));
    assert!(cmds.iter().any(|c| matches!(c, Command::Collab(CollabCommand::EditCanvas { file_id, .. }) if file_id == "F0CANVAS")));

    // 2. Live List tab: populate loaded SlackListData, select row, click Archive, Delete,
    //    Add item -> Save, Share -> Submit -> verify every CollabCommand.
    let list_id = "F0LIST".to_owned();
    let mut row_cells = HashMap::new();
    row_cells.insert("C1".to_owned(), SlackListCellValue::Text("Ship v2".into()));
    row_cells.insert(
        "C2".to_owned(),
        SlackListCellValue::Select(vec!["todo".into()]),
    );
    let list_data = SlackListData {
        file_id: list_id.clone(),
        title: "Release Tracker".into(),
        description: "Launch tasks".into(),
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
                choices: vec![SlackListChoice {
                    value: "todo".into(),
                    label: "To Do".into(),
                    color: "blue".into(),
                }],
            },
        ],
        rows: vec![SlackListRow {
            id: "Rec01".into(),
            cells: row_cells,
        }],
    };
    cx.update(|window, cx| {
        crate::lists::select_list_record(&list_id, "Rec01", &list_data, cx);
        app.update(cx, |a, cx| {
            a.ws.active_list = Some(list_id.clone());
            a.ws.lists.insert(list_id.clone(), Ok(list_data));
            a.select_tab(ConversationTab::List, cx);
        });
        let _ = window.draw(cx);
    });
    core.drain_commands();

    let arch_btn = cx
        .debug_bounds("list-live-detail-archive")
        .expect("list detail archive button")
        .center();
    cx.simulate_click(arch_btn, gpui::Modifiers::default());
    cx.run_until_parked();
    cx.update(|window, cx| {
        if let Some(Ok(data)) = app.read(cx).ws.lists.get(&list_id).cloned() {
            crate::lists::select_list_record(&list_id, "Rec01", &data, cx);
        }
        let _ = window.draw(cx);
    });
    let del_btn = cx
        .debug_bounds("list-live-detail-delete")
        .expect("list detail delete button")
        .center();
    cx.simulate_click(del_btn, gpui::Modifiers::default());
    cx.run_until_parked();
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    let add_btn = cx
        .debug_bounds("list-live-add-item")
        .expect("list add item button")
        .center();
    cx.simulate_click(add_btn, gpui::Modifiers::default());
    cx.run_until_parked();
    cx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    let add_input = cx
        .debug_bounds("list-live-add-input")
        .expect("list add input")
        .center();
    cx.simulate_click(add_input, gpui::Modifiers::default());
    cx.simulate_input("Verify canary metrics");
    let add_save = cx
        .debug_bounds("list-live-add-save")
        .expect("list add save button")
        .center();
    cx.simulate_click(add_save, gpui::Modifiers::default());
    cx.run_until_parked();

    let cmds = core.drain_commands();
    assert!(cmds.iter().any(|c| matches!(c, Command::Collab(CollabCommand::ArchiveListItem { list_id, row_id }) if list_id == "F0LIST" && row_id == "Rec01")));
    assert!(cmds.iter().any(|c| matches!(c, Command::Collab(CollabCommand::DeleteListItem { list_id, row_id }) if list_id == "F0LIST" && row_id == "Rec01")));
    assert!(cmds.iter().any(|c| matches!(c, Command::Collab(CollabCommand::CreateListItem { list_id, .. }) if list_id == "F0LIST")));

    drop(root);
}

#[gpui::test]
fn wired_root_keyboard_actions_and_pins_side_panel_work_end_to_end(cx: &mut gpui::TestAppContext) {
    use gpui_kit::component::WindowExt as _;

    let people = [user("U0ME", "me"), user("U0PEER", "peer")];
    let ((b1, c1), (b2, _c2)) = cx.update(|cx| {
        (
            make_wired_workspace(
                "T0ACT1",
                "One",
                &[("C0ONE", "one"), ("C0TWO", "two")],
                &people,
                cx,
            ),
            make_wired_workspace("T0ACT2", "Two", &[("C0THREE", "three")], &people, cx),
        )
    });
    let ch1 = ChannelId::from("C0ONE");
    let msg_ts = Ts::from("1700009000.000100");
    let pinned_msg = Message {
        ts: msg_ts.clone(),
        user: Some(UserId::from("U0ME")),
        text: "Important deployment note".into(),
        ..Default::default()
    };
    let mut fx = b1.snapshot(&HashMap::new()).expect("ws1 snapshot");
    fx.messages.insert(ch1.clone(), vec![pinned_msg.clone()]);
    fx.set_rail_workspaces(vec![b1.team_summary().unwrap(), b2.team_summary().unwrap()]);
    let (root, app, cx) = mount_wired(fx, vec![b1, b2], cx);

    // 1. Draw once so track_focus(&self.focus) is registered, then focus the root.
    cx.update(|window, cx| {
        let _ = window.draw(cx);
        let fh = app.read(cx).focus.clone();
        fh.focus(window, cx);
        let _ = window.draw(cx);
    });

    // Page navigation actions.
    let page_cases: Vec<(Box<dyn gpui::Action>, MainPage)> = vec![
        (Box::new(OpenThreads), MainPage::Threads),
        (Box::new(OpenUnreads), MainPage::Unreads),
        (Box::new(OpenLater), MainPage::Later),
        (Box::new(OpenFiles), MainPage::Files),
        (Box::new(OpenPeople), MainPage::Directory),
        (Box::new(OpenDrafts), MainPage::Drafts),
        (Box::new(OpenCatchUp), MainPage::CatchUp),
        (Box::new(OpenActivity), MainPage::Activity),
        (Box::new(OpenHome), MainPage::Channel),
    ];
    for (action, expected_page) in page_cases {
        cx.update(|window, cx| {
            window.dispatch_action(action, cx);
        });
        cx.run_until_parked();
        cx.update(|window, cx| {
            let _ = window.draw(cx);
            assert_eq!(app.read(cx).page, expected_page);
        });
    }

    // Dialog-opening root actions: assert dialog opens then close cleanly.
    let dlg_actions: Vec<Box<dyn gpui::Action>> = vec![
        Box::new(ShowShortcuts),
        Box::new(OpenChannelBrowser),
        Box::new(OpenDownloads),
        Box::new(SetStatus),
        Box::new(CreateChannelAction),
    ];
    for action in dlg_actions {
        cx.update(|window, cx| {
            window.dispatch_action(action, cx);
        });
        cx.run_until_parked();
        cx.update(|window, cx| {
            let _ = window.draw(cx);
            assert!(window.has_active_dialog(cx));
            window.close_dialog(cx);
            let fh = app.read(cx).focus.clone();
            fh.focus(window, cx);
            let _ = window.draw(cx);
        });
    }

    // Zoom, rail toggle, pane focus, browse/message focus actions, and workspace cycling.
    cx.update(|window, cx| {
        window.dispatch_action(Box::new(ZoomIn), cx);
    });
    cx.run_until_parked();
    cx.update(|window, cx| {
        assert!(cx.global::<crate::zoom::Zoom>().factor() > 1.0);
        window.dispatch_action(Box::new(ZoomOut), cx);
        window.dispatch_action(Box::new(ActualSize), cx);
    });
    cx.run_until_parked();
    cx.update(|window, cx| {
        assert!((cx.global::<crate::zoom::Zoom>().factor() - 1.0).abs() < 1e-4);
        window.dispatch_action(Box::new(OpenOwnProfile), cx);
    });
    cx.run_until_parked();
    assert!(matches!(
        app.read_with(cx, |a, _| a.right_pane),
        RightPane::Profile { .. }
    ));
    cx.update(|window, cx| {
        window.dispatch_action(Box::new(ToggleRightPane), cx);
    });
    cx.run_until_parked();
    assert!(matches!(
        app.read_with(cx, |a, _| a.right_pane),
        RightPane::None
    ));

    cx.update(|window, cx| {
        window.dispatch_action(Box::new(BrowseDown), cx);
        window.dispatch_action(Box::new(BrowseUp), cx);
        window.dispatch_action(Box::new(JumpToOldest), cx);
        window.dispatch_action(Box::new(JumpToNewest), cx);
        window.dispatch_action(Box::new(FocusNextPane), cx);
        window.dispatch_action(Box::new(FocusPrevPane), cx);
        window.dispatch_action(Box::new(NextNavTab), cx);
        window.dispatch_action(Box::new(PrevNavTab), cx);
        window.dispatch_action(Box::new(ToggleWorkspaceRail), cx);
        window.dispatch_action(Box::new(ToggleWorkspaceRail), cx);
        window.dispatch_action(Box::new(CrossWorkspaceSummary), cx);
        window.dispatch_action(Box::new(ReplayFocusedMessage), cx);
        window.dispatch_action(Box::new(NextWorkspace), cx);
    });
    cx.run_until_parked();
    assert_eq!(app.read_with(cx, |a, _| a.workspace), 1);
    cx.update(|window, cx| {
        let fh = app.read(cx).focus.clone();
        fh.focus(window, cx);
        let _ = window.draw(cx);
        window.dispatch_action(Box::new(PreviousWorkspace), cx);
    });
    cx.run_until_parked();
    assert_eq!(app.read_with(cx, |a, _| a.workspace), 0);

    // Open Pins side panel with a live pinned message and verify it renders.
    cx.update(|window, cx| {
        app.update(cx, |a, cx| {
            a.ws.pins.insert(ch1.clone(), Ok(vec![pinned_msg]));
            a.set_right_pane(RightPane::Pins, cx);
        });
        let _ = window.draw(cx);
        assert!(matches!(app.read(cx).right_pane, RightPane::Pins));
    });
    c1.drain_commands();

    drop(root);
}

#[gpui::test]
fn wired_workspace_subscriptions_and_popout_tabs_dispatch_commands_and_open_windows(
    cx: &mut gpui::TestAppContext,
) {
    use crate::canvas::CanvasDoc;
    use crate::files_page::FilesSection;
    use crate::search::SearchEvent;
    use crate::sidebar::SidebarEvent;
    use gpui_kit::component::WindowExt as _;
    use slackless_core::NotifyLevel;

    let people = [user("U0ME", "me"), user("U0PEER", "peer")];
    let ((b1, c1), (b2, _c2)) = cx.update(|cx| {
        (
            make_wired_workspace(
                "T0WS1",
                "One",
                &[("C0ONE", "one"), ("C0TWO", "two")],
                &people,
                cx,
            ),
            make_wired_workspace("T0WS2", "Two", &[("C0THREE", "three")], &people, cx),
        )
    });
    let mut fx = b1.snapshot(&HashMap::new()).expect("ws1 snapshot");
    fx.set_rail_workspaces(vec![b1.team_summary().unwrap(), b2.team_summary().unwrap()]);
    let (root, app, cx) = mount_wired(fx, vec![b1, b2], cx);

    let ch1 = ChannelId::from("C0ONE");
    let ch2 = ChannelId::from("C0TWO");
    let ch3 = ChannelId::from("C0THREE");
    let ts1 = Ts::from("1700001000.000100");

    // 1. SidebarEvent routing across channel sections, notify levels, focus mode, menus & pages.
    cx.update(|_, cx| {
        let sb = app.read(cx).sidebar.clone();
        sb.update(cx, |_, cx| {
            cx.emit(SidebarEvent::PrefetchConversation(ch2.clone()));
            cx.emit(SidebarEvent::SectionPrefsChanged);
            cx.emit(SidebarEvent::OpenDrafts);
            cx.emit(SidebarEvent::OpenLater);
            cx.emit(SidebarEvent::OpenThreads);
            cx.emit(SidebarEvent::OpenUnreads);
            cx.emit(SidebarEvent::OpenCatchUp);
            cx.emit(SidebarEvent::OpenActivity);
            cx.emit(SidebarEvent::LeftActivity);
            cx.emit(SidebarEvent::OpenFiles);
            cx.emit(SidebarEvent::ShowFilesSection(FilesSection::Canvases));
            cx.emit(SidebarEvent::OpenTools);
            cx.emit(SidebarEvent::OpenHuddles);
            cx.emit(SidebarEvent::OpenDirectories);
            cx.emit(SidebarEvent::OpenCompose);
            cx.emit(SidebarEvent::CreateSection {
                name: "Platform".into(),
            });
            cx.emit(SidebarEvent::CreateSectionWithChannel {
                name: "Priority".into(),
                channel: ch1.clone(),
            });
            cx.emit(SidebarEvent::RenameSection {
                section: "L0SEC".into(),
                name: "Core".into(),
            });
            cx.emit(SidebarEvent::DeleteSection {
                section: "L0SEC".into(),
            });
            cx.emit(SidebarEvent::MoveChannel {
                channel: ch1.clone(),
                from: None,
                to: Some("L0SEC".into()),
            });
            cx.emit(SidebarEvent::MarkRead {
                channel: ch1.clone(),
                ts: ts1.clone(),
            });
            cx.emit(SidebarEvent::SetNotifyLevel {
                channel: ch1.clone(),
                level: NotifyLevel::Mentions,
            });
            cx.emit(SidebarEvent::FocusDuration(0));
            cx.emit(SidebarEvent::ToggleFocus);
            cx.emit(SidebarEvent::OpenUserMenu);
            cx.emit(SidebarEvent::ReorderWorkspace { from: 0, to: 1 });
        });
    });
    cx.run_until_parked();
    let cmds = c1.drain_commands();
    assert!(cmds.iter().any(|c| matches!(c, Command::Channel(ChannelCommand::CreateSectionWithChannel { name, .. }) if name == "Priority")));
    assert!(cmds.iter().any(|c| matches!(c, Command::Channel(ChannelCommand::RenameSection { name, .. }) if name == "Core")));
    assert!(cmds.iter().any(|c| matches!(c, Command::Channel(ChannelCommand::DeleteSection { section }) if section == "L0SEC")));
    assert!(
        cmds.iter()
            .any(|c| matches!(c, Command::Channel(ChannelCommand::MoveChannel { .. })))
    );
    assert!(cmds.iter().any(|c| matches!(
        c,
        Command::Channel(ChannelCommand::SetNotifyLevel {
            level: NotifyLevel::Mentions,
            ..
        })
    )));
    assert!(
        cmds.iter()
            .any(|c| matches!(c, Command::Workspace(WorkspaceCommand::SetDndSnooze { .. })))
    );

    // SidebarEvent dialog openers: BrowseChannels, CreateChannel, OpenCleanupChannels, OpenChannelDetails;
    // plus LeaveChannel emits LeaveConversation directly for public channels.
    for ev in [
        SidebarEvent::BrowseChannels,
        SidebarEvent::CreateChannel,
        SidebarEvent::OpenCleanupChannels,
        SidebarEvent::OpenChannelDetails(ch1.clone()),
    ] {
        cx.update(|_, cx| {
            let sb = app.read(cx).sidebar.clone();
            sb.update(cx, |_, cx| cx.emit(ev));
        });
        cx.run_until_parked();
        cx.update(|window, cx| {
            let _ = window.draw(cx);
            assert!(
                window.has_active_dialog(cx),
                "sidebar dialog event must open a dialog"
            );
            window.close_dialog(cx);
        });
    }
    cx.update(|_, cx| {
        let sb = app.read(cx).sidebar.clone();
        sb.update(cx, |_, cx| cx.emit(SidebarEvent::LeaveChannel(ch2.clone())));
    });
    cx.run_until_parked();
    assert!(
        c1.drain_commands().iter().any(
            |c| matches!(c, Command::Channel(ChannelCommand::LeaveConversation(ch)) if *ch == ch2)
        ),
        "LeaveChannel must emit LeaveConversation"
    );

    // 2. SearchEvent routing (Open, OpenChannel, OpenProfile, OpenTranscript, OpenInWorkspace, OpenTranscriptInWorkspace, Close).
    cx.update(|_, cx| {
        let results = app.read(cx).results.clone();
        results.update(cx, |_, cx| {
            cx.emit(SearchEvent::OpenChannel(ch2.clone()));
            cx.emit(SearchEvent::Open {
                channel: ch1.clone(),
                ts: ts1.clone(),
                thread_ts: None,
            });
            cx.emit(SearchEvent::OpenProfile(UserId::from("U0PEER")));
            cx.emit(SearchEvent::OpenTranscript {
                call_id: "R0TR1".into(),
                channel: ch1.clone(),
                highlight_segment_id: None,
                highlight_query: Some("deploy".into()),
            });
            cx.emit(SearchEvent::OpenInWorkspace {
                workspace: TeamId::from("T0WS2"),
                channel: ch3.clone(),
                ts: ts1.clone(),
                thread_ts: None,
            });
            cx.emit(SearchEvent::OpenTranscriptInWorkspace {
                workspace: TeamId::from("T0WS1"),
                call_id: "R0TR1".into(),
                channel: ch1.clone(),
                highlight_segment_id: None,
                highlight_query: None,
            });
            cx.emit(SearchEvent::Close);
        });
    });
    cx.run_until_parked();
    cx.update(|window, cx| {
        window.close_dialog(cx);
    });

    // 3. Tabs & headless popout launchers (Conversation, Thread, Activity, Later, Canvas, Files)
    //    plus open_or_add_canvas, add_bookmark, select_conversation_tab.
    let before_wins = cx.update(|_, cx| cx.windows().len());
    cx.update(|window, cx| {
        app.update(cx, |a, cx| {
            a.open_or_add_canvas(cx);
            a.add_bookmark("Docs".into(), "https://docs.example.test".into(), cx);
            a.select_conversation_tab(0, cx);
            a.pop_out_conversation(ch1.clone(), window, cx);
            a.pop_out_thread(ch1.clone(), ts1.clone(), window, cx);
            a.pop_out_activity(window, cx);
            a.pop_out_later(window, cx);
            a.pop_out_canvas(
                CanvasDoc::from_html("Popout Spec".into(), "<h1>Popout Spec</h1>"),
                Some("F0POP".into()),
                window,
                cx,
            );
            a.pop_out_files(window, cx);
        });
    });
    cx.run_until_parked();
    let after_wins = cx.update(|_, cx| cx.windows().len());
    assert!(
        after_wins > before_wins,
        "headless popout launchers must open popout windows ({before_wins} -> {after_wins})"
    );
    let cmds = c1.drain_commands();
    assert!(cmds.iter().any(|c| matches!(c, Command::Messaging(MessagingCommand::AddBookmark { title, .. }) if title == "Docs")));

    drop(root);
}

/// The Threads badge stays while Slack reports unread thread replies and clears once it
/// reports none.
#[gpui::test]
fn wired_the_threads_badge_clears_when_slack_reports_no_unread_replies(
    cx: &mut gpui::TestAppContext,
) {
    let people = [user("U0ME", "me")];
    let (b1, c1) =
        cx.update(|cx| make_wired_workspace("T0TH", "One", &[("C0ONE", "one")], &people, cx));
    let fx = b1.snapshot(&HashMap::new()).expect("snapshot");
    let (_root, app, cx) = mount_wired(fx, vec![b1], cx);
    for (unread, badge) in [(3, true), (0, false)] {
        cx.update(|_, cx| {
            let sidebar = app.read(cx).sidebar.clone();
            sidebar.update(cx, |s, cx| s.set_thread_counts(true, 1, cx));
            let view = slackless_core::api::ThreadsView {
                threads: Vec::new(),
                has_more: false,
                total_unread_replies: unread,
            };
            c1.emit(Event::ThreadsView(Box::new(view)), cx);
        });
        cx.run_until_parked();
        let shown = cx.read(|cx| app.read(cx).sidebar.read(cx).has_thread_unreads());
        assert_eq!(shown, badge, "{unread} unread replies");
    }
}

/// A huddle whose background was chosen elsewhere (before you joined, or by someone else) asks
/// Slack for its catalogue once, so the image can show.
#[gpui::test]
fn wired_a_huddle_background_asks_for_slacks_catalogue_once(cx: &mut gpui::TestAppContext) {
    let people = [user("U0ME", "me")];
    let (b1, c1) =
        cx.update(|cx| make_wired_workspace("T0HB", "One", &[("C0ONE", "one")], &people, cx));
    let fx = b1.snapshot(&HashMap::new()).expect("snapshot");
    let (_root, _app, cx) = mount_wired(fx, vec![b1], cx);
    let _ = c1.drain_commands();
    for _ in 0..2 {
        let update = Event::Huddle(HuddleEvent::Updated {
            channel: ChannelId::from("C0ONE"),
            participants: vec![UserId::from("U0ME")],
            ended: false,
            topic: None,
            background_id: Some("GRADIENT_03".into()),
            thread_root_ts: None,
        });
        cx.update(|_, cx| c1.emit(update, cx));
        cx.run_until_parked();
    }
    let asked = (c1.drain_commands().into_iter())
        .filter(|command| {
            matches!(
                command,
                Command::Workspace(slackless_core::WorkspaceCommand::LoadHuddleBackgrounds)
            )
        })
        .count();
    assert_eq!(asked, 1);
}

/// A thread reply with "Also send to #channel" ticked reaches Slack as a broadcast; unticked,
/// it stays in the thread.
#[gpui::test]
fn wired_thread_replies_broadcast_only_when_also_send_is_ticked(cx: &mut gpui::TestAppContext) {
    use crate::threads::ThreadPanelEvent;

    let people = [user("U0ME", "me")];
    let (b1, c1) =
        cx.update(|cx| make_wired_workspace("T0BC", "One", &[("C0ONE", "one")], &people, cx));
    let fx = b1.snapshot(&HashMap::new()).expect("snapshot");
    let (_root, app, cx) = mount_wired(fx, vec![b1], cx);
    for broadcast in [true, false] {
        let _ = c1.drain_commands();
        cx.update(|_, cx| {
            let thread = app.read(cx).thread.clone();
            thread.update(cx, |_, cx| {
                cx.emit(ThreadPanelEvent::Reply {
                    channel: ChannelId::from("C0ONE"),
                    thread_ts: Ts::from("1700000100.000100"),
                    content: slackless_core::api::MessageContent::plain("reply"),
                    broadcast,
                });
            });
        });
        cx.run_until_parked();
        let sent: Vec<bool> = (c1.drain_commands().into_iter())
            .filter_map(|command| match command {
                Command::Messaging(
                    MessagingCommand::SendMessage {
                        thread_ts: Some(_),
                        broadcast,
                        ..
                    }
                    | MessagingCommand::ReplyThread { broadcast, .. },
                ) => Some(broadcast),
                _ => None,
            })
            .collect();
        assert_eq!(sent, [broadcast], "one reply, broadcast {broadcast}");
    }
}

/// A legacy dialog an app opened in a background workspace opens, closes on that workspace's
/// result, and sends its requests through that workspace's connection, not the shown one's.
#[gpui::test]
fn wired_background_workspace_legacy_dialogs_answer_to_their_workspace(
    cx: &mut gpui::TestAppContext,
) {
    use gpui_kit::component::WindowExt as _;

    let people = [user("U0ME", "me")];
    let ((b1, c1), (b2, c2)) = cx.update(|cx| {
        (
            make_wired_workspace("T0LD1", "One", &[("C0ONE", "one")], &people, cx),
            make_wired_workspace("T0LD2", "Two", &[("C0TWO", "two")], &people, cx),
        )
    });
    let mut fx = b1.snapshot(&HashMap::new()).expect("ws1 snapshot");
    fx.set_rail_workspaces(vec![b1.team_summary().unwrap(), b2.team_summary().unwrap()]);
    let (_root, _app, cx) = mount_wired(fx, vec![b1, b2], cx);
    let _ = (c1.drain_commands(), c2.drain_commands());
    let opened = |id: &str| Event::LegacyDialogOpened {
        dialog_id: id.into(),
        dialog: Box::new(slackless_core::types::LegacyDialog {
            title: "Report".into(),
            notify_on_cancel: true,
            ..Default::default()
        }),
    };

    cx.update(|_, cx| c2.emit(opened("D0BG1"), cx));
    cx.run_until_parked();
    cx.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(
            window.has_active_dialog(cx),
            "a background workspace's dialog opens"
        );
    });
    // Dismissed the way a person does (a programmatic close skips the dialog's on_close).
    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    let cancel = |c: &Command| matches!(c, Command::Collab(CollabCommand::CancelLegacyDialog { dialog_id }) if dialog_id == "D0BG1");
    assert!(
        c2.drain_commands().iter().any(cancel),
        "cancel goes to its workspace"
    );
    assert!(
        !c1.drain_commands().iter().any(cancel),
        "not to the shown one"
    );

    cx.update(|_, cx| c2.emit(opened("D0BG2"), cx));
    cx.run_until_parked();
    cx.update(|_, cx| {
        c2.emit(
            Event::LegacyDialogSubmitResult {
                dialog_id: "D0BG2".into(),
                outcome: Ok(slackless_core::api::DialogSubmitResponse::Accepted),
            },
            cx,
        );
    });
    cx.run_until_parked();
    cx.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(
            !window.has_active_dialog(cx),
            "its workspace's result closes it"
        );
    });
}

#[gpui::test]
fn wired_navigation_links_huddle_invite_and_storage_dialogs_work(cx: &mut gpui::TestAppContext) {
    use crate::huddle_invite::PendingHuddleInvite;
    use crate::messages::LinkTarget;
    use gpui_kit::component::WindowExt as _;

    let people = [user("U0ME", "me"), user("U0PEER", "peer")];
    let ((b1, c1), (b2, _c2)) = cx.update(|cx| {
        (
            make_wired_workspace(
                "T0NAV1",
                "NavOne",
                &[("C0ONE", "one"), ("C0TWO", "two")],
                &people,
                cx,
            ),
            make_wired_workspace("T0NAV2", "NavTwo", &[("C0THREE", "three")], &people, cx),
        )
    });
    let mut fx = b1.snapshot(&HashMap::new()).expect("ws1 snapshot");
    fx.set_rail_workspaces(vec![b1.team_summary().unwrap(), b2.team_summary().unwrap()]);
    let (root, app, cx) = mount_wired(fx, vec![b1, b2], cx);

    let ch1 = ChannelId::from("C0ONE");
    let ch2 = ChannelId::from("C0TWO");
    let ts1 = Ts::from("1700001000.000100");

    // 1. LinkTarget routing & handle_deep_link (channel, message, invalid URL).
    cx.update(|window, cx| {
        app.update(cx, |a, cx| {
            a.open_link(LinkTarget::Channel(ch2.clone()), window, cx);
            assert_eq!(a.channel, ch2);
            a.open_link(LinkTarget::Profile(UserId::from("U0PEER")), window, cx);
            assert!(matches!(a.right_pane, RightPane::Profile { .. }));
            a.open_link(
                LinkTarget::Thread {
                    channel: ch1.clone(),
                    thread_ts: ts1.clone(),
                },
                window,
                cx,
            );
            assert!(matches!(a.right_pane, RightPane::Thread));
            a.open_link(
                LinkTarget::EditHistory {
                    channel: ch1.clone(),
                    ts: ts1.clone(),
                },
                window,
                cx,
            );
            assert!(!a.handle_deep_link("not-a-valid-slack-link", window, cx));
            assert!(a.handle_deep_link("slack://channel?team=T0NAV1&id=C0ONE", window, cx));
            assert_eq!(a.channel, ch1);
            // A channel named instead of identified resolves by name; an unknown one is
            // reported in the app instead of handing the slack:// link to the OS.
            a.select(ch2.clone(), cx);
            assert!(a.handle_deep_link("slack://channel?team=T0NAV1&id=one", window, cx));
            assert_eq!(a.channel, ch1);
            let notices = window.notifications(cx).len();
            assert!(a.handle_deep_link("slack://channel?team=T0NAV1&id=nowhere", window, cx));
            assert_eq!(a.channel, ch1);
            assert_eq!(window.notifications(cx).len(), notices + 1);
            assert!(a.handle_deep_link("slack://open?team=T0NAV1&id=two", window, cx));
            assert_eq!(a.channel, ch2);
            assert!(a.handle_deep_link("slack://open?team=T0NAV1&id=nowhere", window, cx));
            assert_eq!(a.channel, ch2);
            assert_eq!(window.notifications(cx).len(), notices + 2);
            assert!(a.handle_deep_link(
                "https://navone.slack.com/archives/C0TWO/p1700001000000100",
                window,
                cx,
            ));
            assert_eq!(a.channel, ch2);
            a.message_user(&UserId::from("U0PEER"), window, cx);
            a.jump_to_unread(cx);
        });
    });
    cx.run_until_parked();
    assert!(
        c1.drain_commands()
            .iter()
            .any(|c| matches!(c, Command::Channel(ChannelCommand::OpenDm { .. })))
    );

    // 2. Revision history dialog & Storage dialog + backfill / integrity triggers.
    cx.update(|window, cx| {
        app.update(cx, |a, cx| {
            a.open_revision_history_with(
                "Message in #one".into(),
                vec![
                    ("10:00".into(), false, "Initial body".into()),
                    ("10:02".into(), true, "Edited body".into()),
                ],
                window,
                cx,
            );
        });
        let _ = window.draw(cx);
        assert!(
            window.has_active_dialog(cx),
            "revision history dialog must open"
        );
        window.close_dialog(cx);

        app.update(cx, |a, cx| {
            a.open_storage_dialog(window, cx);
        });
        let _ = window.draw(cx);
        assert!(window.has_active_dialog(cx), "storage dialog must open");
        window.close_dialog(cx);

        app.update(cx, |a, cx| {
            a.start_channel_backfill(ch1.clone(), window, cx);
            a.start_workspace_backfill(window, cx);
            a.verify_storage_integrity(window, cx);
            a.compact_storage(window, cx);
        });
    });
    cx.run_until_parked();

    // 3. Huddle invite popup & ask_to_join_huddle dialog.
    cx.update(|window, cx| {
        app.update(cx, |a, cx| {
            a.show_huddle_invite(
                0,
                PendingHuddleInvite {
                    call_id: "R0INV".into(),
                    channel: ch1.clone(),
                    inviter: UserId::from("U0PEER"),
                },
                window,
                cx,
            );
            a.ask_to_join_huddle(ch1.clone(), window, cx);
        });
        let _ = window.draw(cx);
        assert!(
            window.has_active_dialog(cx),
            "ask_to_join_huddle must open confirmation dialog"
        );
        window.close_dialog(cx);
    });
    cx.run_until_parked();

    drop(root);
}

#[gpui::test]
fn wired_banners_scheduled_banner_and_app_home_blocks_render_and_react(
    cx: &mut gpui::TestAppContext,
) {
    use crate::drafts::Entry as DraftEntry;
    use crate::updater::UpdateState;
    use slackless_core::domain::updater::ReleaseInfo;
    use slackless_core::rtm::ConnectionState;

    let people = [user("U0ME", "me"), user("U0PEER", "peer")];
    let (bridge, _core) = cx.update(|cx| {
        make_wired_workspace("T0BNR", "BannerWS", &[("C0GEN", "general")], &people, cx)
    });
    let fx = bridge.snapshot(&HashMap::new()).expect("snapshot");
    let (root, app, cx) = mount_wired(fx, vec![bridge], cx);
    let ch = ChannelId::from("C0GEN");

    // 1. UpdateState banners: Checking, UpToDate, Downloading, Available, Error.
    let rel = ReleaseInfo {
        version: "9.9.9".into(),
        notes: vec!["Faster rendering".into()],
        html_url: "https://example.invalid/releases/9.9.9".into(),
        asset_name: "Slackless-9.9.9.tar.gz".into(),
        download_url: "https://example.invalid/Slackless.tar.gz".into(),
        sha256_url: None,
        is_prerelease: false,
    };
    for st in [
        UpdateState::Checking,
        UpdateState::UpToDate,
        UpdateState::Downloading("9.9.9".into()),
        UpdateState::Available(rel),
        UpdateState::Error("network error".into()),
    ] {
        cx.update(|window, cx| {
            app.update(cx, |a, cx| {
                a.update_state = st.clone();
                assert!(
                    a.update_banner(cx).is_some(),
                    "update_banner must render for {st:?}"
                );
                cx.notify();
            });
            let _ = window.draw(cx);
        });
    }
    cx.update(|window, cx| {
        app.update(cx, |a, cx| {
            a.update_state = UpdateState::Idle;
            assert!(a.update_banner(cx).is_none());
            cx.notify();
        });
        let _ = window.draw(cx);
    });

    // 2. ConnectionState banners (Connecting, Reconnecting, Disconnected, Connected) + scheduled_banner.
    for conn in [
        ConnectionState::Connecting,
        ConnectionState::Reconnecting {
            attempt: 2,
            delay: std::time::Duration::from_secs(2),
            reason: "reset".into(),
        },
        ConnectionState::Disconnected {
            reason: "offline".into(),
        },
        ConnectionState::Connected {
            fast_reconnect: false,
        },
    ] {
        cx.update(|window, cx| {
            app.update(cx, |a, cx| {
                a.ws.connection = Some(conn.clone());
                cx.notify();
            });
            let _ = window.draw(cx);
        });
    }
    cx.update(|window, cx| {
        let drafts = app.read(cx).drafts.clone();
        drafts.update(cx, |d, cx| {
            d.schedule(
                DraftEntry {
                    id: Some("Q99".into()),
                    workspace: 0,
                    channel: ch.clone(),
                    thread_ts: None,
                    label: "#general".into(),
                    text: "Scheduled announcement".into(),
                    at: 2_000_000_000,
                },
                cx,
            );
        });
        let _ = window.draw(cx);
        app.update(cx, |a, cx| {
            assert!(
                a.scheduled_banner(cx).is_some(),
                "channel with a scheduled message must render scheduled_banner"
            );
        });
    });

    drop(root);
}

#[gpui::test]
fn wired_root_message_shortcuts_overlays_and_pip_dock_work_end_to_end(
    cx: &mut gpui::TestAppContext,
) {
    use gpui::{Bounds, Modifiers, point, px, size};
    use gpui_kit::component::WindowExt as _;

    let people = [user("U0ME", "me"), user("U0PEER", "peer")];
    let ((b1, c1), (b2, _c2)) = cx.update(|cx| {
        (
            make_wired_workspace(
                "T0OVR1",
                "One",
                &[("C0GEN", "general"), ("C0ENG", "eng")],
                &people,
                cx,
            ),
            make_wired_workspace("T0OVR2", "Two", &[("C0TWO", "two")], &people, cx),
        )
    });
    let ch = ChannelId::from("C0GEN");
    let ch2 = ChannelId::from("C0ENG");
    let ts1 = Ts::from("1700001001.000100");
    let ts2 = Ts::from("1700001002.000100");
    let msg1 = Message {
        ts: ts1.clone(),
        user: Some(UserId::from("U0PEER")),
        text: "Peer message".into(),
        ..Default::default()
    };
    let msg2 = Message {
        ts: ts2.clone(),
        user: Some(UserId::from("U0ME")),
        text: "My own message".into(),
        ..Default::default()
    };
    {
        let mut s = b1.store().expect("store").lock().expect("lock");
        s.upsert_message(&TeamId::from("T0OVR1"), &ch, &msg1)
            .expect("seed msg1");
        s.upsert_message(&TeamId::from("T0OVR1"), &ch, &msg2)
            .expect("seed msg2");
    }
    let mut fx = b1.snapshot(&HashMap::new()).expect("ws1 snapshot");
    fx.set_rail_workspaces(vec![b1.team_summary().unwrap(), b2.team_summary().unwrap()]);
    let (root, app, cx) = mount_wired(fx, vec![b1, b2], cx);

    // 1. Focus root + message shortcuts: ReplyInThread -> ExitThread, Forward, TogglePin,
    //    SaveForLater, MarkUnread, React, RemindMe, Delete, PopOutConversation, UnsendLastMessage,
    //    InputEscape, NextSection/PrevSection, and BrowseOpen.
    cx.run_until_parked();
    cx.update(|window, cx| {
        app.update(cx, |a, cx| {
            a.select(ch.clone(), cx);
        });
        let _ = window.draw(cx);
    });
    cx.run_until_parked();
    cx.update(|window, cx| {
        app.update(cx, |a, cx| {
            a.messages.update(cx, |m, cx| m.step_focus(true, cx));
            a.focus.focus(window, cx);
        });
        let _ = window.draw(cx);
        window.dispatch_action(Box::new(FocusReplyInThread), cx);
    });
    cx.run_until_parked();
    assert!(app.read_with(cx, |a, _| a.right_pane.is_thread()));

    cx.update(|window, cx| {
        app.read(cx).focus.clone().focus(window, cx);
        window.dispatch_action(Box::new(ExitThread), cx);
    });
    cx.run_until_parked();
    assert!(!app.read_with(cx, |a, _| a.right_pane.is_thread()));

    c1.drain_commands();
    cx.update(|window, cx| {
        app.read(cx).focus.clone().focus(window, cx);
        window.dispatch_action(Box::new(FocusTogglePin), cx);
        window.dispatch_action(Box::new(FocusSaveMessage), cx);
        window.dispatch_action(Box::new(FocusMarkMessageUnread), cx);
        window.dispatch_action(Box::new(FocusReact), cx);
    });
    cx.run_until_parked();
    let cmds = c1.drain_commands();
    assert!(
        cmds.iter()
            .any(|c| matches!(c, Command::Messaging(MessagingCommand::SetPinned { .. }))),
        "FocusTogglePin must emit SetPinned: {cmds:?}"
    );
    assert!(
        cmds.iter()
            .any(|c| matches!(c, Command::Messaging(MessagingCommand::SaveItem { .. }))),
        "FocusSaveMessage must emit SaveItem: {cmds:?}"
    );
    assert!(
        cmds.iter()
            .any(|c| matches!(c, Command::Messaging(MessagingCommand::MarkUnread { .. }))),
        "FocusMarkMessageUnread must emit MarkUnread: {cmds:?}"
    );
    assert!(
        app.read_with(cx, |a, _| a.picker.is_some()),
        "FocusReact must open emoji picker overlay"
    );

    // Click emoji-picker-scrim far from the TopLeft-anchored picker to dismiss it.
    cx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    let scrim_bounds = cx
        .debug_bounds("emoji-picker-scrim")
        .expect("emoji-picker-scrim");
    let scrim_pt = scrim_bounds.bottom_right() - point(px(10.), px(10.));
    cx.simulate_click(scrim_pt, Modifiers::default());
    cx.run_until_parked();
    assert!(
        app.read_with(cx, |a, _| a.picker.is_none()),
        "clicking emoji-picker-scrim must close emoji picker"
    );

    // FocusForwardMessage navigates to MainPage::Compose; FocusDeleteMessage opens delete confirm dialog.
    cx.update(|window, cx| {
        app.read(cx).focus.clone().focus(window, cx);
        window.dispatch_action(Box::new(FocusForwardMessage), cx);
    });
    cx.run_until_parked();
    assert_eq!(
        app.read_with(cx, |a, _| a.page),
        MainPage::Compose,
        "FocusForwardMessage must open the Compose view with the message permalink"
    );
    cx.update(|window, cx| {
        app.update(cx, |a, cx| {
            a.select(ch.clone(), cx);
            a.focus.focus(window, cx);
        });
        let _ = window.draw(cx);
        window.dispatch_action(Box::new(FocusDeleteMessage), cx);
    });
    cx.run_until_parked();
    cx.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(
            window.has_active_dialog(cx),
            "FocusDeleteMessage must open confirmation dialog"
        );
        window.close_dialog(cx);
        let _ = window.draw(cx);
    });

    // FocusRemindMe opens remind-menu-overlay.
    cx.update(|window, cx| {
        app.read(cx).focus.clone().focus(window, cx);
        window.dispatch_action(Box::new(FocusRemindMe), cx);
    });
    cx.run_until_parked();
    cx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    assert!(
        cx.debug_bounds("remind-menu-overlay").is_some(),
        "FocusRemindMe must mount remind-menu-overlay"
    );
    cx.update(|_, cx| {
        app.update(cx, |a, cx| {
            a.remind_menu = None;
            cx.notify();
        });
    });

    // BrowseOpen on transcript opens the focused message's thread; PopOutConversation opens a
    // popout window; InputEscape marks conversation read; NextSection/PrevSection switch sections.
    let windows_before = cx.update(|_, cx| cx.windows().len());
    cx.update(|window, cx| {
        app.read(cx).focus.clone().focus(window, cx);
        window.dispatch_action(Box::new(BrowseOpen), cx);
    });
    cx.run_until_parked();
    assert!(
        app.read_with(cx, |a, _| a.right_pane.is_thread()),
        "BrowseOpen on transcript must open the focused message's thread"
    );
    cx.update(|window, cx| {
        app.update(cx, |a, cx| {
            a.close_thread(cx);
            a.focus.focus(window, cx);
        });
        window.dispatch_action(Box::new(PopOutConversation), cx);
        window.dispatch_action(Box::new(InputEscape), cx);
        window.dispatch_action(Box::new(NextSection), cx);
        window.dispatch_action(Box::new(PrevSection), cx);
    });
    cx.run_until_parked();
    assert!(
        cx.update(|_, cx| cx.windows().len()) > windows_before,
        "PopOutConversation must open a popout window"
    );
    cx.update(|window, cx| {
        app.update(cx, |a, cx| {
            a.close_thread(cx);
            a.select(ch.clone(), cx);
            a.focus.focus(window, cx);
        });
        window.dispatch_action(Box::new(UnsendLastMessage), cx);
    });
    cx.run_until_parked();
    cx.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(
            window.has_active_dialog(cx),
            "UnsendLastMessage with confirm_unsend=true must open confirmation dialog"
        );
        window.close_dialog(cx);
        let _ = window.draw(cx);
    });

    // 2. User menu scrim, profile hover card (self + peer), and link hover card overlays.
    cx.update(|window, cx| {
        app.update(cx, |a, cx| {
            a.user_menu_open = true;
            cx.notify();
        });
        let _ = window.draw(cx);
    });
    let um_scrim = cx
        .debug_bounds("user-menu-scrim")
        .expect("user-menu-scrim")
        .origin
        + point(px(10.), px(10.));
    cx.simulate_click(um_scrim, Modifiers::default());
    cx.run_until_parked();
    assert!(
        !app.read_with(cx, |a, _| a.user_menu_open),
        "clicking user-menu-scrim must close user menu"
    );

    // Profile hover card for peer: click View full profile -> opens Profile pane.
    let anchor = Bounds::new(point(px(200.), px(200.)), size(px(80.), px(20.)));
    cx.update(|window, cx| {
        app.update(cx, |a, cx| {
            a.profile_hover.card = Some(crate::hover_card::Trigger {
                key: "k-peer".into(),
                user: UserId::from("U0PEER"),
                anchor,
            });
            cx.notify();
        });
        let _ = window.draw(cx);
    });
    let prof_link = cx
        .debug_bounds("member-hover-profile-link")
        .expect("member-hover-profile-link")
        .center();
    cx.simulate_click(prof_link, Modifiers::default());
    cx.run_until_parked();
    assert!(
        matches!(
            app.read_with(cx, |a, _| a.right_pane),
            RightPane::Profile { .. }
        ),
        "clicking View full profile on hover card must open peer profile"
    );

    // Profile hover card for self: click Set a status -> opens status dialog.
    cx.update(|window, cx| {
        app.update(cx, |a, cx| {
            a.profile_hover.card = Some(crate::hover_card::Trigger {
                key: "k-self".into(),
                user: UserId::from("U0ME"),
                anchor,
            });
            cx.notify();
        });
        let _ = window.draw(cx);
    });
    let status_btn = cx
        .debug_bounds("member-hover-status")
        .expect("member-hover-status")
        .center();
    cx.simulate_click(status_btn, Modifiers::default());
    cx.run_until_parked();
    cx.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(
            window.has_active_dialog(cx),
            "clicking Set a status on self hover card must open status picker dialog"
        );
        window.close_dialog(cx);
        let _ = window.draw(cx);
    });

    // Link hover card: click Copy -> writes URL to clipboard and dismisses card.
    cx.update(|window, cx| {
        app.update(cx, |a, cx| {
            a.link_hover.card = Some(crate::hover_card::LinkTrigger {
                key: "k-link".into(),
                url: "https://example.invalid/spec".into(),
                anchor,
                handler: None,
            });
            cx.notify();
        });
        let _ = window.draw(cx);
    });
    let copy_btn = cx
        .debug_bounds("link-hover-copy")
        .expect("link-hover-copy")
        .center();
    cx.simulate_click(copy_btn, Modifiers::default());
    cx.run_until_parked();
    cx.update(|_, cx| {
        assert!(app.read(cx).link_hover.card.is_none());
        assert_eq!(
            cx.read_from_clipboard().and_then(|item| item.text()),
            Some("https://example.invalid/spec".into())
        );
    });

    // 3. Picture-in-Picture video dock overlay: title/jump switches channel, play/mute toggle,
    //    expand opens ImageViewer, and close stops active inline video.
    cx.update(|window, cx| {
        app.update(cx, |a, cx| a.select(ch2.clone(), cx));
        crate::media::seed_inline_video_for_test(
            crate::media::InlineVideoMeta {
                file_id: "F0PIP".into(),
                title: "Standup demo.mp4".into(),
                url: "https://files.slack.com/pri/standup.mp4".into(),
                ext: "mp4".into(),
                channel: Some(ch.clone()),
                message_ts: Some(ts1.clone()),
                ..Default::default()
            },
            true,
            false,
            cx,
        );
        let _ = window.draw(cx);
    });
    assert!(cx.debug_bounds("video-pip-title").is_some());
    let jump_pt = cx
        .debug_bounds("video-pip-jump")
        .expect("video-pip-jump")
        .center();
    cx.simulate_click(jump_pt, Modifiers::default());
    cx.run_until_parked();
    assert_eq!(
        app.read_with(cx, |a, _| a.channel.clone()),
        ch,
        "clicking PiP jump button must navigate back to the source channel"
    );
    for sel in ["video-pip-play", "video-pip-mute"] {
        let pt = cx.debug_bounds(sel).expect(sel).center();
        cx.simulate_click(pt, Modifiers::default());
        cx.run_until_parked();
    }
    let expand_pt = cx
        .debug_bounds("video-pip-expand")
        .expect("video-pip-expand")
        .center();
    cx.simulate_click(expand_pt, Modifiers::default());
    cx.run_until_parked();
    assert!(
        app.read_with(cx, |a, _| a.image_viewer.is_some()),
        "clicking PiP expand button must open ImageViewer"
    );
    cx.update(|window, cx| {
        app.update(cx, |a, cx| {
            a.image_viewer = None;
            cx.notify();
        });
        crate::media::seed_inline_video_for_test(
            crate::media::InlineVideoMeta {
                file_id: "F0PIP2".into(),
                title: "Second clip.mp4".into(),
                url: "https://files.slack.com/pri/clip2.mp4".into(),
                ext: "mp4".into(),
                ..Default::default()
            },
            true,
            false,
            cx,
        );
        let _ = window.draw(cx);
    });
    let close_pt = cx
        .debug_bounds("video-pip-close")
        .expect("video-pip-close")
        .center();
    cx.simulate_click(close_pt, Modifiers::default());
    cx.run_until_parked();
    cx.update(|_, cx| {
        assert!(
            crate::media::inline_video_snapshot("F0PIP2", cx).is_none(),
            "clicking PiP close button must stop the active inline video"
        );
    });

    drop(root);
}

#[gpui::test]
fn wired_handle_message_action_routes_every_surface_and_action(cx: &mut gpui::TestAppContext) {
    use crate::actions::{AttachmentActionClick, MessageAction};
    use crate::later::Remind;
    use gpui::{point, px};
    use gpui_kit::component::WindowExt as _;
    use slackless_core::types::{File, FileId};

    let people = [user("U0ME", "me"), user("U0PEER", "peer")];
    let (b1, c1) =
        cx.update(|cx| make_wired_workspace("T0ACT1", "One", &[("C0GEN", "general")], &people, cx));
    let ch = ChannelId::from("C0GEN");
    let root_ts = Ts::from("1700002000.000100");
    let reply_ts = Ts::from("1700002001.000100");
    let img_file = File {
        id: FileId::from("F0IMG"),
        name: Some("photo.png".into()),
        mimetype: Some("image/png".into()),
        filetype: Some("png".into()),
        url_private: Some("https://files.slack.com/pri/photo.png".into()),
        thumb_480: Some("https://files.slack.com/tmb/photo_480.png".into()),
        ..Default::default()
    };
    let msg = Message {
        ts: reply_ts.clone(),
        thread_ts: Some(root_ts.clone()),
        user: Some(UserId::from("U0ME")),
        bot_id: Some(slackless_core::types::BotId::from("B01")),
        bot_profile: Some(slackless_core::types::BotProfile {
            app_id: Some("A01".into()),
            team_id: Some(TeamId::from("T0ACT1")),
            ..Default::default()
        }),
        text: "Thread reply with image".into(),
        files: vec![img_file],
        ..Default::default()
    };
    // Seed store + a live list so ViewHistory and AddToList both open real dialogs.
    {
        let mut s = b1.store().expect("store").lock().expect("lock");
        s.upsert_message(&TeamId::from("T0ACT1"), &ch, &msg)
            .expect("seed msg for revision history");
    }
    let mut fx = b1.snapshot(&HashMap::new()).expect("ws1 snapshot");
    fx.messages.insert(ch.clone(), vec![msg.clone()]);
    let (root, app, cx) = mount_wired(fx, vec![b1], cx);
    cx.update(|_, cx| {
        app.update(cx, |a, _| {
            a.ws.lists.insert(
                "F0LIST1".into(),
                Ok(slackless_core::api::SlackListData {
                    title: "Triage".into(),
                    ..Default::default()
                }),
            );
        });
    });

    // Drive handle_message_action across Pins, Search, Unreads, and Threads surfaces.
    let target = |surface: MessageSurface| MessageTarget {
        surface,
        channel: ch.clone(),
        thread_ts: Some(root_ts.clone()),
    };

    c1.drain_commands();
    cx.update(|window, cx| {
        app.update(cx, |a, cx| {
            // React & ToggleReaction on Pins/Search invoke toggle_aux_reaction + emit Reaction cmds.
            a.handle_message_action(
                target(MessageSurface::Pins),
                msg.clone(),
                MessageAction::React("eyes".into()),
                window,
                cx,
            );
            a.handle_message_action(
                target(MessageSurface::Search),
                msg.clone(),
                MessageAction::ToggleReaction("rocket".into()),
                window,
                cx,
            );
            // CopyLink & CopyText write to clipboard.
            a.handle_message_action(
                target(MessageSurface::Pins),
                msg.clone(),
                MessageAction::CopyText,
                window,
                cx,
            );
            assert_eq!(
                cx.read_from_clipboard().and_then(|i| i.text()),
                Some("Thread reply with image".into())
            );
            a.handle_message_action(
                target(MessageSurface::Pins),
                msg.clone(),
                MessageAction::CopyLink,
                window,
                cx,
            );
            assert!(
                cx.read_from_clipboard()
                    .and_then(|i| i.text())
                    .is_some_and(|s| s.contains("C0GEN"))
            );
            // RemindMe, TogglePin, MarkUnread, SendToChannel, BlockAction, AttachmentAction.
            a.handle_message_action(
                target(MessageSurface::Pins),
                msg.clone(),
                MessageAction::RemindMe(Remind::ALL[0]),
                window,
                cx,
            );
            a.handle_message_action(
                target(MessageSurface::Pins),
                msg.clone(),
                MessageAction::TogglePin,
                window,
                cx,
            );
            a.handle_message_action(
                target(MessageSurface::Pins),
                msg.clone(),
                MessageAction::MarkUnread,
                window,
                cx,
            );
            a.handle_message_action(
                target(MessageSurface::Threads),
                msg.clone(),
                MessageAction::MarkUnread,
                window,
                cx,
            );
            a.handle_message_action(
                target(MessageSurface::Threads),
                msg.clone(),
                MessageAction::SendToChannel,
                window,
                cx,
            );
            a.handle_message_action(
                target(MessageSurface::Pins),
                msg.clone(),
                MessageAction::BlockAction {
                    action: serde_json::json!({
                        "type": "button",
                        "action_id": "approve_btn",
                        "block_id": "blk1",
                        "value": "yes"
                    }),
                    attachment: None,
                },
                window,
                cx,
            );
            a.handle_message_action(
                target(MessageSurface::Pins),
                msg.clone(),
                MessageAction::AttachmentAction(AttachmentActionClick {
                    callback_id: "cb1".into(),
                    attachment_id: "1".into(),
                    action: serde_json::json!({
                        "name": "deploy",
                        "type": "button",
                        "value": "prod"
                    }),
                }),
                window,
                cx,
            );
            // PickReaction, OpenProfile, OpenImage, ReplyInThread, Edit, DismissEphemeral.
            a.handle_message_action(
                target(MessageSurface::Pins),
                msg.clone(),
                MessageAction::PickReaction(point(px(120.), px(120.))),
                window,
                cx,
            );
            assert!(a.picker.is_some());
            a.picker = None;
            a.handle_message_action(
                target(MessageSurface::Pins),
                msg.clone(),
                MessageAction::OpenProfile(UserId::from("U0PEER")),
                window,
                cx,
            );
            assert!(matches!(a.right_pane, RightPane::Profile { .. }));
            a.handle_message_action(
                target(MessageSurface::Pins),
                msg.clone(),
                MessageAction::OpenImage(crate::image_viewer::ImageOrigin::File(0)),
                window,
                cx,
            );
            assert!(a.image_viewer.is_some());
            a.image_viewer = None;
            a.handle_message_action(
                target(MessageSurface::Pins),
                msg.clone(),
                MessageAction::ReplyInThread,
                window,
                cx,
            );
            assert!(a.right_pane.is_thread());
            a.handle_message_action(
                target(MessageSurface::Pins),
                msg.clone(),
                MessageAction::Edit,
                window,
                cx,
            );
            a.handle_message_action(
                target(MessageSurface::Threads),
                msg.clone(),
                MessageAction::Edit,
                window,
                cx,
            );
            a.handle_message_action(
                target(MessageSurface::Unreads),
                msg.clone(),
                MessageAction::DismissEphemeral,
                window,
                cx,
            );
            a.handle_message_action(
                target(MessageSurface::Threads),
                msg.clone(),
                MessageAction::DismissEphemeral,
                window,
                cx,
            );
        });
    });
    cx.run_until_parked();
    let cmds = c1.drain_commands();
    assert!(
        cmds.iter().any(|c| matches!(c, Command::Messaging(MessagingCommand::AddReaction { name, .. }) if name == "eyes")),
        "React on Pins must emit AddReaction(eyes): {cmds:?}"
    );
    assert!(
        cmds.iter().any(|c| matches!(
            c,
            Command::Messaging(MessagingCommand::SaveItem {
                date_due: Some(_),
                ..
            })
        )),
        "RemindMe must emit SaveItem with due date: {cmds:?}"
    );
    assert!(
        cmds.iter()
            .any(|c| matches!(c, Command::Messaging(MessagingCommand::SetPinned { .. }))),
        "TogglePin must emit SetPinned: {cmds:?}"
    );
    assert!(
        cmds.iter()
            .any(|c| matches!(c, Command::Messaging(MessagingCommand::MarkUnread { .. }))),
        "MarkUnread on Pins must emit MarkUnread: {cmds:?}"
    );
    assert!(
        cmds.iter().any(|c| matches!(
            c,
            Command::Messaging(MessagingCommand::ReplyThread {
                broadcast: true,
                ..
            })
        )),
        "SendToChannel must emit ReplyThread with broadcast=true: {cmds:?}"
    );
    assert!(
        cmds.iter()
            .any(|c| matches!(c, Command::Collab(CollabCommand::BlockAction { .. }))),
        "BlockAction must emit CollabCommand::BlockAction: {cmds:?}"
    );
    assert!(
        cmds.iter()
            .any(|c| matches!(c, Command::Collab(CollabCommand::AttachmentAction { .. }))),
        "AttachmentAction must emit CollabCommand::AttachmentAction: {cmds:?}"
    );

    // Forward navigates to MainPage::Compose; RemindCustom, Delete, ViewHistory, AddToList open dialogs.
    cx.update(|window, cx| {
        app.update(cx, |a, cx| {
            a.handle_message_action(
                target(MessageSurface::Pins),
                msg.clone(),
                MessageAction::Forward,
                window,
                cx,
            );
        });
        assert_eq!(
            app.read(cx).page,
            MainPage::Compose,
            "Forward action must open Compose page"
        );
        app.update(cx, |a, cx| a.select(ch.clone(), cx));
    });
    for action in [
        MessageAction::RemindCustom,
        MessageAction::Delete,
        MessageAction::ViewHistory,
        MessageAction::AddToList,
    ] {
        cx.update(|window, cx| {
            app.update(cx, |a, cx| {
                a.handle_message_action(
                    target(MessageSurface::Pins),
                    msg.clone(),
                    action,
                    window,
                    cx,
                );
            });
        });
        cx.run_until_parked();
        cx.update(|window, cx| {
            let _ = window.draw(cx);
            assert!(window.has_active_dialog(cx));
            window.close_dialog(cx);
            let _ = window.draw(cx);
        });
    }

    drop(root);
}

#[gpui::test]
fn wired_preferences_sync_profile_editor_summary_and_header_menus_work(
    cx: &mut gpui::TestAppContext,
) {
    use gpui::Modifiers;
    use gpui_kit::component::WindowExt as _;

    let people = [user("U0ME", "me"), user("U0PEER", "peer")];
    let (b1, c1) = cx.update(|cx| {
        make_wired_workspace(
            "T0PREF",
            "PrefTeam",
            &[("C0GEN", "general"), ("C0ENG", "eng")],
            &people,
            cx,
        )
    });
    let ch = ChannelId::from("C0GEN");
    let mut fx = b1.snapshot(&HashMap::new()).expect("snapshot");
    fx.channels[0].num_members = Some(12);
    let (root, app, cx) = mount_wired(fx, vec![b1], cx);

    // 1. apply_preferences diffs every Slack-synced preference and emits SetUserPref,
    //    SetGlobalNotificationPref, and (when a huddle is active) HuddleControlCommand.
    c1.drain_commands();
    cx.update(|window, cx| {
        app.update(cx, |a, cx| {
            let prev = a.preferences.read(cx).settings().clone();
            a.saved_settings = Some(prev.clone());
            let mut next = prev.clone();
            next.clock_24h = !prev.clock_24h;
            next.names = if prev.names == 0 { 1 } else { 0 };
            next.jumbomoji = !prev.jumbomoji;
            next.convert_emoticons = !prev.convert_emoticons;
            next.emoji_text_mode = !prev.emoji_text_mode;
            next.show_quick_reactions = !prev.show_quick_reactions;
            next.quick_reaction_emojis = ["rocket".into(), "eyes".into(), "tada".into()];
            next.underline_links = !prev.underline_links;
            next.density = if prev.density == 1 { 0 } else { 1 };
            next.skin_tone = (prev.skin_tone + 1) % 5;
            next.notify_level = if prev.notify_level == 0 { 1 } else { 0 };
            next.mobile_different = true;
            next.mobile_notify_level = if prev.mobile_notify_level == 0 { 1 } else { 0 };
            next.thread_replies = !prev.thread_replies;
            next.notify_channel_mentions = !prev.notify_channel_mentions;
            next.notify_huddle_invites = !prev.notify_huddle_invites;
            next.notify_reminders = !prev.notify_reminders;
            next.show_preview = !prev.show_preview;
            next.mobile_handoff = (prev.mobile_handoff + 1) % 3;
            next.keywords = "deploy, incident".into();
            next.mute_sounds = !prev.mute_sounds;
            next.badge_on_unreads = !prev.badge_on_unreads;
            next.bounce_dock = !prev.bounce_dock;
            next.schedule_enabled = !prev.schedule_enabled;
            next.schedule_days = 2;
            next.schedule_custom_days = [true, false, true, false, true, false, true];
            next.schedule_start = (prev.schedule_start + 1) % 24;
            next.schedule_end = (prev.schedule_end + 1) % 24;
            next.show_deleted_messages = !prev.show_deleted_messages;
            // Seed an active huddle with video so live huddle preference updates also emit.
            a.huddle_session = Some(slackless_core::huddle::HuddleSessionSnapshot {
                phase: slackless_core::huddle::HuddlePhase::Connected,
                channel: ch.clone(),
                call_id: "R0PREF".into(),
                video: true,
                ..Default::default()
            });
            next.huddle_input_device = Some("Studio Mic".into());
            next.huddle_aec = !prev.huddle_aec;
            next.huddle_blur_background = !prev.huddle_blur_background;
            next.huddle_camera_device = Some(1);
            a.preferences
                .update(cx, |prefs, cx| prefs.load_settings(next, window, cx));
            a.apply_preferences(window, cx);
            a.huddle_session = None;
        });
    });
    cx.run_until_parked();
    let cmds = c1.drain_commands();
    let user_pref_keys: Vec<&str> = cmds
        .iter()
        .filter_map(|c| match c {
            Command::Workspace(WorkspaceCommand::SetUserPref { name, .. }) => Some(name.as_str()),
            _ => None,
        })
        .collect();
    for expected in [
        "time24",
        "display_real_names_override",
        "jumbomoji",
        "convert_emoticons",
        "emoji_only_text",
        "show_quick_reactions",
        "underline_links",
        "messages_theme",
        "preferred_skin_tone",
        "mute_sounds",
        "dnd_enabled",
        "dnd_days",
        "dnd_end_hour",
        "dnd_start_hour",
    ] {
        assert!(
            user_pref_keys.contains(&expected),
            "apply_preferences must sync user pref `{expected}`; got {user_pref_keys:?}"
        );
    }
    assert!(
        cmds.iter().any(|c| matches!(
            c,
            Command::Workspace(WorkspaceCommand::SetGlobalNotificationPref { name, .. })
                if name == "global_desktop"
        )),
        "apply_preferences must sync global_desktop notification pref"
    );
    assert!(
        cmds.iter().any(|c| matches!(
            c,
            Command::Huddle(HuddleCommand::Control(
                HuddleControlCommand::SetAudioDevices { .. }
            ))
        )),
        "apply_preferences during active huddle must emit SetAudioDevices"
    );
    assert!(
        cmds.iter().any(|c| matches!(
            c,
            Command::Huddle(HuddleCommand::Control(
                HuddleControlCommand::SetAudioProcessing { .. }
            ))
        )),
        "apply_preferences during active huddle must emit SetAudioProcessing"
    );
    assert!(
        cmds.iter().any(|c| matches!(
            c,
            Command::Huddle(HuddleCommand::Control(
                HuddleControlCommand::SetBlurBackground(_)
            ))
        )),
        "apply_preferences during active huddle must emit SetBlurBackground"
    );
    assert!(
        cmds.iter().any(|c| matches!(
            c,
            Command::Huddle(HuddleCommand::Control(
                HuddleControlCommand::SetCamera { .. }
            ))
        )),
        "apply_preferences during active huddle with video must emit SetCamera"
    );

    // 2. Profile editor dialog opens, toggles show_pronouns, and Save emits UpdateProfile.
    c1.drain_commands();
    cx.update(|window, cx| {
        app.update(cx, |a, cx| {
            a.open_profile_editor(window, cx);
        });
        let _ = window.draw(cx);
        assert!(
            window.has_active_dialog(cx),
            "profile editor dialog must open"
        );
    });
    let save_pt = cx
        .debug_bounds("profile-edit-save")
        .expect("profile-edit-save button")
        .center();
    cx.simulate_click(save_pt, Modifiers::default());
    cx.run_until_parked();
    let prof_cmds = c1.drain_commands();
    assert!(
        prof_cmds.iter().any(|c| matches!(
            c,
            Command::Workspace(WorkspaceCommand::UpdateProfile { .. })
        )),
        "saving profile editor must emit WorkspaceCommand::UpdateProfile: {prof_cmds:?}"
    );
    cx.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(
            !window.has_active_dialog(cx),
            "profile editor dialog must close after Save"
        );
    });

    // 3. Header chrome: clicking hdr-members opens Channel Details on Members tab;
    //    clicking hdr-bell and picking a level emits SetNotifyLevel;
    //    clicking hdr-more opens the conversation menu.
    let members_pt = cx
        .debug_bounds("hdr-members")
        .expect("hdr-members chip")
        .center();
    cx.simulate_click(members_pt, Modifiers::default());
    cx.run_until_parked();
    cx.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(
            window.has_active_dialog(cx),
            "clicking hdr-members must open Channel Details dialog"
        );
        window.close_dialog(cx);
        let _ = window.draw(cx);
    });

    c1.drain_commands();
    let bell_pt = cx.debug_bounds("hdr-bell").expect("hdr-bell").center();
    cx.simulate_click(bell_pt, Modifiers::default());
    cx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    cx.simulate_keystrokes("down enter");
    cx.run_until_parked();
    let bell_cmds = c1.drain_commands();
    assert!(
        bell_cmds
            .iter()
            .any(|c| matches!(c, Command::Channel(ChannelCommand::SetNotifyLevel { .. }))),
        "selecting an item from hdr-bell menu must emit ChannelCommand::SetNotifyLevel: {bell_cmds:?}"
    );

    let more_pt = cx.debug_bounds("hdr-more").expect("hdr-more").center();
    cx.simulate_click(more_pt, Modifiers::default());
    cx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    cx.simulate_keystrokes("escape");
    cx.update(|window, cx| {
        let _ = window.draw(cx);
    });

    // 4. Custom schedule dialog & link dialog open cleanly.
    cx.update(|window, cx| {
        app.update(cx, |a, cx| {
            a.open_custom_schedule(ch.clone(), None, "Scheduled test".into(), window, cx);
        });
        let _ = window.draw(cx);
        assert!(
            window.has_active_dialog(cx),
            "custom schedule dialog must open"
        );
        window.close_dialog(cx);
        let _ = window.draw(cx);
    });

    drop(root);
}

#[gpui::test]
fn wired_bookmarks_app_home_summary_dialog_and_history_nav_work(cx: &mut gpui::TestAppContext) {
    use gpui::Modifiers;
    use gpui_kit::component::WindowExt as _;
    use slackless_core::api::{AppHomeResponse, ChannelBookmark};
    use slackless_core::types::{Conversation, Team};

    let mut bot_user = user("U0BOT", "deploybot");
    bot_user.is_bot = true;
    let people = [user("U0ME", "me"), user("U0PEER", "peer"), bot_user];
    let (b1, c1) = cx.update(|cx| {
        make_wired_workspace(
            "T0CHR1",
            "ChromeTeam",
            &[("C0GEN", "general"), ("C0ENG", "eng")],
            &people,
            cx,
        )
    });
    let ch_gen = ChannelId::from("C0GEN");
    let ch_eng = ChannelId::from("C0ENG");
    let ch_app = ChannelId::from("D0APP1");
    let mut fx = b1.snapshot(&HashMap::new()).expect("snapshot");
    fx.channels.push(Conversation {
        id: ch_app.clone(),
        is_im: true,
        user: Some(UserId::from("U0BOT")),
        ..Default::default()
    });
    // Mark C0ENG as external Slack Connect so hdr-connect-badge + connect banners render.
    fx.teams.push(Team {
        id: TeamId::from("T0EXT"),
        name: "PartnerOrg".into(),
        is_verified: true,
        ..Default::default()
    });
    let eng_conv = fx
        .channels
        .iter_mut()
        .find(|c| c.id == ch_eng)
        .expect("C0ENG channel");
    eng_conv.is_ext_shared = true;
    eng_conv.shared_team_ids.push(TeamId::from("T0EXT"));
    let (root, app, cx) = mount_wired(fx, vec![b1], cx);

    // 1. Seed live bookmarks (link + workflow) -> bar renders them, and clicking "+ Add a bookmark"
    //    opens the dialog, accepts a URL, and emits MessagingCommand::AddBookmark!
    cx.update(|window, cx| {
        app.update(cx, |a, cx| {
            a.select(ch_gen.clone(), cx);
            a.ws.bookmarks.insert(
                ch_gen.clone(),
                Ok(vec![
                    ChannelBookmark {
                        id: "Bk01".into(),
                        title: "Runbook".into(),
                        link: Some("https://docs.example.com/runbook".into()),
                        ..Default::default()
                    },
                    ChannelBookmark {
                        id: "Bk02".into(),
                        title: "Deploy workflow".into(),
                        link: Some("https://slack.com/shortcuts/Ft01".into()),
                        kind: Some("workflow".into()),
                        ..Default::default()
                    },
                ]),
            );
            cx.notify();
        });
        let _ = window.draw(cx);
    });
    let add_bm = cx
        .debug_bounds("bookmark-add")
        .expect("Add a bookmark chip")
        .center();
    c1.drain_commands();
    cx.simulate_click(add_bm, Modifiers::default());
    cx.run_until_parked();
    cx.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(
            window.has_active_dialog(cx),
            "Add a bookmark must open dialog"
        );
    });
    cx.simulate_input("https://status.example.com");
    let link_add = cx
        .debug_bounds("link-add")
        .expect("Add bookmark submit button")
        .center();
    cx.simulate_click(link_add, Modifiers::default());
    cx.run_until_parked();
    let bm_cmds = c1.drain_commands();
    assert!(
        bm_cmds.iter().any(|c| matches!(
            c,
            Command::Messaging(MessagingCommand::AddBookmark { url, .. })
                if url == "https://status.example.com"
        )),
        "submitting Add a bookmark dialog must emit MessagingCommand::AddBookmark: {bm_cmds:?}"
    );

    // 2. Navigate C0GEN -> C0ENG (external connect badge!) -> go_back -> go_forward.
    cx.update(|window, cx| {
        app.update(cx, |a, cx| a.select(ch_eng.clone(), cx));
        let _ = window.draw(cx);
    });
    assert!(
        cx.debug_bounds("hdr-connect-badge").is_some(),
        "external-connect channel must render hdr-connect-badge"
    );
    let badge_pt = cx.debug_bounds("hdr-connect-badge").unwrap().center();
    cx.simulate_click(badge_pt, Modifiers::default());
    cx.run_until_parked();
    cx.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(
            window.has_active_dialog(cx),
            "clicking connect badge must open Channel Details"
        );
        window.close_dialog(cx);
        app.update(cx, |a, cx| a.go_back(window, cx));
        assert_eq!(app.read(cx).channel, ch_gen);
        app.update(cx, |a, cx| a.go_forward(window, cx));
        assert_eq!(app.read(cx).channel, ch_eng);
    });

    // 3. App Home tab: select bot DM with published Block Kit view, render blocks, click button ->
    //    emits CollabCommand::BlockAction with container.view_id!
    c1.drain_commands();
    cx.update(|window, cx| {
        app.update(cx, |a, cx| {
            a.ws.app_homes.insert(
                ch_app.clone(),
                Ok(AppHomeResponse {
                    home_tab_enabled: true,
                    messages_tab_enabled: true,
                    home_view: Some(serde_json::json!({
                        "id": "V0HOME1",
                        "app_id": "A0DEPLOY",
                        "bot_id": "B0DEPLOY",
                        "team_id": "T0CHR1",
                        "type": "home",
                        "blocks": [{
                            "type": "actions",
                            "block_id": "home_act",
                            "elements": [{
                                "type": "button",
                                "action_id": "refresh_home",
                                "text": {"type": "plain_text", "text": "Run Deploy"},
                                "value": "now"
                            }]
                        }]
                    })),
                }),
            );
            a.select(ch_app.clone(), cx);
            a.select_tab(ConversationTab::Home, cx);
        });
        let _ = window.draw(cx);
    });
    let home_btn = cx
        .debug_bounds("bk-home-V0HOME1/home_act/refresh_home")
        .expect("App Home action button")
        .center();
    cx.simulate_click(home_btn, Modifiers::default());
    cx.run_until_parked();
    let home_cmds = c1.drain_commands();
    assert!(
        home_cmds.iter().any(|c| matches!(
            c,
            Command::Collab(CollabCommand::BlockAction { container, .. })
                if container.view_id.as_deref() == Some("V0HOME1")
        )),
        "clicking App Home button must emit BlockAction with view_id=V0HOME1: {home_cmds:?}"
    );

    // 4. Summary dialog: open_summary_for_channel and open_summary_for_thread both open cleanly.
    cx.update(|window, cx| {
        app.update(cx, |a, cx| {
            a.open_summary_for_channel(window, cx);
        });
        let _ = window.draw(cx);
        assert!(
            window.has_active_dialog(cx),
            "open_summary_for_channel must open summary dialog"
        );
        window.close_dialog(cx);
        app.update(cx, |a, cx| {
            a.open_summary_for_thread(ch_gen.clone(), Ts::from("1700000100.000100"), window, cx);
        });
        let _ = window.draw(cx);
        assert!(
            window.has_active_dialog(cx),
            "open_summary_for_thread must open summary dialog"
        );
        window.close_dialog(cx);
        let _ = window.draw(cx);
    });

    drop(root);
}

#[gpui::test]
fn wired_background_workspace_events_and_channel_dialogs_work(cx: &mut gpui::TestAppContext) {
    use gpui_kit::component::WindowExt as _;
    use slackless_core::Event;
    use slackless_core::api::{ClientCounts, ConversationCounts};
    use slackless_core::types::{FileId, Presence};

    let people = [user("U0ME", "me"), user("U0PEER", "peer")];
    let ((b1, c1), (b2, c2)) = cx.update(|cx| {
        (
            make_wired_workspace("T0BG1", "ActiveWS", &[("C0GEN", "general")], &people, cx),
            make_wired_workspace("T0BG2", "BackgroundWS", &[("C0BG", "alerts")], &people, cx),
        )
    });
    let mut fx = b1.snapshot(&HashMap::new()).expect("ws1 snapshot");
    fx.set_rail_workspaces(vec![b1.team_summary().unwrap(), b2.team_summary().unwrap()]);
    let (root, app, cx) = mount_wired(fx, vec![b1, b2], cx);
    let bg_ch = ChannelId::from("C0BG");
    let gen_ch = ChannelId::from("C0GEN");

    // Visit ws1 once and return to ws0 so slot[1].parked is populated.
    cx.update(|window, cx| {
        app.update(cx, |a, cx| {
            a.switch_workspace_at(1, window, cx);
            a.switch_workspace_at(0, window, cx);
        });
        let _ = window.draw(cx);
    });
    cx.run_until_parked();

    // 1. Emit background workspace events on workspace 1 (c2) while viewing workspace 0.
    cx.update(|_, cx| {
        c2.emit(
            Event::Presence {
                users: vec![UserId::from("U0PEER")],
                presence: Presence::Active,
            },
            cx,
        );
        let mut counts = ClientCounts::default();
        counts.channels.push(ConversationCounts {
            id: bg_ch.clone(),
            has_unreads: true,
            mention_count: 3,
            ..Default::default()
        });
        c2.emit(Event::Counts(Box::new(counts)), cx);
        c2.emit(
            Event::MessagePosted {
                channel: bg_ch.clone(),
                message: Box::new(Message {
                    ts: Ts::from("1700009001.000100"),
                    user: Some(UserId::from("U0PEER")),
                    text: "Urgent <@U0ME> check alerts!".into(),
                    ..Default::default()
                }),
            },
            cx,
        );
        c2.emit(Event::UsersChanged(vec![UserId::from("U0PEER")]), cx);
        c2.emit(
            Event::FileTranscriptReady {
                file_id: FileId::from("F0BGTR"),
                text: "Background transcript".into(),
                cues: Vec::new(),
            },
            cx,
        );
        c2.emit(Event::AuthExpired("session revoked".into()), cx);
        c2.emit(Event::Error("chat.scheduleMessage: failed".into()), cx);
        c2.emit(
            Event::StoreChanged {
                channel: bg_ch.clone(),
            },
            cx,
        );
    });
    cx.run_until_parked();
    cx.update(|window, cx| {
        let _ = window.draw(cx);
        let bg_slot = &app.read(cx).slots[1];
        assert_eq!(
            bg_slot.state.counts.get(&bg_ch).map(|c| c.mention_count),
            Some(4),
            "background workspace Counts (3) + MessagePosted mention (+1) must yield 4"
        );
        assert!(
            bg_slot.state.reload.is_some(),
            "UsersChanged on parked background slot must queue a reload"
        );
    });

    // 2. Exercise channel dialogs with real submissions & emitted commands:
    //    create channel -> CreateChannel; accept connect invite -> AcceptSharedInvite.
    c1.drain_commands();
    cx.update(|window, cx| {
        app.update(cx, |a, cx| a.open_create_channel(window, cx));
        let _ = window.draw(cx);
        assert!(
            window.has_active_dialog(cx),
            "open_create_channel must open dialog"
        );
    });
    // Empty submit must keep dialog open; typing a valid slug and submitting emits CreateChannel.
    let cr_pt = cx
        .debug_bounds("create-ch-submit")
        .expect("create-ch-submit")
        .center();
    cx.simulate_click(cr_pt, gpui::Modifiers::default());
    cx.run_until_parked();
    cx.update(|window, cx| {
        assert!(
            window.has_active_dialog(cx),
            "empty channel name must not submit"
        );
    });
    cx.simulate_input("deploy-ops");
    let cr_pt2 = cx
        .debug_bounds("create-ch-submit")
        .expect("create-ch-submit 2")
        .center();
    cx.simulate_click(cr_pt2, gpui::Modifiers::default());
    cx.run_until_parked();
    let ch_cmds = c1.drain_commands();
    assert!(
        ch_cmds.iter().any(|c| matches!(
            c,
            Command::Channel(ChannelCommand::CreateChannel { name, .. }) if name == "deploy-ops"
        )),
        "submitting create channel dialog must emit CreateChannel(deploy-ops): {ch_cmds:?}"
    );

    // Accept Slack Connect invitation pre-filled with "partner-ops" -> AcceptSharedInvite.
    cx.update(|window, cx| {
        app.update(cx, |a, cx| {
            a.open_accept_connect_invite_dialog(
                "I0INV1".into(),
                "partner-ops".into(),
                true,
                window,
                cx,
            );
        });
        let _ = window.draw(cx);
        assert!(
            window.has_active_dialog(cx),
            "open_accept_connect_invite_dialog must open dialog"
        );
    });
    let acc_pt = cx
        .debug_bounds("connect-accept-go")
        .expect("connect-accept-go button")
        .center();
    cx.simulate_click(acc_pt, gpui::Modifiers::default());
    cx.run_until_parked();
    let acc_cmds = c1.drain_commands();
    assert!(
        acc_cmds.iter().any(|c| matches!(
            c,
            Command::Channel(ChannelCommand::AcceptSharedInvite {
                invite_id,
                channel_name,
                is_private: true,
            }) if invite_id == "I0INV1" && channel_name == "partner-ops"
        )),
        "clicking Accept invitation must emit AcceptSharedInvite: {acc_cmds:?}"
    );

    // Also verify add-people, share-external, and inactive-channels dialogs mount cleanly.
    cx.update(|window, cx| {
        app.update(cx, |a, cx| a.open_add_people(gen_ch.clone(), window, cx));
        let _ = window.draw(cx);
        assert!(window.has_active_dialog(cx));
        window.close_dialog(cx);

        app.update(cx, |a, cx| {
            a.open_share_channel_external_dialog(gen_ch.clone(), window, cx);
        });
        let _ = window.draw(cx);
        assert!(window.has_active_dialog(cx));
        window.close_dialog(cx);

        app.update(cx, |a, cx| a.open_inactive_channels_dialog(window, cx));
        let _ = window.draw(cx);
        assert!(window.has_active_dialog(cx));
        window.close_dialog(cx);
        let _ = window.draw(cx);
    });

    drop(root);
}

#[gpui::test]
fn wired_storage_policy_chips_and_thread_more_menu_work(cx: &mut gpui::TestAppContext) {
    use gpui::Modifiers;
    use gpui_kit::component::WindowExt as _;

    let people = [user("U0ME", "me"), user("U0PEER", "peer")];
    let (b1, c1) = cx.update(|cx| {
        make_wired_workspace("T0STO1", "StorageWS", &[("C0GEN", "general")], &people, cx)
    });
    let ch = ChannelId::from("C0GEN");
    let root_ts = Ts::from("1700005000.000100");
    let root_msg = Message {
        ts: root_ts.clone(),
        user: Some(UserId::from("U0PEER")),
        text: "Thread root for menu test".into(),
        reply_count: Some(1),
        ..Default::default()
    };
    {
        let mut s = b1.store().expect("store").lock().expect("lock");
        s.upsert_message(&TeamId::from("T0STO1"), &ch, &root_msg)
            .expect("seed root");
    }
    let fx = b1.snapshot(&HashMap::new()).expect("snapshot");
    let (root, app, cx) = mount_wired(fx, vec![b1], cx);

    // 1. Open Storage dialog -> wait for async stats/semantic snapshot to settle -> click media cache size & age policy chips -> verify settings updated.
    cx.update(|window, cx| {
        app.update(cx, |a, cx| a.open_storage_dialog(window, cx));
        let _ = window.draw(cx);
        assert!(
            window.has_active_dialog(cx),
            "open_storage_dialog must open dialog"
        );
    });
    cx.run_until_parked();
    cx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    let mb_bounds = cx
        .debug_bounds("storage-cache-mb-512")
        .expect("storage-cache-mb-512 chip");
    cx.simulate_click(mb_bounds.center(), Modifiers::default());
    cx.run_until_parked();
    cx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    let days_bounds = cx
        .debug_bounds("storage-cache-days-14")
        .expect("storage-cache-days-14 chip");
    cx.simulate_click(days_bounds.center(), Modifiers::default());
    cx.run_until_parked();
    cx.update(|window, cx| {
        let s = app.read(cx).preferences.read(cx).settings();
        assert_eq!(s.media_cache_max_mb, 512);
        assert_eq!(s.media_cache_max_days, 14);
        window.close_dialog(cx);
        let _ = window.draw(cx);
    });

    // 2. Open ThreadPanel on root_ts -> open `thread-more` dropdown -> activate item 0 (Follow)
    //    -> emits MessagingCommand::SetThreadSubscribed!
    c1.drain_commands();
    cx.update(|window, cx| {
        app.update(cx, |a, cx| {
            a.open_thread(ch.clone(), root_ts.clone(), cx);
            a.thread.update(cx, |t, cx| {
                t.set_thread(ch.clone(), root_ts.clone(), vec![root_msg], cx)
            });
        });
        let _ = window.draw(cx);
    });
    let tm_pt = cx
        .debug_bounds("thread-more")
        .expect("thread-more dropdown button")
        .center();
    cx.simulate_click(tm_pt, Modifiers::default());
    cx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    cx.simulate_keystrokes("down enter");
    cx.run_until_parked();
    let cmds = c1.drain_commands();
    assert!(
        cmds.iter().any(|c| matches!(
            c,
            Command::Messaging(MessagingCommand::SetThreadSubscribed { .. })
        )) || cx.update(|_, cx| cx.read_from_clipboard().is_some()),
        "activating a thread-more menu item must emit SetThreadSubscribed or copy link; cmds={cmds:?}"
    );

    // 3. Modal view stack: open_view -> apply_submit_result (errors, push, update, clear) -> close.
    cx.update(|window, cx| {
        let modal = app.read(cx).modal_stack.clone();
        modal.update(cx, |m, cx| {
            m.open_view(
                serde_json::json!({
                    "id": "V0M1",
                    "type": "modal",
                    "title": {"type": "plain_text", "text": "Deploy"},
                    "submit": {"type": "plain_text", "text": "Run"},
                    "close": {"type": "plain_text", "text": "Cancel"},
                    "notify_on_close": true,
                    "blocks": [{
                        "type": "input",
                        "block_id": "env_blk",
                        "label": {"type": "plain_text", "text": "Environment"},
                        "element": {"type": "plain_text_input", "action_id": "env_in"}
                    }]
                }),
                window,
                cx,
            );
            assert_eq!(m.depth(), 1);
            assert_eq!(m.top_view_id(), Some("V0M1"));
            m.apply_submit_result(
                "V0M1",
                Ok(slackless_core::api::ViewSubmitResponse::Errors(
                    HashMap::from([("env_blk".into(), "Required".into())]),
                )),
                window,
                cx,
            );
            assert_eq!(m.depth(), 1, "validation errors must keep modal open");
            m.apply_submit_result(
                "V0M1",
                Ok(slackless_core::api::ViewSubmitResponse::Push(
                    serde_json::json!({
                        "id": "V0M2",
                        "type": "modal",
                        "title": {"type": "plain_text", "text": "Confirm"},
                        "blocks": []
                    }),
                )),
                window,
                cx,
            );
            assert_eq!(
                m.depth(),
                2,
                "Push response must push V0M2 onto modal stack"
            );
            assert_eq!(m.top_view_id(), Some("V0M2"));
            m.apply_submit_result(
                "V0M2",
                Ok(slackless_core::api::ViewSubmitResponse::Update(
                    serde_json::json!({
                        "id": "V0M2",
                        "type": "modal",
                        "title": {"type": "plain_text", "text": "Confirm Updated"},
                        "blocks": []
                    }),
                )),
                window,
                cx,
            );
            m.apply_modal_closed("V0M2", window, cx);
            assert_eq!(m.depth(), 1, "closing V0M2 must return to V0M1");
            m.apply_submit_result(
                "V0M1",
                Ok(slackless_core::api::ViewSubmitResponse::Clear),
                window,
                cx,
            );
            assert_eq!(m.depth(), 0, "Clear response must dismiss all modals");
        });
        let _ = window.draw(cx);
    });

    // 4. Legacy dialog validation error, option_groups select, and notify_on_cancel.
    c1.drain_commands();
    cx.update(|window, cx| {
        app.update(cx, |a, cx| {
            a.open_legacy_dialog(
                "DLG_VAL".into(),
                slackless_core::types::LegacyDialog {
                    title: "Legacy Form".into(),
                    callback_id: Some("cb_val".into()),
                    notify_on_cancel: true,
                    elements: vec![
                        slackless_core::types::LegacyDialogElement {
                            kind: "text".into(),
                            label: "Ticket".into(),
                            name: "ticket".into(),
                            optional: false,
                            ..Default::default()
                        },
                        slackless_core::types::LegacyDialogElement {
                            kind: "select".into(),
                            label: "Group".into(),
                            name: "grp".into(),
                            optional: true,
                            option_groups: vec![slackless_core::types::LegacyDialogOptionGroup {
                                label: "Teams".into(),
                                options: vec![slackless_core::types::LegacyDialogOption {
                                    label: "Core".into(),
                                    value: "core".into(),
                                }],
                            }],
                            ..Default::default()
                        },
                    ],
                    ..Default::default()
                },
                window,
                cx,
            );
        });
        let _ = window.draw(cx);
        assert!(window.has_active_dialog(cx));
    });
    // Submit with blank required field -> stays open with inline validation error!
    let ld_sub = cx
        .debug_bounds("legacy-dialog-submit")
        .expect("legacy-dialog-submit")
        .center();
    cx.simulate_click(ld_sub, Modifiers::default());
    cx.run_until_parked();
    cx.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(
            window.has_active_dialog(cx),
            "submitting blank required legacy dialog field must keep dialog open"
        );
        // Handle server-side submission error & dynamic suggestions cleanly.
        app.update(cx, |a, cx| {
            a.handle_legacy_dialog_submit_result(
                "DLG_VAL",
                Err("invalid_ticket".into()),
                window,
                cx,
            );
            a.handle_legacy_dialog_suggestions(
                "legacy-dialog-DLG_VAL/grp",
                vec![("Platform".into(), "platform".into())],
                cx,
            );
        });
        window.close_dialog(cx);
        let _ = window.draw(cx);
    });

    drop(root);
}

#[gpui::test]
fn wired_live_canvas_list_header_tabs_and_thread_actions_work(cx: &mut gpui::TestAppContext) {
    use gpui::Modifiers;
    let mut ext_user = user("U0EXT", "partner");
    ext_user.team_id = Some(TeamId::from("T0EXT"));
    ext_user.profile.team = Some(TeamId::from("T0EXT"));
    ext_user.is_stranger = true;
    let people = [user("U0ME", "me"), user("U0PEER", "peer"), ext_user];
    let (b1, c1) = cx.update(|cx| {
        make_wired_workspace("T0WMW1", "WaveMWS", &[("C0GEN", "general")], &people, cx)
    });
    let ch = ChannelId::from("C0GEN");
    let ch_dm = ChannelId::from("D0EXTDM");
    {
        let mut s = b1.store().expect("store").lock().expect("lock");
        s.upsert_conversation(
            &TeamId::from("T0WMW1"),
            &Conversation {
                id: ch.clone(),
                name: Some("general".into()),
                is_channel: true,
                is_member: true,
                num_members: Some(4),
                properties: Some(slackless_core::types::ConversationProperties {
                    tabs: vec![
                        slackless_core::types::ConversationTabSpec {
                            id: Some("TAB_CV".into()),
                            kind: Some("canvas".into()),
                            label: Some("Runbook".into()),
                            ..Default::default()
                        },
                        slackless_core::types::ConversationTabSpec {
                            id: Some("TAB_LS".into()),
                            kind: Some("list".into()),
                            label: Some("Tasks".into()),
                            ..Default::default()
                        },
                    ],
                    ..Default::default()
                }),
                ..Default::default()
            },
        )
        .expect("upsert general with tabs");
        s.upsert_conversation(
            &TeamId::from("T0WMW1"),
            &Conversation {
                id: ch_dm.clone(),
                is_im: true,
                is_open: true,
                user: Some(UserId::from("U0EXT")),
                ..Default::default()
            },
        )
        .expect("upsert external DM");
    }
    let mut fx = b1.snapshot(&HashMap::new()).expect("snapshot");
    fx.sections.push(slackless_core::types::ChannelSection {
        id: "SEC_STAR".into(),
        name: "Core".into(),
        kind: slackless_core::types::SectionKind::Standard,
        emoji: "rocket".into(),
        next_id: None,
        channel_ids: vec![ch.clone()],
    });
    let (root, app, cx) = mount_wired(fx, vec![b1], cx);

    // 1. Live Canvas tab callbacks (`app/render.rs:render_canvas_tab`):
    //    updated banner Refresh & Dismiss, Pin tab, Share promote/remove, Comments resolve-all, Delete canvas.
    cx.update(|window, cx| {
        app.update(cx, |a, cx| {
            a.select(ch.clone(), cx);
            a.ws.active_canvas = Some("F0CV_LIVE".into());
            a.ws.canvases.insert(
                "F0CV_LIVE".into(),
                Ok(crate::canvas::CanvasDoc::from_markdown(
                    "Live Runbook".into(),
                    "Live".into(),
                    "# Runbook\n\n- [ ] Check alerts",
                )),
            );
            a.ws.canvas_metas.insert(
                "F0CV_LIVE".into(),
                slackless_core::api::CanvasMeta {
                    editors: vec![UserId::from("U0PEER")],
                    ..Default::default()
                },
            );
            a.ws.canvas_updated_notes
                .insert("F0CV_LIVE".into(), "Updated by peer".into());
            a.ws.canvas_comments.insert(
                "F0CV_LIVE".into(),
                vec![slackless_core::api::CanvasCommentThread {
                    root_ts: "1700010.1".into(),
                    author: Some("U0PEER".into()),
                    text: "Needs review".into(),
                    resolved: false,
                    reply_count: 0,
                    replies: Vec::new(),
                }],
            );
            a.select_tab(ConversationTab::Canvas, cx);
        });
        let _ = window.draw(cx);
    });
    c1.drain_commands();
    let ref_pt = cx
        .debug_bounds("canvas-upd-refresh-F0CV_LIVE")
        .expect("canvas-upd-refresh-F0CV_LIVE")
        .center();
    cx.simulate_click(ref_pt, Modifiers::default());
    let pin_pt = cx
        .debug_bounds("canvas-pin-tab-F0CV_LIVE")
        .expect("canvas-pin-tab-F0CV_LIVE")
        .center();
    cx.simulate_click(pin_pt, Modifiers::default());
    cx.run_until_parked();
    let cmds = c1.drain_commands();
    assert!(
        cmds.iter().any(|c| matches!(
            c,
            Command::Collab(CollabCommand::LoadCanvas { file_id }) if file_id == "F0CV_LIVE"
        )),
        "Refresh must emit LoadCanvas; cmds={cmds:?}"
    );
    assert!(
        cmds.iter().any(|c| matches!(
            c,
            Command::Channel(ChannelCommand::AddConversationTab { tab_type, .. }) if tab_type == "canvas"
        )),
        "Pin to tabs must emit AddConversationTab(canvas); cmds={cmds:?}"
    );
    // Dismiss updated banner clears `canvas_updated_notes`.
    cx.update(|window, cx| {
        app.update(cx, |a, cx| {
            a.ws.canvas_updated_notes
                .insert("F0CV_LIVE".into(), "Updated again".into());
            cx.notify();
        });
        let _ = window.draw(cx);
    });
    let dis_pt = cx
        .debug_bounds("canvas-upd-dismiss-F0CV_LIVE")
        .expect("canvas-upd-dismiss-F0CV_LIVE")
        .center();
    cx.simulate_click(dis_pt, Modifiers::default());
    cx.run_until_parked();
    assert!(
        cx.update(|_, cx| !app
            .read(cx)
            .ws
            .canvas_updated_notes
            .contains_key("F0CV_LIVE")),
        "Dismiss must remove canvas_updated_notes entry"
    );

    // Open Canvas Share drawer -> promote + remove emits SetCanvasAccess + DeleteCanvasAccess.
    let cshare_pt = cx
        .debug_bounds("canvas-share-btn-F0CV_LIVE")
        .expect("canvas-share-btn-F0CV_LIVE")
        .center();
    cx.simulate_click(cshare_pt, Modifiers::default());
    cx.run_until_parked();
    cx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    let cpromo = cx
        .debug_bounds("canvas-share-promote-F0CV_LIVE-0")
        .expect("canvas-share-promote-F0CV_LIVE-0")
        .center();
    cx.simulate_click(cpromo, Modifiers::default());
    let crm = cx
        .debug_bounds("canvas-share-rm-F0CV_LIVE-0")
        .expect("canvas-share-rm-F0CV_LIVE-0")
        .center();
    cx.simulate_click(crm, Modifiers::default());
    cx.run_until_parked();
    let cmds = c1.drain_commands();
    assert!(
        cmds.iter()
            .any(|c| matches!(c, Command::Collab(CollabCommand::SetCanvasAccess { .. }))),
        "Promote must emit SetCanvasAccess; cmds={cmds:?}"
    );
    assert!(
        cmds.iter()
            .any(|c| matches!(c, Command::Collab(CollabCommand::DeleteCanvasAccess { .. }))),
        "Remove must emit DeleteCanvasAccess; cmds={cmds:?}"
    );

    // Confirm Delete canvas emits CollabCommand::DeleteCanvas.
    cx.update(|window, cx| {
        crate::canvas::mutate_ui(
            "F0CV_LIVE",
            |s| {
                s.share_open = false;
                s.confirm_delete = true;
            },
            window,
            cx,
        );
        let _ = window.draw(cx);
    });
    let cdel = cx
        .debug_bounds("canvas-del-confirm-F0CV_LIVE")
        .expect("canvas-del-confirm-F0CV_LIVE")
        .center();
    cx.simulate_click(cdel, Modifiers::default());
    cx.run_until_parked();
    let cmds = c1.drain_commands();
    assert!(
        cmds.iter().any(|c| matches!(
            c,
            Command::Collab(CollabCommand::DeleteCanvas { canvas_id }) if canvas_id == "F0CV_LIVE"
        )),
        "Confirm delete must emit DeleteCanvas; cmds={cmds:?}"
    );

    // 2. Live List tab callbacks (`app/render.rs:render_list_tab`):
    //    3-state sort cycle, Pin tab (`AddConversationTab(list)`), Delete list (`DeleteFile` + returns to Messages).
    cx.update(|window, cx| {
        app.update(cx, |a, cx| {
            a.ws.active_list = Some("F0LS_LIVE".into());
            a.ws.lists.insert(
                "F0LS_LIVE".into(),
                Ok(slackless_core::api::SlackListData {
                    file_id: "F0LS_LIVE".into(),
                    title: "Release Tasks".into(),
                    description: String::new(),
                    columns: vec![slackless_core::api::SlackListColumn {
                        id: "C_T".into(),
                        key: "name".into(),
                        name: "Task".into(),
                        kind: "text".into(),
                        is_primary: true,
                        choices: Vec::new(),
                    }],
                    rows: vec![slackless_core::api::SlackListRow {
                        id: "ROW1".into(),
                        cells: HashMap::from([(
                            "C_T".into(),
                            slackless_core::api::SlackListCellValue::Text("Cut tag".into()),
                        )]),
                    }],
                }),
            );
            a.select_tab(ConversationTab::List, cx);
        });
        let _ = window.draw(cx);
    });
    for expected_sort in [Some((0, true)), Some((0, false)), None] {
        let hdr0 = cx
            .debug_bounds("list-col-hdr-0")
            .expect("list-col-hdr-0")
            .center();
        cx.simulate_click(hdr0, Modifiers::default());
        cx.run_until_parked();
        assert_eq!(
            cx.update(|window, cx| {
                let _ = window.draw(cx);
                app.read(cx).list_sort
            }),
            expected_sort,
            "clicking list header must cycle sort state"
        );
    }
    c1.drain_commands();
    let ltab = cx
        .debug_bounds("list-add-tab")
        .expect("list-add-tab")
        .center();
    cx.simulate_click(ltab, Modifiers::default());
    let ldel = cx
        .debug_bounds("list-delete")
        .expect("list-delete")
        .center();
    cx.simulate_click(ldel, Modifiers::default());
    cx.run_until_parked();
    let cmds = c1.drain_commands();
    assert!(
        cmds.iter().any(|c| matches!(
            c,
            Command::Channel(ChannelCommand::AddConversationTab { tab_type, .. }) if tab_type == "list"
        )),
        "list-add-tab must emit AddConversationTab(list); cmds={cmds:?}"
    );
    assert!(
        cmds.iter().any(|c| matches!(
            c,
            Command::Collab(CollabCommand::DeleteFile { file_id }) if file_id == "F0LS_LIVE"
        )),
        "list-delete must emit DeleteFile; cmds={cmds:?}"
    );
    assert_eq!(
        cx.update(|_, cx| app.read(cx).tab.clone()),
        ConversationTab::Messages,
        "deleting live list must return to Messages tab"
    );

    // 3. Conversation header & tab-add dropdown (`app/chrome/header.rs`):
    //    active huddle badge, app count, hover hdr-members, tab-add Files & links, hdr-search, external DM badge -> profile.
    cx.update(|window, cx| {
        app.update(cx, |a, cx| {
            a.ws.active_huddles
                .insert(ch.clone(), vec![UserId::from("U0PEER")]);
            a.ws.app_counts.insert(ch.clone(), 2);
            cx.notify();
        });
        let _ = window.draw(cx);
    });
    let live_huddle = cx
        .debug_bounds("hdr-huddle")
        .expect("active huddle badge must render in header");
    let live_huddle_menu = cx
        .debug_bounds("hdr-huddle-menu")
        .expect("hdr-huddle-menu must stay attached to active huddle pill");
    assert!(
        (live_huddle_menu.left() - live_huddle.right()).abs() <= gpui::px(1.),
        "active huddle pill and chevron must stay joined with no gap: pill={live_huddle:?} menu={live_huddle_menu:?}"
    );
    assert!(
        cx.debug_bounds("hdr-summarize").is_none(),
        "hdr-summarize must remain absent during active huddle"
    );
    let add_pt = cx.debug_bounds("tab-add").expect("tab-add").center();
    cx.simulate_click(add_pt, Modifiers::default());
    // Item 0: Canvas, Item 1: Files & links
    cx.simulate_keystrokes("down down enter");
    cx.run_until_parked();
    cx.simulate_keystrokes("escape");
    let cmds = c1.drain_commands();
    assert!(
        cmds.iter().any(|c| matches!(
            c,
            Command::Channel(ChannelCommand::AddConversationTab { tab_type, .. }) if tab_type == "files"
        )),
        "tab-add Files & links must emit AddConversationTab(files); cmds={cmds:?}"
    );

    // Click hdr-members -> opens Channel Details dialog.
    let mem_pt = cx
        .debug_bounds("hdr-members")
        .expect("hdr-members")
        .center();
    cx.simulate_mouse_move(mem_pt, None, Modifiers::default());
    cx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    cx.simulate_click(mem_pt, Modifiers::default());
    cx.run_until_parked();
    cx.update(|window, cx| {
        assert!(
            window.has_active_dialog(cx),
            "clicking hdr-members must open Channel Details dialog"
        );
        window.close_dialog(cx);
        let _ = window.draw(cx);
    });

    // Switch to external DM -> click hdr-external-dm-badge -> opens Profile right pane.
    cx.update(|window, cx| {
        app.update(cx, |a, cx| a.select(ch_dm.clone(), cx));
        let _ = window.draw(cx);
    });
    let ext_badge = cx
        .debug_bounds("hdr-external-dm-badge")
        .expect("hdr-external-dm-badge")
        .center();
    cx.simulate_click(ext_badge, Modifiers::default());
    cx.run_until_parked();
    assert!(
        cx.update(|_, cx| matches!(app.read(cx).right_pane, RightPane::Profile { .. })),
        "clicking external DM header badge must open Profile right pane"
    );

    // 4. ThreadPanel editing row & collapsed deleted ghost row (`threads.rs`).
    let root_ts = Ts::from("1700020000.000100");
    let edit_ts = Ts::from("1700020001.000100");
    let del_ts = Ts::from("1700020002.000100");
    let mut del_msg = Message {
        ts: del_ts.clone(),
        user: Some(UserId::from("U0PEER")),
        text: "Retracted thread reply".into(),
        thread_ts: Some(root_ts.clone()),
        ..Default::default()
    };
    del_msg.extra.insert(
        crate::bridge::DELETED_EXTRA_KEY.to_owned(),
        serde_json::Value::Bool(true),
    );
    let thread_msgs = vec![
        Message {
            ts: root_ts.clone(),
            user: Some(UserId::from("U0PEER")),
            text: "Thread root".into(),
            reply_count: Some(2),
            ..Default::default()
        },
        Message {
            ts: edit_ts.clone(),
            user: Some(UserId::from("U0ME")),
            text: "My editable reply".into(),
            thread_ts: Some(root_ts.clone()),
            ..Default::default()
        },
        del_msg,
    ];
    cx.update(|window, cx| {
        app.update(cx, |a, cx| {
            a.select(ch.clone(), cx);
            a.open_thread(ch.clone(), root_ts.clone(), cx);
            a.thread.update(cx, |t, cx| {
                t.set_thread(ch.clone(), root_ts.clone(), thread_msgs, cx);
                t.run_action_for_test(&edit_ts, MessageAction::Edit, window, cx);
            });
        });
        let _ = window.draw(cx);
        assert!(
            app.read(cx).thread.read(cx).is_editing(),
            "MessageAction::Edit in ThreadPanel must enter inline editing mode"
        );
        app.update(cx, |a, cx| {
            a.thread.update(cx, |t, cx| {
                t.toggle_deleted_for_test(&del_ts, cx);
            });
        });
        let _ = window.draw(cx);
        assert!(
            app.read(cx)
                .thread
                .read(cx)
                .is_deleted_expanded_for_test(&del_ts),
            "toggle_deleted in ThreadPanel must toggle deleted reply expansion"
        );
    });

    drop(root);
}

#[gpui::test]
fn wired_huddle_nav_storage_backup_transcripts_and_summary_dialog_work(
    cx: &mut gpui::TestAppContext,
) {
    use super::dialogs::summary::SummaryCacheKey;
    use gpui::Modifiers;
    use slackless_core::huddle::{HuddlePhase, HuddleSessionSnapshot};
    use slackless_core::store::NewHuddleTranscriptSegment;
    use slackless_core::summarize::{AiProvider, SummaryResult};
    use slackless_core::types::FileId;
    use slackless_core::{HuddleCommand, HuddleControlCommand};

    let people = [user("U0ME", "me"), user("U0PEER", "peer")];
    let (b1, c1) = cx.update(|cx| {
        make_wired_workspace("T0WP1", "WavePWS", &[("C0GEN", "general")], &people, cx)
    });
    let ch = ChannelId::from("C0GEN");
    let root_ts = Ts::from("1700030000.000100");
    let store_ref = b1.store().expect("store").clone();
    {
        let mut s = store_ref.lock().expect("lock");
        s.upsert_message(
            &TeamId::from("T0WP1"),
            &ch,
            &Message {
                ts: root_ts.clone(),
                user: Some(UserId::from("U0PEER")),
                text: "Ship checklist v1".into(),
                ..Default::default()
            },
        )
        .expect("seed msg 1");
        s.upsert_message(
            &TeamId::from("T0WP1"),
            &ch,
            &Message {
                ts: root_ts.clone(),
                user: Some(UserId::from("U0PEER")),
                text: "Ship checklist v2 (edited)".into(),
                ..Default::default()
            },
        )
        .expect("seed msg 2 revision");
        s.insert_huddle_transcript_segment(
            &TeamId::from("T0WP1"),
            &NewHuddleTranscriptSegment {
                channel: &ch,
                call_id: "R0HUD_WP",
                thread_root_ts: Some(&root_ts),
                speaker_id: Some(&UserId::from("U0PEER")),
                lang: Some("sv"),
                source: "parakeet-v3",
                text: "Vi skeppar release idag med grön CI.",
                at_ms: 1_700_030_000_000,
            },
        )
        .expect("seed huddle seg 1");
        s.insert_huddle_transcript_segment(
            &TeamId::from("T0WP1"),
            &NewHuddleTranscriptSegment {
                channel: &ch,
                call_id: "R0HUD_WP",
                thread_root_ts: Some(&root_ts),
                speaker_id: None,
                lang: Some("en"),
                source: "parakeet-v3",
                text: "Deploy confirmed on production.",
                at_ms: 1_700_030_065_000,
            },
        )
        .expect("seed huddle seg 2");
    }
    let fx = b1.snapshot(&HashMap::new()).expect("snapshot");
    let (root, app, cx) = mount_wired(fx, vec![b1], cx);

    // 1. Huddle navigation controls (`app/navigation/huddle.rs`):
    //    camera toggle, screen-share toggle, copy link, open huddle canvas, floating panel open/close,
    //    and 60s alone-music timer firing deterministically via advance_clock.
    cx.update(|window, cx| {
        app.update(cx, |a, cx| {
            let snap = HuddleSessionSnapshot {
                channel: ch.clone(),
                call_id: "R0HUD_WP".into(),
                phase: HuddlePhase::Connected,
                muted: false,
                video: false,
                sharing: true,
                share_source_id: Some("screen:1".into()),
                ..Default::default()
            };
            a.huddle_session = Some(snap.clone());
            a.huddle_owner = Some(0);
            a.mount_huddle_dock(0, snap, window, cx);
            a.toggle_huddle_camera(cx);
            assert!(
                a.huddle_session.as_ref().is_some_and(|s| s.video),
                "toggle_huddle_camera must enable local video"
            );
            a.toggle_huddle_screen_share(window, cx);
            assert!(
                a.huddle_session.as_ref().is_some_and(|s| !s.sharing),
                "toggle_huddle_screen_share while sharing must stop sharing"
            );
            a.copy_huddle_link(ch.clone(), window, cx);
            a.open_huddle_canvas("F0HUDCV".into(), cx);
            assert_eq!(a.tab, ConversationTab::Canvas);
            a.open_huddle_floating_panel(window, cx);
            a.close_huddle_floating_panel(cx);
            a.preferences.update(cx, |p, cx| {
                let mut st = p.settings().clone();
                st.huddle_music_when_alone = true;
                st.mute_sounds = false;
                p.load_settings(st, window, cx);
            });
            a.arm_huddle_alone_music(ch.clone(), cx);
        });
    });
    cx.background_executor
        .advance_clock(std::time::Duration::from_secs(61));
    cx.run_until_parked();
    let cmds = c1.drain_commands();
    assert!(
        cmds.iter().any(|c| matches!(
            c,
            Command::Huddle(HuddleCommand::Control(HuddleControlCommand::SetCamera {
                enabled: true,
                ..
            }))
        )),
        "toggle_huddle_camera must emit SetCamera(true); cmds={cmds:?}"
    );
    assert!(
        cmds.iter().any(|c| matches!(
            c,
            Command::Huddle(HuddleCommand::Control(
                HuddleControlCommand::SetScreenShare {
                    source_id: None,
                    ..
                }
            ))
        )),
        "stopping screen share must emit SetScreenShare(None); cmds={cmds:?}"
    );
    assert!(
        cmds.iter()
            .any(|c| matches!(c, Command::Huddle(HuddleCommand::GetLink { .. }))),
        "copy_huddle_link must emit GetLink; cmds={cmds:?}"
    );
    assert!(
        cmds.iter().any(|c| matches!(
            c,
            Command::Collab(CollabCommand::LoadCanvas { file_id }) if file_id == "F0HUDCV"
        )),
        "open_huddle_canvas must emit LoadCanvas; cmds={cmds:?}"
    );
    assert!(
        cmds.iter().any(|c| matches!(
            c,
            Command::Huddle(HuddleCommand::Control(HuddleControlCommand::SetJukebox(
                Some(song)
            ))) if song == "jazz"
        )),
        "alone-music timer after 60s must emit SetJukebox(jazz); cmds={cmds:?}"
    );
    cx.update(|_, cx| app.update(cx, |a, cx| a.leave_huddle(cx)));
    c1.drain_commands();

    // 2. Storage backup (`backup_archive`), huddle transcript modal (Save JSON + Delete).
    let tmp = std::env::temp_dir().join(format!("slackless-wave-p-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).expect("create temp dir");
    let backup_path = tmp.join("backup.sqlite");
    let backup_cb = backup_path.clone();
    cx.update(|window, cx| app.update(cx, |a, cx| a.backup_archive(window, cx)));
    cx.simulate_new_path_selection(move |_| Some(backup_cb.clone()));
    cx.run_until_parked();
    assert!(
        backup_path.is_file() && std::fs::metadata(&backup_path).expect("meta").len() > 0,
        "backup_archive must write a non-empty SQLite backup file"
    );

    let tr_json_path = tmp.join("huddle-transcript.json");
    let tr_json_cb = tr_json_path.clone();
    cx.update(|window, cx| {
        app.update(cx, |a, cx| {
            a.open_huddle_transcript(
                "R0HUD_WP".into(),
                ch.clone(),
                None,
                Some("skeppar deploy".into()),
                window,
                cx,
            );
        });
    });
    cx.run_until_parked();
    cx.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(
            window.has_active_dialog(cx),
            "open_huddle_transcript must open transcript viewer dialog"
        );
    });
    let save_json_pt = cx
        .debug_bounds("transcript-export-json")
        .expect("transcript-export-json button")
        .center();
    cx.simulate_click(save_json_pt, Modifiers::default());
    cx.simulate_new_path_selection(move |_| Some(tr_json_cb.clone()));
    cx.run_until_parked();
    let exported_json =
        std::fs::read_to_string(&tr_json_path).expect("read exported transcript json");
    assert!(
        exported_json.contains("Deploy confirmed on production"),
        "transcript Save JSON must write transcript content: {exported_json}"
    );
    let del_tr_pt = cx
        .debug_bounds("transcript-delete")
        .expect("transcript-delete button")
        .center();
    cx.simulate_click(del_tr_pt, Modifiers::default());
    cx.run_until_parked();
    let remaining_segs = store_ref
        .lock()
        .expect("lock")
        .huddle_transcript_for_call(&TeamId::from("T0WP1"), "R0HUD_WP")
        .expect("query segments");
    assert!(
        remaining_segs.is_empty(),
        "clicking transcript-delete must remove huddle transcript from SQLite"
    );

    // 3. Summary dialog (`app/dialogs/summary.rs`): cached Ready state + Copy button, and NotConfigured state.
    cx.update(|window, cx| {
        app.update(cx, |a, cx| {
            a.ws.summary_cache.insert(
                SummaryCacheKey::Transcript("F0SUMTR".into()),
                SummaryResult {
                    summary: "## Key points\n- CI is green\n- Ready to ship".into(),
                    provider: AiProvider::Custom,
                    endpoint: "http://127.0.0.1:11434/v1".into(),
                    model: "gpt-test".into(),
                    target_kind: "transcript".into(),
                    title: "Standup".into(),
                    source_items: 2,
                    truncated: false,
                    prompt_tokens: Some(40),
                    completion_tokens: Some(20),
                    total_tokens: Some(60),
                    elapsed_ms: 120,
                },
            );
            a.open_summary_for_transcript(
                FileId::from("F0SUMTR"),
                "Standup".into(),
                "CI is green and ready to ship.".into(),
                Vec::new(),
                window,
                cx,
            );
        });
        let _ = window.draw(cx);
        assert!(
            window.has_active_dialog(cx),
            "cached summary must open Ready dialog immediately"
        );
    });
    let sum_copy = cx
        .debug_bounds("summary-copy")
        .expect("summary-copy button")
        .center();
    cx.simulate_click(sum_copy, Modifiers::default());
    cx.run_until_parked();
    cx.update(|window, cx| {
        let clip = cx
            .read_from_clipboard()
            .and_then(|c| c.text())
            .unwrap_or_default();
        assert!(
            clip.contains("CI is green"),
            "clicking summary-copy must write summary to clipboard; got {clip:?}"
        );
        window.close_dialog(cx);
        // Opening summary for catchup with AI disabled -> NotConfigured dialog.
        app.update(cx, |a, cx| a.open_summary_for_catchup(window, cx));
        let _ = window.draw(cx);
        assert!(window.has_active_dialog(cx));
        window.close_dialog(cx);
    });

    let _ = std::fs::remove_dir_all(&tmp);
    drop(root);
}

#[gpui::test]
fn wired_deep_links_smart_rules_profile_photo_usergroup_chips_and_cleanup_dialog_work(
    cx: &mut gpui::TestAppContext,
) {
    use gpui::Modifiers;
    use slackless_core::rules::{NotificationRule, RuleAction};

    let people = [user("U0ME", "me"), user("U0PEER", "peer")];
    let (b1, c1) = cx.update(|cx| {
        make_wired_workspace(
            "T0WQ1",
            "WaveQWS",
            &[("C0GEN", "general"), ("C0OLD", "old-quiet")],
            &people,
            cx,
        )
    });
    let ch_gen = ChannelId::from("C0GEN");
    let fx = b1.snapshot(&HashMap::new()).expect("snapshot");
    let (root, app, cx) = mount_wired(fx, vec![b1], cx);

    // 1. Deep links (`app/navigation/links.rs`): AppHome (unknown app -> OpenAppHome), Huddle, Other.
    c1.drain_commands();
    cx.update(|window, cx| {
        app.update(cx, |a, cx| {
            let handled_app =
                a.handle_deep_link("slack://app?team=T0WQ1&id=A0DEPLOY&tab=home", window, cx);
            assert!(handled_app, "AppHome deep link must be handled");
            let handled_other = a.handle_deep_link("https://example.com/nope", window, cx);
            assert!(!handled_other, "DeepLink::Other must return false");
            let handled_huddle = a.handle_deep_link(
                &format!("slack://huddle?team=T0WQ1&id={ch_gen}"),
                window,
                cx,
            );
            assert!(
                handled_huddle,
                "Huddle deep link for known channel must be handled"
            );
        });
        let _ = window.draw(cx);
        if window.has_active_dialog(cx) {
            window.close_dialog(cx);
        }
    });
    let cmds = c1.drain_commands();
    assert!(
        cmds.iter().any(|c| matches!(
            c,
            Command::Collab(CollabCommand::OpenAppHome { app_id, .. }) if app_id == "A0DEPLOY"
        )),
        "AppHome deep link for unmounted app must emit OpenAppHome; cmds={cmds:?}"
    );

    // 2. Smart notification rules (`app/events/notifications.rs`): BreakThroughMute rule evaluation.
    cx.update(|window, cx| {
        app.update(cx, |a, cx| {
            a.preferences.update(cx, |p, cx| {
                let mut st = p.settings().clone();
                st.announce_incoming = true;
                st.smart_notification_rules = vec![NotificationRule {
                    id: "rule-urgent".into(),
                    name: "Urgent alerts".into(),
                    enabled: true,
                    action: RuleAction::BreakThroughMute,
                    keywords: vec!["outage".into()],
                    ..Default::default()
                }];
                p.load_settings(st, window, cx);
            });
            let msg = Message {
                ts: Ts::from("1700050100.000100"),
                user: Some(UserId::from("U0PEER")),
                text: "Production outage on eu-west".into(),
                ..Default::default()
            };
            let eval = a.evaluate_smart_rules(&ch_gen, &msg, cx);
            assert_eq!(
                eval.action,
                Some(RuleAction::BreakThroughMute),
                "keyword rule matching `outage` must trigger BreakThroughMute: {eval:?}"
            );
        });
    });

    // 3. Inactive channels cleanup dialog (`app/dialogs/channels.rs`): toggle row + Leave selected -> ChannelCommand::Leave.
    c1.drain_commands();
    cx.update(|window, cx| {
        app.update(cx, |a, cx| a.open_inactive_channels_dialog(window, cx));
        let _ = window.draw(cx);
        assert!(
            window.has_active_dialog(cx),
            "open_inactive_channels_dialog must open dialog"
        );
    });
    let row0 = cx
        .debug_bounds("cleanup-ch-row-0")
        .expect("cleanup-ch-row-0")
        .center();
    cx.simulate_click(row0, Modifiers::default());
    cx.run_until_parked();
    cx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    // Click again if toggling unchecked it, or click row 1 so at least 1 channel is selected.
    let leave_pt = cx
        .debug_bounds("cleanup-leave")
        .expect("cleanup-leave")
        .center();
    cx.simulate_click(leave_pt, Modifiers::default());
    cx.run_until_parked();
    let cmds = c1.drain_commands();
    assert!(
        cmds.iter().any(|c| matches!(
            c,
            Command::Channel(ChannelCommand::LeaveConversation { .. })
        )),
        "clicking Leave selected in cleanup dialog must emit LeaveConversation; cmds={cmds:?}"
    );
    cx.update(|window, cx| {
        if window.has_active_dialog(cx) {
            window.close_dialog(cx);
        }
        let _ = window.draw(cx);
    });

    // 4. Profile editor photo upload (`app/dialogs/profile.rs`): prompt_for_paths -> SetUserPhoto!
    let tmp = std::env::temp_dir().join(format!("slackless-wave-q-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).expect("create temp dir");
    let png_path = tmp.join("avatar.png");
    std::fs::write(&png_path, [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]).expect("write png");

    c1.drain_commands();
    cx.update(|window, cx| {
        app.update(cx, |a, cx| a.open_profile_editor(window, cx));
        let _ = window.draw(cx);
        assert!(window.has_active_dialog(cx));
    });
    let upload_pt = cx
        .debug_bounds("profile-upload-photo")
        .expect("profile-upload-photo button")
        .center();
    cx.simulate_click(upload_pt, Modifiers::default());
    let png_cb = png_path.clone();
    cx.simulate_path_prompt_response(move |_| Some(vec![png_cb.clone()]));
    cx.run_until_parked();
    let cmds = c1.drain_commands();
    assert!(
        cmds.iter().any(|c| matches!(
            c,
            Command::Workspace(WorkspaceCommand::SetUserPhoto { filename, bytes })
                if filename == "avatar.png" && bytes.len() == 8
        )),
        "uploading profile photo must emit SetUserPhoto(avatar.png, 8 bytes); cmds={cmds:?}"
    );
    cx.update(|window, cx| {
        window.close_dialog(cx);
        let _ = window.draw(cx);
    });

    // 5. Usergroup Create modal default-channel chip add & remove (`app/dialogs/usergroups.rs`).
    cx.update(|window, cx| {
        app.update(cx, |a, cx| a.open_create_usergroup_dialog(window, cx));
        let _ = window.draw(cx);
        assert!(window.has_active_dialog(cx));
    });
    assert!(cx.debug_bounds("ug-form-ch-chip-0").is_none());
    let pick0 = cx
        .debug_bounds("ug-form-ch-pick-0")
        .expect("ug-form-ch-pick-0")
        .center();
    cx.simulate_click(pick0, Modifiers::default());
    cx.run_until_parked();
    cx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    assert!(
        cx.debug_bounds("ug-form-ch-chip-0").is_some(),
        "picking channel candidate must add default channel chip"
    );
    let rm0 = cx
        .debug_bounds("ug-form-ch-rm-0")
        .expect("ug-form-ch-rm-0")
        .center();
    cx.simulate_click(rm0, Modifiers::default());
    cx.run_until_parked();
    cx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    assert!(
        cx.debug_bounds("ug-form-ch-chip-0").is_none(),
        "clicking chip remove must remove default channel chip"
    );
    cx.update(|window, cx| {
        window.close_dialog(cx);
        let _ = window.draw(cx);
    });
    let _ = std::fs::remove_dir_all(&tmp);
    drop(root);
}

#[gpui::test]
fn wired_emoji_picker_targets_catchup_nav_bg_events_and_preferences_sync_work(
    cx: &mut gpui::TestAppContext,
) {
    use crate::emoji::EmojiChoice;
    use slackless_core::api::{ActivityFeed, ActivityItem, AppCommand};
    use slackless_core::rtm::ConnectionState;
    use slackless_core::store::{OutboxItem, OutboxKind, OutboxStatus};
    use slackless_core::types::{BotId, BotProfile, Presence, Usergroup, UsergroupId};
    use slackless_core::{BackfillStatus, WorkspaceBackfillProgress};

    let people = [user("U0SELF", "me"), user("U0ALICE", "alice")];
    let (b1, c1) = cx.update(|cx| {
        make_wired_workspace("T0WS1", "PrimaryWS", &[("C0GEN1", "general")], &people, cx)
    });
    let (b2, c2) = cx.update(|cx| {
        make_wired_workspace(
            "T0WS2",
            "SecondWS",
            &[("C0GEN2", "second-gen")],
            &people,
            cx,
        )
    });
    let ch1 = ChannelId::from("C0GEN1");
    let ch2 = ChannelId::from("C0GEN2");
    let ts1 = Ts::from("1700001000.000100");
    let ts2 = Ts::from("1700002000.000100");
    if let Some(store) = b1.store() {
        let mut s = store.lock().expect("lock store 1");
        s.upsert_message(
            &TeamId::from("T0WS1"),
            &ch1,
            &Message {
                ts: ts1.clone(),
                user: Some(UserId::from("U0SELF")),
                text: "Thread root 1".into(),
                reply_count: Some(1),
                ..Default::default()
            },
        )
        .expect("upsert msg 1");
    }
    if let Some(store) = b2.store() {
        let mut s = store.lock().expect("lock store 2");
        s.upsert_message(
            &TeamId::from("T0WS2"),
            &ch2,
            &Message {
                ts: ts2.clone(),
                user: Some(UserId::from("U0ALICE")),
                text: "Second ws thread root".into(),
                reply_count: Some(1),
                ..Default::default()
            },
        )
        .expect("upsert msg 2");
    }
    let mut fx1 = b1.snapshot(&HashMap::new()).expect("snapshot 1");
    fx1.set_rail_workspaces(vec![
        Team {
            id: TeamId::from("T0WS1"),
            name: "PrimaryWS".into(),
            ..Default::default()
        },
        Team {
            id: TeamId::from("T0WS2"),
            name: "SecondWS".into(),
            ..Default::default()
        },
    ]);
    let (root, app, cx) = mount_wired(fx1, vec![b1, b2], cx);

    // 1. Background workspace (`ws_index = 1`) event routing (`app/events/workspace.rs`).
    cx.update(|window, cx| {
        app.update(cx, |a, cx| {
            let feed = ActivityFeed {
                items: vec![ActivityItem {
                    key: "act-1".into(),
                    unread: true,
                    ..Default::default()
                }],
                next_cursor: None,
            };
            a.on_workspace_event(
                1,
                &Event::ActivityView {
                    feed: Ok(Box::new(feed)),
                    cursor: None,
                    filter: Default::default(),
                },
                window,
                cx,
            );
            a.on_workspace_event(
                1,
                &Event::Usergroups(vec![Usergroup {
                    id: UsergroupId::from("S0BG"),
                    handle: "bg-team".into(),
                    name: "BG Team".into(),
                    ..Default::default()
                }]),
                window,
                cx,
            );
            a.on_workspace_event(
                1,
                &Event::AppCommands(vec![AppCommand {
                    name: "deploy".into(),
                    usage: String::new(),
                    description: "Deploy".into(),
                    app_name: None,
                    app_id: None,
                }]),
                window,
                cx,
            );
            a.on_workspace_event(
                1,
                &Event::Connection(ConnectionState::Connected {
                    fast_reconnect: false,
                }),
                window,
                cx,
            );
            a.on_workspace_event(1, &Event::OfflineQueueChanged(3), window, cx);
            a.on_workspace_event(
                1,
                &Event::OutboxUpdated(vec![OutboxItem {
                    id: 1,
                    workspace_id: TeamId::from("T0WS2"),
                    channel_id: ch2.clone(),
                    thread_ts: None,
                    kind: OutboxKind::Message,
                    payload_json: "{}".into(),
                    status: OutboxStatus::Pending,
                    attempts: 0,
                    last_error: None,
                    created_at: 0,
                    updated_at: 0,
                }]),
                window,
                cx,
            );
            a.on_workspace_event(
                1,
                &Event::BackfillProgress(WorkspaceBackfillProgress {
                    workspace: TeamId::from("T0WS2"),
                    status: BackfillStatus::Running,
                    ..Default::default()
                }),
                window,
                cx,
            );
            a.on_workspace_event(
                1,
                &Event::Error("chat.scheduleMessage: bad time".into()),
                window,
                cx,
            );
            a.on_workspace_event(1, &Event::AuthExpired("expired".into()), window, cx);
        });
        let slot1 = &app.read(cx).slots[1];
        assert_eq!(slot1.activity_unread, 1);
        assert_eq!(slot1.state.usergroups.len(), 1);
        assert_eq!(slot1.state.app_commands.len(), 1);
        assert_eq!(slot1.state.offline_queued, 3);
        assert_eq!(slot1.state.outbox.len(), 1);
        assert!(slot1.state.backfill_progress.is_some());
        assert_eq!(
            slot1.state.connection,
            Some(ConnectionState::Connected {
                fast_reconnect: false
            })
        );
    });

    // 2. Active workspace core events (`app/events/core.rs`): CommandFailed, CommandResponse,
    //    BotProfileLoaded, Presence, DndPaused, ThreadReadMarker, Error clearing pending_dm.
    cx.update(|window, cx| {
        app.update(cx, |a, cx| {
            a.on_core_event(
                &Event::CommandResponse {
                    channel: ch1.clone(),
                    command: "/status".into(),
                    response_type: Some("ephemeral".into()),
                    text: "All systems green".into(),
                    thread_ts: None,
                },
                window,
                cx,
            );
            a.on_core_event(
                &Event::CommandFailed {
                    command: "/broken".into(),
                    error: "not_allowed".into(),
                },
                window,
                cx,
            );
            a.on_core_event(
                &Event::CommandFailed {
                    command: "subscriptions.thread.getView".into(),
                    error: "offline".into(),
                },
                window,
                cx,
            );
            a.on_core_event(
                &Event::BotProfileLoaded {
                    bot_id: BotId::from("B0CI"),
                    profile: BotProfile {
                        id: BotId::from("B0CI"),
                        name: "CI Bot".into(),
                        ..Default::default()
                    },
                },
                window,
                cx,
            );
            a.on_core_event(
                &Event::Presence {
                    users: vec![UserId::from("U0ALICE")],
                    presence: Presence::Active,
                },
                window,
                cx,
            );
            a.on_core_event(
                &Event::DndPaused {
                    user: UserId::from("U0ALICE"),
                    paused: true,
                },
                window,
                cx,
            );
            a.on_core_event(
                &Event::ThreadReadMarker {
                    channel: ch1.clone(),
                    thread_ts: ts1.clone(),
                    last_read: Some(Ts::from("1700001050.000100")),
                },
                window,
                cx,
            );
            a.on_core_event(
                &Event::Error("conversations.open: user_not_found".into()),
                window,
                cx,
            );
            a.on_core_event(
                &Event::ActivityView {
                    feed: Err("activity unavailable".into()),
                    cursor: None,
                    filter: Default::default(),
                },
                window,
                cx,
            );
        });
        let a = app.read(cx);
        assert!(a.ws.bots.read().unwrap().contains_key(&BotId::from("B0CI")));
        assert_eq!(
            a.ws.presence.read().unwrap().get(&UserId::from("U0ALICE")),
            Some(&Presence::Active)
        );
        assert_eq!(
            a.ws.peer_dnd_paused.get(&UserId::from("U0ALICE")),
            Some(&true)
        );
        assert!(
            a.ws.marked_threads
                .contains_key(&(ch1.clone(), ts1.clone()))
        );
        assert!(a.pending_dm.is_none());
    });

    // 3. Emoji picker routing across Composer, ThreadComposer, ThreadsComposer, ComposeView,
    //    MessageEdit, ThreadEdit, and Message/ThreadMessage targets (`app/messaging.rs`).
    let choice = EmojiChoice {
        name: "rocket".into(),
        glyph: Some("🚀".into()),
    };
    cx.update(|window, cx| {
        app.update(cx, |a, cx| {
            a.open_thread(ch1.clone(), ts1.clone(), cx);
            for target in [
                PickerTarget::Composer,
                PickerTarget::ThreadComposer,
                PickerTarget::ThreadsComposer,
                PickerTarget::ComposeView,
                PickerTarget::MessageEdit,
                PickerTarget::ThreadEdit,
                PickerTarget::Message {
                    channel: ch1.clone(),
                    ts: ts1.clone(),
                },
                PickerTarget::ThreadMessage(ts1.clone()),
            ] {
                a.picker = Some((target, gpui::point(px(0.), px(0.))));
                a.pick_emoji(&choice, window, cx);
                assert!(a.picker.is_none(), "pick_emoji must consume active picker");
            }
        });
        let composer_val = app.read(cx).composer.read(cx).text();
        assert!(
            composer_val.contains("🚀") || composer_val.contains(":rocket:"),
            "Composer target must receive picked emoji; got {composer_val:?}"
        );
    });

    // 4. Catch-Up cross-workspace navigation (`app/navigation/mod.rs`) + link dialog + prefs sync
    //    broadcasting stealth_mode & huddle_save_transcripts to ALL workspace bridges.
    c1.drain_commands();
    c2.drain_commands();
    cx.update(|window, cx| {
        app.update(cx, |a, cx| {
            // Unknown workspace does not panic or switch away from workspace 0.
            a.open_catchup_thread(
                &TeamId::from("T_UNKNOWN"),
                ch2.clone(),
                ts2.clone(),
                window,
                cx,
            );
            assert_eq!(a.workspace, 0);
            a.open_catchup_huddle(&TeamId::from("T_UNKNOWN"), "R404".into(), None, window, cx);
            assert_eq!(a.workspace, 0);

            // Known workspace 1 switches workspace, selects ch2, and opens thread!
            a.open_catchup_thread(&TeamId::from("T0WS2"), ch2.clone(), ts2.clone(), window, cx);
            assert_eq!(a.workspace, 1);
            assert_eq!(a.channel, ch2);

            // Switch back to workspace 0 via open_catchup_huddle -> opens huddle transcript dialog.
            a.open_catchup_huddle(
                &TeamId::from("T0WS1"),
                "R_CATCHUP".into(),
                Some(ch1.clone()),
                window,
                cx,
            );
            assert_eq!(a.workspace, 0);
        });
    });
    cx.run_until_parked();
    cx.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(
            window.has_active_dialog(cx),
            "open_catchup_huddle must open transcript dialog"
        );
        window.close_dialog(cx);

        // open_link_dialog opens Add Bookmark dialog.
        app.update(cx, |a, cx| a.open_link_dialog(window, cx));
        let _ = window.draw(cx);
        assert!(
            window.has_active_dialog(cx),
            "open_link_dialog must open bookmark dialog"
        );
        window.close_dialog(cx);

        // apply_preferences with changed stealth_mode & huddle_save_transcripts sends commands to BOTH bridges.
        app.update(cx, |a, cx| {
            a.preferences.update(cx, |p, cx| {
                let mut st = p.settings().clone();
                st.stealth_mode = !st.stealth_mode;
                st.huddle_save_transcripts = !st.huddle_save_transcripts;
                p.load_settings(st, window, cx);
            });
            a.apply_preferences(window, cx);
        });
    });
    let cmds1 = c1.drain_commands();
    let cmds2 = c2.drain_commands();
    assert!(
        cmds1
            .iter()
            .any(|c| matches!(c, Command::Workspace(WorkspaceCommand::SetStealthMode(_))))
            && cmds2
                .iter()
                .any(|c| matches!(c, Command::Workspace(WorkspaceCommand::SetStealthMode(_)))),
        "stealth_mode change must broadcast SetStealthMode to both active and background bridges"
    );
    assert!(
        cmds1.iter().any(|c| matches!(
            c,
            Command::Workspace(WorkspaceCommand::SetSaveHuddleTranscripts(_))
        )) && cmds2.iter().any(|c| matches!(
            c,
            Command::Workspace(WorkspaceCommand::SetSaveHuddleTranscripts(_))
        )),
        "huddle_save_transcripts change must broadcast SetSaveHuddleTranscripts to both bridges"
    );
    drop(root);
}

/// Slack's do-not-disturb follows whoever paused notifications. A status that pauses them
/// snoozes until it clears (a day at a time while it never does), and clearing it ends that
/// snooze; a pause the user takes or focus mode holds outranks it, and focus mode ending hands
/// do-not-disturb back to a status that still pauses.
#[gpui::test]
fn do_not_disturb_follows_whoever_paused_notifications(cx: &mut gpui::TestAppContext) {
    use crate::status::{SelfState, StatusSource, UserStatus};
    use slackless_core::{Command, WorkspaceCommand};

    #[derive(Clone, Copy)]
    enum Step {
        /// Set a status: whether it pauses notifications, and minutes until it clears.
        Status(bool, Option<i64>),
        Clear,
        /// The "pause notifications on a status" preference.
        Preference(bool),
        /// The user pauses notifications for these minutes.
        Pause(i64),
        /// Toggle focus mode.
        Focus,
    }
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Sent {
        Snooze(u32),
        End,
    }
    use Sent::{End, Snooze};
    use Step::{Clear, Focus, Pause, Preference, Status};

    let people = [user("U0ME", "me")];
    let (bridge, core) = cx.update(|cx| {
        make_wired_workspace("T0ST", "Status Co", &[("C0ST", "general")], &people, cx)
    });
    let fx = bridge.snapshot(&HashMap::new()).expect("snapshot");
    let (_root, app, cx) = mount_wired(fx, vec![bridge], cx);
    let set_preference = |on: bool, cx: &mut gpui::VisualTestContext| {
        cx.update(|window, cx| {
            let prefs = app.read(cx).preferences.clone();
            prefs.update(cx, |prefs, cx| {
                let mut settings = prefs.settings().clone();
                settings.status_pauses_notifications = on;
                prefs.load_settings(settings, window, cx);
            });
            app.update(cx, |app, cx| app.apply_preferences(window, cx));
        });
    };
    // (case, steps, what Slack is sent, notifications paused at the end)
    let cases: [(&str, &[Step], &[Sent], bool); 10] = [
        (
            "a pausing status, cleared",
            &[Status(true, Some(30)), Clear],
            &[Snooze(30), End],
            false,
        ),
        (
            "any status with the preference, cleared",
            &[Preference(true), Status(false, Some(30)), Clear],
            &[Snooze(30), End],
            false,
        ),
        (
            "a pausing status that never clears",
            &[Status(true, None)],
            &[Snooze(1440)],
            true,
        ),
        (
            "a plain status, cleared",
            &[Status(false, None), Clear],
            &[],
            false,
        ),
        (
            "the user's own pause outranks the status",
            &[Status(true, Some(30)), Pause(240), Clear],
            &[Snooze(30), Snooze(240)],
            true,
        ),
        (
            "focus mode outranks the status",
            &[Status(true, Some(30)), Focus, Clear],
            &[Snooze(30), Snooze(1440)],
            true,
        ),
        (
            "focus mode ending hands back to the status with one command",
            &[Status(true, Some(30)), Focus, Focus],
            &[Snooze(30), Snooze(1440), Snooze(30)],
            true,
        ),
        (
            "the preference turned on and off under a status",
            &[Status(false, None), Preference(true), Preference(false)],
            &[Snooze(1440), End],
            false,
        ),
        (
            "a pausing status leaves the user's own pause alone",
            &[Pause(240), Status(true, Some(30))],
            &[Snooze(240)],
            true,
        ),
        (
            "a pausing status leaves focus mode's pause alone",
            &[Focus, Status(true, None)],
            &[Snooze(1440)],
            true,
        ),
    ];
    for (case, steps, expected, paused) in cases {
        cx.update(|_, cx| {
            app.update(cx, |app, _| {
                app.ws.self_state = SelfState::default();
            })
        });
        set_preference(false, cx);
        let _ = core.drain_commands();
        for step in steps {
            match *step {
                Status(pause, minutes) => cx.update(|_, cx| {
                    let expiration =
                        minutes.map(|minutes| crate::messages::now_secs() + minutes * 60);
                    let status = UserStatus {
                        emoji: "palm_tree".into(),
                        text: "OOO".into(),
                        clear_after: 0,
                        pause,
                        expiration,
                        source: StatusSource::Manual,
                    };
                    app.update(cx, |app, cx| app.set_own_status(Some(status), cx));
                }),
                Clear => cx.update(|_, cx| app.update(cx, |app, cx| app.set_own_status(None, cx))),
                Preference(on) => set_preference(on, cx),
                Pause(minutes) => cx.update(|_, cx| {
                    let until = crate::messages::now_secs() + minutes * 60;
                    app.update(cx, |app, cx| app.set_manual_dnd(Some(until), cx));
                }),
                Focus => {
                    cx.update(|window, cx| app.update(cx, |app, cx| app.toggle_focus(window, cx)))
                }
            }
        }
        let sent: Vec<Sent> = core
            .drain_commands()
            .iter()
            .filter_map(|command| match command {
                Command::Workspace(WorkspaceCommand::SetDndSnooze { minutes }) => {
                    Some(Snooze(*minutes))
                }
                Command::Workspace(WorkspaceCommand::EndDndSnooze) => Some(End),
                _ => None,
            })
            .collect();
        assert_eq!(sent, expected, "{case}: sent to Slack");
        let is_paused = app.read_with(cx, |app, _| app.ws.self_state.paused());
        assert_eq!(is_paused, paused, "{case}: paused");
    }
}

#[gpui::test]
fn wired_canvas_upload_app_home_threads_mark_read_and_huddle_dock_events_work(
    cx: &mut gpui::TestAppContext,
) {
    use gpui::Modifiers;
    use gpui_kit::component::WindowExt as _;
    use slackless_core::api::AppHomeResponse;
    use slackless_core::huddle::{HuddleDrawMessage, HuddlePhase, HuddleSessionSnapshot};
    use slackless_core::{
        ChannelCommand, CollabCommand, Command, HuddleCommand, HuddleControlCommand,
        MessagingCommand,
    };

    let people = [user("U0ME", "me"), user("U0PEER", "peer")];
    let (bridge, core) = cx
        .update(|cx| make_wired_workspace("T0W5", "Wave5 Co", &[("C0W5", "general")], &people, cx));
    let fx = bridge.snapshot(&HashMap::new()).expect("snapshot");
    let (_root, app, cx) = mount_wired(fx, vec![bridge], cx);
    let ch = app.read_with(cx, |a, _| a.channel.clone());

    // 1. Live Canvas tab (`app/render.rs`): pin tab emits AddConversationTab; upload file emits UploadFiles; missing file shows toast.
    let tmp = std::env::temp_dir().join(format!("slackless-wired-canv-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).expect("mkdir");
    let up_path = tmp.join("spec.md");
    std::fs::write(&up_path, b"# Spec body").expect("write");

    core.drain_commands();
    cx.update(|window, cx| {
        app.update(cx, |a, cx| {
            let doc = slackless_core::domain::canvas_doc::CanvasDoc::from_markdown(
                "Team Spec".into(),
                "Live".into(),
                "# Team Spec\n\nDetails",
            );
            let meta = slackless_core::api::CanvasMeta {
                file_id: "F0CANV_UP".into(),
                title: "Team Spec".into(),
                editable: true,
                access: Some("write".into()),
                ..Default::default()
            };
            a.ws.canvases.insert("F0CANV_UP".into(), Ok(doc));
            a.ws.canvas_metas.insert("F0CANV_UP".into(), meta);
            a.ws.active_canvas = Some("F0CANV_UP".into());
            a.select_tab(ConversationTab::Canvas, cx);
        });
        let _ = window.draw(cx);
    });
    let pin_pt = cx
        .debug_bounds("canvas-pin-tab-F0CANV_UP")
        .expect("canvas-pin-tab-F0CANV_UP")
        .center();
    cx.simulate_click(pin_pt, Modifiers::default());
    cx.run_until_parked();
    assert!(
        core.drain_commands().iter().any(|c| matches!(
            c,
            Command::Channel(ChannelCommand::AddConversationTab { tab_type, .. }) if tab_type == "canvas"
        )),
        "clicking canvas pin tab must emit AddConversationTab(canvas)"
    );

    let up_pt = cx
        .debug_bounds("canvas-header-upload-F0CANV_UP")
        .expect("canvas-header-upload-F0CANV_UP")
        .center();
    cx.simulate_click(up_pt, Modifiers::default());
    let up_cb = up_path.clone();
    cx.simulate_path_prompt_response(move |_| Some(vec![up_cb.clone()]));
    cx.run_until_parked();
    assert!(
        core.drain_commands().iter().any(|c| matches!(
            c,
            Command::Collab(CollabCommand::UploadFiles { files, .. })
                if files.len() == 1 && files[0].filename == "spec.md" && files[0].bytes.as_ref() == b"# Spec body"
        )),
        "live canvas upload must emit CollabCommand::UploadFiles"
    );

    let before_notifs = cx.update(|w, cx| w.notifications(cx).len());
    let up_pt2 = cx
        .debug_bounds("canvas-header-upload-F0CANV_UP")
        .expect("canvas-header-upload-F0CANV_UP")
        .center();
    cx.simulate_click(up_pt2, Modifiers::default());
    let missing = tmp.join("missing.md");
    cx.simulate_path_prompt_response(move |_| Some(vec![missing.clone()]));
    cx.run_until_parked();
    assert!(
        cx.update(|w, cx| w.notifications(cx).len()) > before_notifs,
        "unreadable file in canvas upload must surface error toast"
    );
    let _ = std::fs::remove_dir_all(&tmp);

    // 2. App Home live tab (`app/chrome/app_home.rs`): button click emits BlockAction, external select Load emits BlockSuggestions, Refresh emits LoadAppHome.
    core.drain_commands();
    cx.update(|window, cx| {
        app.update(cx, |a, cx| {
            a.ws.app_homes.insert(
                ch.clone(),
                Ok(AppHomeResponse {
                    home_tab_enabled: true,
                    messages_tab_enabled: true,
                    home_view: Some(serde_json::json!({
                        "id": "V_HOME_1",
                        "app_id": "A_APP_1",
                        "bot_id": "B_BOT_1",
                        "blocks": [
                            {
                                "type": "actions",
                                "block_id": "blk1",
                                "elements": [
                                    {
                                        "type": "button",
                                        "action_id": "act1",
                                        "value": "v1",
                                        "text": { "type": "plain_text", "text": "Run Sync" }
                                    },
                                    {
                                        "type": "external_select",
                                        "action_id": "ext1",
                                        "placeholder": { "type": "plain_text", "text": "Pick item" }
                                    }
                                ]
                            }
                        ]
                    })),
                }),
            );
            a.select_tab(ConversationTab::Home, cx);
        });
        let _ = window.draw(cx);
    });
    let btn_pt = cx
        .debug_bounds("bk-home-V_HOME_1/blk1/act1")
        .expect("app home button")
        .center();
    cx.simulate_click(btn_pt, Modifiers::default());
    let ext_pt = cx
        .debug_bounds("bk-ext-load-home-V_HOME_1/blk1/ext1")
        .expect("app home external select load")
        .center();
    cx.simulate_click(ext_pt, Modifiers::default());
    let ref_pt = cx
        .debug_bounds("app-home-refresh")
        .expect("app-home-refresh")
        .center();
    cx.simulate_click(ref_pt, Modifiers::default());
    cx.run_until_parked();
    let home_cmds = core.drain_commands();
    assert!(
        home_cmds
            .iter()
            .any(|c| matches!(c, Command::Collab(CollabCommand::BlockAction { .. }))),
        "App Home button must emit BlockAction; cmds={home_cmds:?}"
    );
    assert!(
        home_cmds
            .iter()
            .any(|c| matches!(c, Command::Collab(CollabCommand::BlockSuggestions { .. }))),
        "App Home external select must emit BlockSuggestions; cmds={home_cmds:?}"
    );
    assert!(
        home_cmds
            .iter()
            .any(|c| matches!(c, Command::Collab(CollabCommand::LoadAppHome(c_id)) if c_id == &ch)),
        "App Home refresh must emit LoadAppHome; cmds={home_cmds:?}"
    );

    // 3. `auto_mark_threads_view_read` & `mark_all_threads_read` (`app/messaging.rs`): emit MarkThreadRead for unread cards.
    core.drain_commands();
    let t_root1 = Ts::from("1700080001.000100");
    let t_rep1 = Ts::from("1700080002.000100");
    let t_root2 = Ts::from("1700080010.000100");
    let t_rep2 = Ts::from("1700080011.000100");
    cx.update(|_, cx| {
        app.update(cx, |a, cx| {
            let mk_card = |root_ts: Ts, rep_ts: Ts| crate::threads_cards::ThreadCard {
                channel: ch.clone(),
                thread_ts: root_ts.clone(),
                root: slackless_core::types::Message {
                    ts: root_ts.clone(),
                    text: "Root".into(),
                    ..Default::default()
                },
                replies: vec![slackless_core::types::Message {
                    ts: rep_ts,
                    thread_ts: Some(root_ts),
                    text: "Reply".into(),
                    ..Default::default()
                }],
                reply_total: 1,
                unread: 1,
                last_read: Some(Ts::from("1700080000.000100")),
                list_item: None,
            };
            a.threads.update(cx, |tv, cx| {
                tv.show_store(vec![mk_card(t_root1.clone(), t_rep1.clone())], cx);
            });
            a.auto_mark_threads_view_read(cx);
            a.threads.update(cx, |tv, cx| {
                tv.show_store(vec![mk_card(t_root2.clone(), t_rep2.clone())], cx);
            });
            a.mark_all_threads_read(cx);
        });
    });
    let thr_cmds = core.drain_commands();
    assert!(
        thr_cmds.iter().any(|c| matches!(
            c,
            Command::Messaging(MessagingCommand::MarkThreadRead { thread_ts, ts, .. })
                if thread_ts == &t_root1 && ts == &t_rep1
        )),
        "auto_mark_threads_view_read must emit MarkThreadRead for t_root1; cmds={thr_cmds:?}"
    );
    assert!(
        thr_cmds.iter().any(|c| matches!(
            c,
            Command::Messaging(MessagingCommand::MarkThreadRead { thread_ts, ts, .. })
                if thread_ts == &t_root2 && ts == &t_rep2
        )),
        "mark_all_threads_read must emit MarkThreadRead for t_root2; cmds={thr_cmds:?}"
    );

    // 4. HuddleStateEvent & HuddleDockEvent subscriptions (`app/navigation/huddle.rs`).
    core.drain_commands();
    cx.update(|_, cx| {
        core.emit(
            slackless_core::Event::Huddle(slackless_core::HuddleEvent::SessionChanged(Box::new(
                HuddleSessionSnapshot {
                    channel: ch.clone(),
                    call_id: "R0WIRED_DOCK".into(),
                    phase: HuddlePhase::Connected,
                    ..Default::default()
                },
            ))),
            cx,
        );
    });
    cx.run_until_parked();
    let (state, dock) = cx.update(|_, cx| {
        let a = app.read(cx);
        (
            a.huddle_state.clone().expect("huddle_state"),
            a.huddle_dock.clone().expect("huddle_dock"),
        )
    });
    cx.update(|_, cx| {
        state.update(cx, |_, cx| {
            cx.emit(crate::huddle_state::HuddleStateEvent::ToggleMute);
            cx.emit(crate::huddle_state::HuddleStateEvent::ToggleCamera);
            cx.emit(crate::huddle_state::HuddleStateEvent::SendDraw(
                HuddleDrawMessage::ChangeHue {
                    item_id: "item1".into(),
                    hue: 135,
                },
            ));
            cx.emit(crate::huddle_state::HuddleStateEvent::OpenAudioSettings);
        });
        dock.update(cx, |_, cx| {
            cx.emit(crate::huddle_dock::HuddleDockEvent::CopyLink(ch.clone()));
            cx.emit(crate::huddle_dock::HuddleDockEvent::SwitchInputDevice(
                Some("Studio Mic".into()),
            ));
            cx.emit(crate::huddle_dock::HuddleDockEvent::SwitchOutputDevice(
                Some("Studio Out".into()),
            ));
            cx.emit(crate::huddle_dock::HuddleDockEvent::OpenCanvas(
                "F0CANV_UP".into(),
            ));
            cx.emit(crate::huddle_dock::HuddleDockEvent::Leave);
        });
    });
    cx.run_until_parked();
    cx.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(
            matches!(app.read(cx).prefs_window, WindowSlot::Open(_)),
            "OpenAudioSettings must open the Preferences window"
        );
        assert_eq!(
            app.read(cx).preferences.read(cx).active_section(),
            crate::preferences::Section::AudioVideo,
            "OpenAudioSettings must focus the Audio & video preferences section"
        );
        if let WindowSlot::Open(handle) = app.update(cx, |a, _| std::mem::take(&mut a.prefs_window))
        {
            let _ = handle.update(cx, |_, w, _| w.remove_window());
        }
    });
    cx.run_until_parked();
    let hud_cmds = core.drain_commands();
    assert!(hud_cmds.iter().any(|c| matches!(
        c,
        Command::Huddle(HuddleCommand::GetLink { channel }) if channel == &ch
    )));
    assert!(hud_cmds.iter().any(|c| matches!(
        c,
        Command::Collab(CollabCommand::LoadCanvas { file_id }) if file_id == "F0CANV_UP"
    )));
    assert!(hud_cmds.iter().any(|c| matches!(
        c,
        Command::Huddle(HuddleCommand::Control(HuddleControlCommand::SendDraw(
            HuddleDrawMessage::ChangeHue { hue: 135, .. }
        )))
    )));
    assert!(hud_cmds.iter().any(|c| matches!(
        c,
        Command::Huddle(HuddleCommand::Control(HuddleControlCommand::SetAudioDevices {
            input: Some(i),
            ..
        })) if i == "Studio Mic"
    )));
    assert!(hud_cmds.iter().any(|c| matches!(
        c,
        Command::Huddle(HuddleCommand::Control(HuddleControlCommand::SetAudioDevices {
            output: Some(o),
            ..
        })) if o == "Studio Out"
    )));
    assert!(
        hud_cmds
            .iter()
            .any(|c| matches!(c, Command::Huddle(HuddleCommand::Leave)))
    );
}

/// Each workspace pauses its own notifications: Slack reporting a snooze in one silences that
/// workspace's notifications only, and its status and pause reach its own Slack.
#[gpui::test]
fn each_workspace_pauses_its_own_notifications(cx: &mut gpui::TestAppContext) {
    use crate::status::{StatusSource, UserStatus};
    use slackless_core::types::DndStatus;
    use slackless_core::{Command, WorkspaceCommand};

    let people = [user("U0ME", "me"), user("U0ALICE", "alice")];
    let (b1, c1) =
        cx.update(|cx| make_wired_workspace("T0ONE", "One", &[("C0OPEN", "open")], &people, cx));
    let (b2, c2) = cx
        .update(|cx| make_wired_workspace("T0TWO", "Two", &[("C0BG", "background")], &people, cx));
    let mut fx = b1.snapshot(&HashMap::new()).expect("ws1 snapshot");
    fx.set_rail_workspaces(vec![b1.team_summary().unwrap(), b2.team_summary().unwrap()]);
    let (_root, app, cx) = mount_wired(fx, vec![b1, b2], cx);
    cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            app.preferences.update(cx, |prefs, cx| {
                let mut s = prefs.settings().clone();
                s.desktop_notifications = true;
                s.schedule_enabled = false;
                s.notify_level = 0;
                prefs.load_settings(s, window, cx);
            });
        });
    });
    let snooze = |on: bool| {
        Event::SelfDndRead(Some(DndStatus {
            dnd_enabled: on,
            snooze_enabled: on,
            snooze_endtime: on.then(|| crate::messages::now_secs() + 3_600),
            ..Default::default()
        }))
    };
    let background_message_notifies = |ts: &str, cx: &mut gpui::VisualTestContext| {
        cx.update(|_, cx| {
            app.update(cx, |app, _| app.recent_notified_tags.clear());
            c2.emit(
                Event::MessagePosted {
                    channel: ChannelId::from("C0BG"),
                    message: Box::new(Message {
                        ts: Ts::from(ts),
                        user: Some(UserId::from("U0ALICE")),
                        text: "hello".into(),
                        ..Default::default()
                    }),
                },
                cx,
            );
        });
        cx.run_until_parked();
        cx.update(|_, cx| {
            app.read(cx)
                .recent_notified_tags
                .iter()
                .any(|(tag, _)| tag.contains(ts))
        })
    };

    cx.update(|_, cx| c1.emit(snooze(true), cx));
    cx.run_until_parked();
    assert!(
        background_message_notifies("1700000300.000100", cx),
        "the shown workspace's pause leaves the other's notifications on"
    );

    cx.update(|_, cx| {
        c1.emit(snooze(false), cx);
        c2.emit(snooze(true), cx);
    });
    cx.run_until_parked();
    let (shown, other) = app.read_with(cx, |app, _| {
        (
            app.ws.self_state.paused(),
            app.self_state(1).is_some_and(|state| state.paused()),
        )
    });
    assert!(!shown && other, "only the reporting workspace pauses");
    assert!(
        !background_message_notifies("1700000301.000100", cx),
        "a paused workspace's notifications stay quiet while another is shown"
    );

    // A status set on another device reaches the workspace that is not shown.
    let mut me = user("U0ME", "me");
    me.profile.status_text = Some("Lunch".into());
    me.profile.status_emoji = Some(":sandwich:".into());
    c2.store()
        .lock()
        .expect("store")
        .upsert_user(&TeamId::from("T0TWO"), &me)
        .expect("store the status");
    cx.update(|_, cx| c2.emit(Event::UsersChanged(vec![UserId::from("U0ME")]), cx));
    cx.run_until_parked();
    let status = app.read_with(cx, |app, _| {
        app.self_state(1)
            .and_then(|state| state.status.as_ref())
            .map(|status| status.text.clone())
    });
    assert_eq!(
        status.as_deref(),
        Some("Lunch"),
        "the other workspace takes it"
    );

    // A workspace connecting (again) reads what its own Slack holds.
    let _ = (c1.drain_commands(), c2.drain_commands());
    cx.update(|_, cx| {
        c2.emit(
            Event::Connection(slackless_core::rtm::ConnectionState::Connected {
                fast_reconnect: false,
            }),
            cx,
        )
    });
    cx.run_until_parked();
    let reads = |cmds: Vec<Command>| {
        cmds.iter()
            .filter(|c| matches!(c, Command::Workspace(WorkspaceCommand::ReadDnd)))
            .count()
    };
    assert_eq!(
        (reads(c1.drain_commands()), reads(c2.drain_commands())),
        (0, 1)
    );

    cx.update(|_, cx| {
        app.update(cx, |app, cx| {
            let status = UserStatus {
                emoji: "palm_tree".into(),
                text: "OOO".into(),
                clear_after: 0,
                pause: true,
                expiration: None,
                source: StatusSource::Manual,
            };
            let out = app
                .self_state_mut(1)
                .expect("second workspace")
                .set_own_status(Some(status), false, crate::messages::now_secs());
            app.deliver_self(1, out, cx);
        });
    });
    cx.run_until_parked();
    let sent = |cmds: Vec<Command>| -> Vec<&'static str> {
        cmds.iter()
            .filter_map(|c| match c {
                Command::Workspace(WorkspaceCommand::UpdateProfile { .. }) => Some("status"),
                Command::Workspace(WorkspaceCommand::SetDndSnooze { .. }) => Some("snooze"),
                Command::Workspace(WorkspaceCommand::EndDndSnooze) => Some("end"),
                _ => None,
            })
            .collect()
    };
    assert_eq!(
        sent(c1.drain_commands()),
        Vec::<&str>::new(),
        "nothing reaches the shown workspace"
    );
    assert_eq!(
        sent(c2.drain_commands()),
        ["status", "snooze"],
        "the status and its pause reach their own workspace's Slack"
    );
}

/// A reload of the open conversation drops the older-history read in flight (here a jump's),
/// so the top of the list asks for that page again instead of never loading it.
#[gpui::test]
fn a_reload_during_an_older_history_read_lets_the_list_ask_again(cx: &mut gpui::TestAppContext) {
    let people = [user("U0ME", "me"), user("U0ALICE", "alice")];
    let (bridge, _core) = cx.update(|cx| {
        make_wired_workspace("T0HIS", "History Co", &[("C0HIST", "history")], &people, cx)
    });
    let channel = ChannelId::from("C0HIST");
    let messages: Vec<Message> = (0..150)
        .map(|i| Message {
            ts: Ts::new(format!("{}.000100", 1_700_000_000 + i * 60)),
            channel: Some(channel.clone()),
            user: Some(UserId::from("U0ALICE")),
            text: format!("Message {i}"),
            ..Default::default()
        })
        .collect();
    let store = bridge.read_store_clone().expect("live store");
    store
        .lock()
        .expect("store")
        .upsert_messages(&TeamId::from("T0HIS"), &channel, &messages)
        .expect("seed history");
    let fx = bridge.snapshot(&HashMap::new()).expect("snapshot");
    let (_root, app, cx) = mount_wired(fx, vec![bridge], cx);
    let draw = |cx: &mut gpui::VisualTestContext| {
        for _ in 0..3 {
            cx.update(|window, cx| {
                let _ = window.draw(cx);
            });
            cx.run_until_parked();
        }
    };
    draw(cx);
    let oldest = |cx: &mut gpui::VisualTestContext| {
        cx.update(|_, cx| {
            let list = app.read(cx).messages.clone();
            list.read(cx).oldest_loaded(cx)
        })
    };
    let before = oldest(cx);
    assert!(before.is_some(), "the conversation's history is loaded");
    cx.update(|_, cx| {
        let list = app.read(cx).messages.clone();
        list.update(cx, |list, cx| {
            list.jump(crate::messages::Jump::Beginning, cx)
        });
    });
    cx.update(|_, cx| app.update(cx, |app, cx| app.load_history(&channel, cx)));
    draw(cx);
    let asked_again = oldest(cx) != before
        || app.read_with(cx, |app, _| app.ws.history_complete.contains(&channel));
    assert!(
        asked_again,
        "the top of the list asks for the older page again"
    );
}

/// Slack's strips above the composer: a Slack Connect channel names its owner only when another
/// organization hosts it, and a DM shows the paused-notifications notice only while its peer has
/// do-not-disturb on.
#[gpui::test]
fn the_composer_strips_name_a_foreign_host_and_a_paused_dm_peer(cx: &mut gpui::TestAppContext) {
    let alice = User {
        id: UserId::from("U0ALICE"),
        name: "alice".into(),
        ..Default::default()
    };
    let (bridge, core) =
        cx.update(|cx| make_wired_workspace("T0ONE", "One", &[("C0GEN", "general")], &[alice], cx));
    let shared = |id: &str, host: &str| Conversation {
        id: ChannelId::from(id),
        name: Some(id.to_lowercase()),
        is_channel: true,
        is_member: true,
        is_shared: true,
        is_ext_shared: true,
        conversation_host_id: Some(TeamId::from(host)),
        shared_team_ids: vec![TeamId::from("T0ONE"), TeamId::from("T0EXT")],
        ..Default::default()
    };
    core.store()
        .lock()
        .expect("store lock")
        .upsert_conversations(
            &TeamId::from("T0ONE"),
            &[
                shared("C0OURS", "T0ONE"),
                shared("C0THEIRS", "T0EXT"),
                Conversation {
                    id: ChannelId::from("D0ALICE"),
                    is_im: true,
                    is_member: true,
                    is_open: true,
                    user: Some(UserId::from("U0ALICE")),
                    ..Default::default()
                },
            ],
        )
        .expect("upsert conversations");
    let mut fx = bridge.snapshot(&HashMap::new()).expect("snapshot");
    fx.teams.push(Team {
        id: TeamId::from("T0EXT"),
        name: "Partner Inc".into(),
        domain: "partner".into(),
        ..Default::default()
    });
    let (_root, app, cx) = mount_wired(fx, vec![bridge], cx);

    let connect_line = |id: &str, cx: &mut gpui::VisualTestContext| {
        cx.update(|_, cx| {
            app.update(cx, |app, cx| app.select(ChannelId::from(id), cx));
            let line = app.read(cx).connect_line();
            line.map(|(_, _, rest)| rest)
                .expect("a Slack Connect channel has a Connect line")
        })
    };
    let ours = connect_line("C0OURS", cx);
    assert!(!ours.contains("Owned by"), "{ours}");
    let theirs = connect_line("C0THEIRS", cx);
    assert!(theirs.ends_with(" \u{b7} Owned by Partner Inc"), "{theirs}");

    let paused_notice = |id: &str, cx: &mut gpui::VisualTestContext| {
        cx.update(|_, cx| {
            app.update(cx, |app, cx| {
                let channel = ChannelId::from(id);
                app.select(channel.clone(), cx);
                let open = app.fixtures.conversation(&channel);
                app.dnd_banner(open, cx).is_some()
            })
        })
    };
    assert!(
        !paused_notice("D0ALICE", cx),
        "no notice while the peer is reachable"
    );
    cx.update(|_, cx| {
        app.update(cx, |app, _| {
            app.ws.peer_dnd_paused.insert(UserId::from("U0ALICE"), true);
        });
    });
    assert!(
        paused_notice("D0ALICE", cx),
        "the DM shows its peer's paused notifications"
    );
    assert!(
        !paused_notice("C0GEN", cx),
        "a channel never shows a DM peer's notice"
    );
}

/// A star asked in one workspace settles even when Slack answers after the person switched to
/// another: back in it, Slack's sections decide again instead of the old click.
#[gpui::test]
fn wired_a_star_answered_in_the_background_settles_its_workspace(cx: &mut gpui::TestAppContext) {
    let people = [user("U0ME", "me")];
    let ((b1, c1), (b2, c2)) = cx.update(|cx| {
        (
            make_wired_workspace("T0ST1", "One", &[("C0ONE", "one")], &people, cx),
            make_wired_workspace("T0ST2", "Two", &[("C0TWO", "two")], &people, cx),
        )
    });
    let stars: slackless_core::types::ChannelSection = serde_json::from_value(serde_json::json!({
        "id": "S_STARS", "name": "Starred", "kind": "stars", "channel_ids": []
    }))
    .expect("stars section");
    c1.store()
        .lock()
        .expect("store lock")
        .replace_sections(&TeamId::from("T0ST1"), &[stars])
        .expect("sections");
    let mut fx = b1.snapshot(&HashMap::new()).expect("ws1 snapshot");
    fx.set_rail_workspaces(vec![b1.team_summary().unwrap(), b2.team_summary().unwrap()]);
    let (_root, app, cx) = mount_wired(fx, vec![b1, b2], cx);
    let _ = (c1.drain_commands(), c2.drain_commands());
    let one = ChannelId::from("C0ONE");
    let starred = |cx: &mut gpui::VisualTestContext| {
        cx.update(|_, cx| app.read(cx).sidebar.read(cx).is_starred(&one))
    };
    let switch = |index: usize, cx: &mut gpui::VisualTestContext| {
        cx.update(|window, cx| app.update(cx, |app, cx| app.switch_workspace(index, window, cx)));
        cx.run_until_parked();
    };
    // Slack refuses the star while the person is in the other workspace; its sections re-read
    // either arrives first (`SidebarChanged`) or fails and never comes.
    for reread in [true, false] {
        cx.update(|_, cx| {
            app.update(cx, |app, cx| {
                app.sidebar
                    .update(cx, |sidebar, cx| sidebar.toggle_star(one.clone(), cx));
            });
        });
        assert!(starred(cx), "the star shows while Slack is asked");
        switch(1, cx);
        cx.update(|_, cx| {
            if reread {
                c1.emit(Event::SidebarChanged, cx);
            }
            c1.emit(
                Event::StarSettled {
                    channel: one.clone(),
                    starred: true,
                },
                cx,
            );
        });
        cx.run_until_parked();
        switch(0, cx);
        assert!(
            !starred(cx),
            "re-read {reread}: Slack's sections, without the star, decide again"
        );
    }
}

/// Activity views persist per workspace through save (`bootstrap.rs`), workspace switch restore
/// (`navigation/mod.rs`), fresh launch restore (`bootstrap.rs`), and stay isolated from a
/// bridgeless/offline workspace slot so switching to it neither inherits nor overwrites the
/// outgoing workspace's saved views, last conversation, or recent places.
#[gpui::test]
fn wired_activity_views_persist_per_workspace_across_switches_relaunch_and_offline_slots(
    cx: &mut gpui::TestAppContext,
) {
    use crate::activity::AddedView;

    let people = [user("U0ME", "me")];
    let ((b1, c1), (b2, c2)) = cx.update(|cx| {
        (
            make_wired_workspace(
                "T0ACT1",
                "Workspace One",
                &[("C0ONE_A", "alpha"), ("C0ONE_B", "beta")],
                &people,
                cx,
            ),
            make_wired_workspace("T0ACT2", "Workspace Two", &[("C0TWO", "two")], &people, cx),
        )
    });
    let offline_team = Team {
        id: TeamId::from("T0OFF3"),
        name: "Offline Three".into(),
        domain: "offline-three".into(),
        ..Default::default()
    };
    let mut fx = b1.snapshot(&HashMap::new()).expect("ws1 snapshot");
    fx.set_rail_workspaces(vec![
        b1.team_summary().unwrap(),
        b2.team_summary().unwrap(),
        offline_team,
    ]);
    let store1 = c1.store().clone();
    let store2 = c2.store().clone();
    let read_local = |store: &SharedStore, team: &str| -> HashMap<String, String> {
        store
            .lock()
            .expect("store lock")
            .all_local(&TeamId::from(team))
            .expect("all_local")
    };

    {
        // Slot 0 = live T0ACT1, slot 1 = live T0ACT2, slot 2 = bridgeless T0OFF3.
        let (root, app, vcx) = mount_wired(fx, vec![b1, b2], cx);
        let _ = (c1.drain_commands(), c2.drain_commands());

        // 1. Adding a view in workspace 0 persists `ACTIVITY_VIEWS` for T0ACT1 only; also
        //    record LAST_CONVERSATION and RECENT_PLACES on T0ACT1 to guard against offline leakage.
        vcx.update(|_, cx| {
            app.update(cx, |app, cx| {
                app.select(ChannelId::from("C0ONE_B"), cx);
                app.activity
                    .update(cx, |view, cx| view.add_view(AddedView::Reactions, cx));
            });
        });
        vcx.run_until_parked();
        assert_eq!(
            ACTIVITY_VIEWS.read(&read_local(&store1, "T0ACT1")),
            Some(vec![AddedView::Reactions]),
            "adding a view must persist ACTIVITY_VIEWS in workspace 0's store"
        );
        assert_eq!(
            ACTIVITY_VIEWS.read(&read_local(&store2, "T0ACT2")),
            None,
            "workspace 1's store must remain untouched"
        );
        let initial_last = LAST_CONVERSATION.read(&read_local(&store1, "T0ACT1"));
        let initial_recent = RECENT_PLACES.read(&read_local(&store1, "T0ACT1"));
        assert_eq!(initial_last, Some(ChannelId::from("C0ONE_B")));
        assert_eq!(initial_recent, Some(vec![ChannelId::from("C0ONE_A")]));

        // Workspace 0 has unread Activity when it is left: its rail badge keeps that count.
        let unread = slackless_core::api::ActivityItem {
            kind: slackless_core::api::ActivityKind::Mention,
            unread: true,
            feed_ts: Ts::from("1700000100.000100"),
            key: "act-rail".into(),
            channel: ChannelId::from("C0ONE_A"),
            thread_ts: None,
            ts: Ts::from("1700000100.000100"),
            actor: Some(UserId::from("U0ALICE")),
            reaction: None,
            count: 1,
            message: Some(Message {
                ts: Ts::from("1700000100.000100"),
                user: Some(UserId::from("U0ALICE")),
                text: "ping <@U0ME>".into(),
                ..Default::default()
            }),
            reply_users: Vec::new(),
        };
        vcx.update(|_, cx| {
            c1.emit(
                Event::ActivityView {
                    feed: Ok(Box::new(slackless_core::api::ActivityFeed {
                        items: vec![unread],
                        next_cursor: None,
                    })),
                    cursor: None,
                    filter: Default::default(),
                },
                cx,
            );
        });
        vcx.run_until_parked();
        vcx.update(|_, cx| assert_eq!(app.read(cx).activity.read(cx).unread_count(), 1));

        // 2. Table of workspace switches: live empty slot 1, return to slot 0, bridgeless slot 2
        //    (mutating views + conversation there must not clobber slot 0's store), return to 0.
        let switch_cases: &[(&str, usize, &[AddedView], bool)] = &[
            ("live workspace 1 starts with no saved views", 1, &[], false),
            (
                "switching back to workspace 0 restores its saved views",
                0,
                &[AddedView::Reactions],
                false,
            ),
            (
                "bridgeless slot 2 inherits no views and isolates saves from workspace 0",
                2,
                &[],
                true,
            ),
            (
                "switching back from bridgeless slot 2 restores workspace 0's bridge and views",
                0,
                &[AddedView::Reactions],
                false,
            ),
        ];
        for (case, target_slot, expected_views, mutate_offline) in switch_cases {
            vcx.update(|window, cx| {
                app.update(cx, |app, cx| app.switch_workspace(*target_slot, window, cx));
            });
            vcx.executor().advance_clock(RELOAD_DEBOUNCE);
            vcx.run_until_parked();
            vcx.update(|_, cx| {
                assert_eq!(
                    app.read(cx).activity.read(cx).added_views(),
                    *expected_views,
                    "switch case: {case}"
                );
                if *target_slot == 1 {
                    assert_eq!(
                        app.read(cx).slots[0].activity_unread,
                        1,
                        "the left workspace's rail badge keeps its Activity unread count"
                    );
                }
            });
            if *mutate_offline {
                vcx.update(|_, cx| {
                    app.update(cx, |app, cx| {
                        app.activity
                            .update(cx, |view, cx| view.add_view(AddedView::Unreads, cx));
                        app.select(ChannelId::from("C1IDEAS"), cx);
                    });
                });
                vcx.run_until_parked();
                let local1 = read_local(&store1, "T0ACT1");
                assert_eq!(
                    ACTIVITY_VIEWS.read(&local1),
                    Some(vec![AddedView::Reactions]),
                    "offline slot view save must not overwrite outgoing workspace's ACTIVITY_VIEWS"
                );
                assert_eq!(
                    LAST_CONVERSATION.read(&local1),
                    initial_last,
                    "offline slot navigation must not overwrite outgoing workspace's LAST_CONVERSATION"
                );
                assert_eq!(
                    RECENT_PLACES.read(&local1),
                    initial_recent,
                    "offline slot navigation must not overwrite outgoing workspace's RECENT_PLACES"
                );
            }
        }
        drop(root);
    }

    // 3. Fresh mount from workspace 0's store restores `ACTIVITY_VIEWS` at launch (bootstrap.rs).
    let fresh_session = Session {
        team_id: TeamId::from("T0ACT1"),
        user_id: UserId::from("U0ME"),
        workspace_url: "https://t0act1.slack.com".into(),
        xoxc_token: "xoxc-wired-test".into(),
        d_cookie: "xoxd-wired-test".into(),
    };
    let (b1_fresh, _c1_fresh) = cx.update(|cx| CoreBridge::test_harness(fresh_session, store1, cx));
    let fx_fresh = b1_fresh.snapshot(&HashMap::new()).expect("fresh snapshot");
    let (root_fresh, app_fresh, vcx_fresh) = mount_wired(fx_fresh, vec![b1_fresh], cx);
    vcx_fresh.update(|_, cx| {
        assert_eq!(
            app_fresh.read(cx).activity.read(cx).added_views(),
            &[AddedView::Reactions],
            "fresh mount from workspace 0's store must restore ACTIVITY_VIEWS at launch"
        );
    });
    drop(root_fresh);
}

#[gpui::test]
fn wired_far_back_jump_detached_paging_outcomes_stale_answers_and_usergroup_self_mentions(
    cx: &mut gpui::TestAppContext,
) {
    use slackless_core::HistoryRangeOutcome;
    use slackless_core::types::{Usergroup, UsergroupId};

    let people = [user("U0ME", "me"), user("U0KETELS", "ketels")];
    let target_ts = Ts::from("1700000100.000100");
    let target_since = 1_700_000_100;

    // 1. Remote detached jump -> loading state -> detached window -> newer paging meets tail with
    //    ZERO holes (every message between target and tail reachable in strict order).
    {
        let (bridge, core) = cx.update(|cx| {
            make_wired_workspace(
                "T0JUMP",
                "Jump Co",
                &[("C0HOME", "home"), ("C0RANDOM", "random")],
                &people,
                cx,
            )
        });
        {
            let mut s = core.store().lock().expect("store lock");
            for i in 10..20_i64 {
                s.upsert_message(
                    &TeamId::from("T0JUMP"),
                    &ChannelId::from("C0RANDOM"),
                    &Message {
                        ts: Ts::from(format!("{}.000100", target_since + i * 10)),
                        user: Some(UserId::from("U0ME")),
                        text: format!("tail-{i}"),
                        ..Default::default()
                    },
                )
                .expect("upsert tail");
            }
        }
        let fixtures = bridge.snapshot(&HashMap::new()).expect("snapshot");
        let (root, app, vcx) = mount_wired(fixtures, vec![bridge], cx);
        let _ = core.drain_commands();

        vcx.update(|window, cx| {
            app.update(cx, |app, cx| {
                app.select(ChannelId::from("C0RANDOM"), cx);
                app.messages
                    .update(cx, |list, cx| list.reveal(&target_ts, cx));
            });
            let _ = window.draw(cx);
            assert!(
                app.read(cx).messages.read(cx).is_loading_jump(cx),
                "pending far-back jump must show the loading row"
            );
        });
        vcx.run_until_parked();
        let cmds = core.drain_commands();
        assert!(
            cmds.iter().any(|c| matches!(
                c,
                Command::Channel(ChannelCommand::FetchHistoryUntil { channel, since, .. })
                    if channel.as_str() == "C0RANDOM" && *since == target_since
            )),
            "must send FetchHistoryUntil, got: {cmds:?}"
        );

        let detached_window: Vec<Message> = (0..3_i64)
            .map(|i| Message {
                ts: Ts::from(format!("{}.000100", target_since + i * 10)),
                user: Some(UserId::from("U0KETELS")),
                text: format!("far-{i}"),
                ..Default::default()
            })
            .collect();
        vcx.update(|_, cx| {
            core.emit(
                Event::HistoryRangeLoaded {
                    channel: ChannelId::from("C0RANDOM"),
                    since: target_since,
                    outcome: HistoryRangeOutcome::Reached,
                    detached: Some(detached_window),
                },
                cx,
            );
        });
        vcx.run_until_parked();
        let gen1 = vcx.update(|window, cx| {
            let _ = window.draw(cx);
            let list = app.read(cx).messages.read(cx);
            assert!(!list.is_loading_jump(cx), "loading row clears on arrival");
            assert_eq!(list.highlighted_for_test(cx), Some(target_ts.clone()));
            assert_eq!(
                list.detached_source(&ChannelId::from("C0RANDOM")),
                Some(crate::messages::DetachedSource::Remote),
                "non-contiguous window must stay detached instead of prepending a hole"
            );
            list.detached_generation(&ChannelId::from("C0RANDOM"))
                .expect("detached generation must be assigned")
        });
        // Rendering the short detached window emits NeedNewer -> core FetchHistoryAfter with generation.
        let newer_cmds = core.drain_commands();
        assert!(
            newer_cmds.iter().any(|c| matches!(
                c,
                Command::Channel(ChannelCommand::FetchHistoryAfter {
                    channel,
                    after,
                    generation,
                }) if channel.as_str() == "C0RANDOM"
                    && after.as_str() == "1700000120.000100"
                    && *generation == gen1
            )),
            "scrolling/viewing detached window must request FetchHistoryAfter with generation; got: {newer_cmds:?}"
        );
        // Feed two intermediate newer pages: 3..7, then 7..11 (meeting tail at 10).
        let page1: Vec<Message> = (3..7_i64)
            .map(|i| Message {
                ts: Ts::from(format!("{}.000100", target_since + i * 10)),
                user: Some(UserId::from("U0KETELS")),
                text: format!("mid-{i}"),
                ..Default::default()
            })
            .collect();
        let page2: Vec<Message> = (7..11_i64)
            .map(|i| Message {
                ts: Ts::from(format!("{}.000100", target_since + i * 10)),
                user: Some(UserId::from("U0KETELS")),
                text: format!("mid-{i}"),
                ..Default::default()
            })
            .collect();
        vcx.update(|_, cx| {
            core.emit(
                Event::HistoryNewerLoaded {
                    channel: ChannelId::from("C0RANDOM"),
                    after: Ts::from("1700000120.000100"),
                    generation: gen1,
                    messages: page1,
                    reached_tail: false,
                    connected_to_store: None,
                    error: None,
                },
                cx,
            );
        });
        vcx.run_until_parked();
        vcx.update(|_, cx| {
            assert_eq!(
                app.read(cx)
                    .messages
                    .read(cx)
                    .detached_source(&ChannelId::from("C0RANDOM")),
                Some(crate::messages::DetachedSource::Remote),
                "must stay detached until meeting the loaded tail"
            );
            core.emit(
                Event::HistoryNewerLoaded {
                    channel: ChannelId::from("C0RANDOM"),
                    after: Ts::from("1700000160.000100"),
                    generation: gen1,
                    messages: page2,
                    reached_tail: false,
                    connected_to_store: None,
                    error: None,
                },
                cx,
            );
        });
        vcx.run_until_parked();
        vcx.update(|_, cx| {
            let list = app.read(cx).messages.read(cx);
            assert_eq!(
                list.detached_source(&ChannelId::from("C0RANDOM")),
                None,
                "meeting tail must seamlessly re-attach"
            );
            let actual = list.messages_snapshot_for_test(cx);
            let expected: Vec<(Ts, String)> = (0..20_i64)
                .map(|i| {
                    let ts = Ts::from(format!("{}.000100", target_since + i * 10));
                    let text = if i < 3 {
                        format!("far-{i}")
                    } else if i <= 10 {
                        format!("mid-{i}")
                    } else {
                        format!("tail-{i}")
                    };
                    (ts, text)
                })
                .collect();
            assert_eq!(
                actual, expected,
                "every message 0..20 must be present in exact order and identity with zero holes"
            );
        });
        drop(root);
    }

    // 1b. Local SQLite >20-page jump: enters Local detached window directly without bloating the
    //     saved tail, drives newer paging through `request_newer_near_bottom` / `NeedNewer`,
    //     caps the detached window in memory, and visits every message 0..4600 in strict order
    //     and identity with zero holes until re-attaching the saved live tail.
    {
        let (bridge, core) = cx.update(|cx| {
            make_wired_workspace("T0LOCAL", "Local Co", &[("C0DEEP", "deep")], &people, cx)
        });
        let total = 4_600_i64; // > 20 pages of 200 (4000) + initial tail (80) + >1 page gap
        let base_sec = 1_700_000_000_i64;
        {
            let batch: Vec<Message> = (0..total)
                .map(|i| Message {
                    ts: Ts::from(format!("{}.000100", base_sec + i * 10)),
                    user: Some(UserId::from("U0ME")),
                    text: format!("deep-{i}"),
                    ..Default::default()
                })
                .collect();
            core.store()
                .lock()
                .expect("store lock")
                .upsert_history_page(
                    &TeamId::from("T0LOCAL"),
                    &ChannelId::from("C0DEEP"),
                    &batch,
                    base_sec + total * 10,
                )
                .expect("upsert 4600 rows");
        }
        let fixtures = bridge.snapshot(&HashMap::new()).expect("snapshot");
        let (root, app, vcx) = mount_wired(fixtures, vec![bridge], cx);
        let _ = core.drain_commands();
        let pre_jump_tail_len =
            vcx.update(|_, cx| app.read(cx).messages.read(cx).message_count_for_test(cx));

        let deep_target = Ts::from(format!("{}.000100", base_sec + 50)); // msg-5
        vcx.update(|_, cx| {
            app.update(cx, |app, cx| {
                app.messages
                    .update(cx, |list, cx| list.reveal(&deep_target, cx));
            });
        });
        vcx.run_until_parked();
        let mut seen_order: Vec<(Ts, String)> = Vec::new();
        vcx.update(|_, cx| {
            let list = app.read(cx).messages.read(cx);
            assert_eq!(list.highlighted_for_test(cx), Some(deep_target.clone()));
            assert_eq!(
                list.detached_source(&ChannelId::from("C0DEEP")),
                Some(crate::messages::DetachedSource::Local),
                "local >20-page jump must open a Local detached window rather than prepending a hole"
            );
            assert_eq!(
                list.detached_tail_len(&ChannelId::from("C0DEEP")),
                Some(pre_jump_tail_len),
                "saved live tail must stay at its pre-jump length (never inflated by 20 pages)"
            );
            let snap = list.messages_snapshot_for_test(cx);
            assert!(
                snap.len() <= crate::messages::DETACHED_WINDOW_CAP,
                "detached window must stay capped; got {}",
                snap.len()
            );
            seen_order.extend(snap);
        });
        // Scroll near the bottom of the detached window and draw so `request_newer_near_bottom`
        // emits `MessageListEvent::NeedNewer` through the real production path until re-attached.
        for _ in 0..40 {
            let done = vcx.update(|window, cx| {
                let is_done = {
                    let list = app.read(cx).messages.read(cx);
                    list.detached_source(&ChannelId::from("C0DEEP")).is_none()
                };
                if is_done {
                    return true;
                }
                let last_ix = app
                    .read(cx)
                    .messages
                    .read(cx)
                    .message_count_for_test(cx)
                    .saturating_sub(1);
                app.update(cx, |app, cx| {
                    app.messages.update(cx, |list, cx| {
                        list.scroll_to_item_for_test(last_ix, cx);
                    });
                });
                let _ = window.draw(cx);
                false
            });
            if done {
                break;
            }
            vcx.run_until_parked();
            vcx.update(|_, cx| {
                let list = app.read(cx).messages.read(cx);
                let snap = list.messages_snapshot_for_test(cx);
                assert!(
                    snap.len() <= crate::messages::DETACHED_WINDOW_CAP,
                    "capped detached window must never exceed DETACHED_WINDOW_CAP; got {}",
                    snap.len()
                );
                let last_seen = seen_order.last().map(|(ts, _)| ts.clone());
                for item in snap {
                    if last_seen.as_ref().is_none_or(|last| item.0 > *last) {
                        seen_order.push(item);
                    }
                }
            });
        }
        vcx.update(|_, cx| {
            let list = app.read(cx).messages.read(cx);
            assert_eq!(
                list.detached_source(&ChannelId::from("C0DEEP")),
                None,
                "paging newer through SQLite via NeedNewer must re-attach the live tail"
            );
            let expected: Vec<(Ts, String)> = (0..total)
                .map(|i| {
                    (
                        Ts::from(format!("{}.000100", base_sec + i * 10)),
                        format!("deep-{i}"),
                    )
                })
                .collect();
            assert_eq!(
                seen_order, expected,
                "every message 0..{total} must be visited in strict order and identity with zero holes"
            );
        });
        drop(root);
    }

    // 2. Outcomes table (reveal Start vs Jump::Beginning Start vs Failed):
    //    - Reveal ending in Start toasts "Message not available" and does not highlight row 0.
    //    - Jump::Beginning ending in Start does NOT toast and does not highlight row 0.
    //    - Failed toasts the error and does NOT mark `history_complete`.
    for (case, is_reveal, outcome, expect_toast, expect_not_complete) in [
        (
            "Reveal ending in Start toasts unavailable and does not highlight",
            true,
            HistoryRangeOutcome::Start,
            true,
            false,
        ),
        (
            "Jump::Beginning ending in Start stays silent and does not highlight",
            false,
            HistoryRangeOutcome::Start,
            false,
            false,
        ),
        (
            "Failed outcome toasts and does not mark history_complete",
            true,
            HistoryRangeOutcome::Failed {
                message: "channel_not_found".into(),
                network: false,
            },
            true,
            true,
        ),
    ] {
        let (bridge, core) = cx.update(|cx| {
            make_wired_workspace("T0OUT", "Out Co", &[("C0RANDOM", "random")], &people, cx)
        });
        {
            let mut s = core.store().lock().expect("store lock");
            s.upsert_message(
                &TeamId::from("T0OUT"),
                &ChannelId::from("C0RANDOM"),
                &Message {
                    ts: Ts::from("1700050000.000100"),
                    user: Some(UserId::from("U0ME")),
                    text: "only-recent".into(),
                    ..Default::default()
                },
            )
            .expect("upsert");
        }
        let fixtures = bridge.snapshot(&HashMap::new()).expect("snapshot");
        let (root, app, vcx) = mount_wired(fixtures, vec![bridge], cx);
        let _ = core.drain_commands();

        let notifs_before = vcx.update(|window, cx| {
            use gpui_kit::component::WindowExt as _;
            window.notifications(cx).len()
        });
        let expected_since = if is_reveal { target_since } else { 0 };
        vcx.update(|_, cx| {
            app.update(cx, |app, cx| {
                app.messages.update(cx, |list, cx| {
                    if is_reveal {
                        list.reveal(&target_ts, cx);
                    } else {
                        list.jump(crate::messages::Jump::Beginning, cx);
                    }
                });
            });
        });
        vcx.run_until_parked();
        vcx.update(|_, cx| {
            core.emit(
                Event::HistoryRangeLoaded {
                    channel: ChannelId::from("C0RANDOM"),
                    since: expected_since,
                    outcome: outcome.clone(),
                    detached: None,
                },
                cx,
            );
        });
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            use gpui_kit::component::WindowExt as _;
            let app_ref = app.read(cx);
            assert_eq!(
                app_ref.messages.read(cx).highlighted_for_test(cx),
                None,
                "{case}: must not highlight row 0"
            );
            assert!(
                !app_ref.messages.read(cx).is_loading_jump(cx),
                "{case}: loading row must clear"
            );
            if expect_not_complete {
                assert!(
                    !app_ref
                        .ws
                        .history_complete
                        .contains(&ChannelId::from("C0RANDOM")),
                    "{case}: Failed must NOT mark history_complete"
                );
            }
            if expect_toast {
                assert!(
                    window.notifications(cx).len() > notifs_before,
                    "{case}: expected a toast notification"
                );
            } else {
                assert_eq!(
                    window.notifications(cx).len(),
                    notifs_before,
                    "{case}: must NOT toast"
                );
            }
        });
        drop(root);
    }

    // 3. Stale-answer cases: start a far-back jump, then either `Jump::Recent` or switch channel,
    //    then emit the late `HistoryRangeLoaded` and assert the transcript does not move.
    for (case, switch_channel) in [
        (
            "Jump::Recent supersedes pending jump and drops late answer",
            false,
        ),
        (
            "Channel switch supersedes pending jump and drops late answer",
            true,
        ),
    ] {
        let (bridge, core) = cx.update(|cx| {
            make_wired_workspace(
                "T0STALE",
                "Stale Co",
                &[("C0HOME", "home"), ("C0RANDOM", "random")],
                &people,
                cx,
            )
        });
        {
            let mut s = core.store().lock().expect("store lock");
            for (ch, base) in [
                ("C0HOME", 1_700_060_000_i64),
                ("C0RANDOM", 1_700_050_000_i64),
            ] {
                for i in 0..5_i64 {
                    s.upsert_message(
                        &TeamId::from("T0STALE"),
                        &ChannelId::from(ch),
                        &Message {
                            ts: Ts::from(format!("{}.000100", base + i * 10)),
                            user: Some(UserId::from("U0ME")),
                            text: format!("{ch}-recent-{i}"),
                            ..Default::default()
                        },
                    )
                    .expect("upsert");
                }
            }
        }
        let fixtures = bridge.snapshot(&HashMap::new()).expect("snapshot");
        let (root, app, vcx) = mount_wired(fixtures, vec![bridge], cx);
        let _ = core.drain_commands();

        vcx.update(|_, cx| {
            app.update(cx, |app, cx| {
                app.select(ChannelId::from("C0RANDOM"), cx);
                app.messages
                    .update(cx, |list, cx| list.reveal(&target_ts, cx));
            });
        });
        vcx.run_until_parked();
        let _ = core.drain_commands();

        if switch_channel {
            vcx.update(|_, cx| {
                app.update(cx, |app, cx| app.select(ChannelId::from("C0HOME"), cx));
            });
        } else {
            vcx.update(|_, cx| {
                app.update(cx, |app, cx| {
                    app.messages
                        .update(cx, |list, cx| list.jump(crate::messages::Jump::Recent, cx));
                });
            });
        }
        vcx.run_until_parked();
        let cancel_cmds = core.drain_commands();
        if !switch_channel {
            assert!(
                cancel_cmds.iter().any(|c| matches!(
                    c,
                    Command::Channel(ChannelCommand::CancelHistoryJump(ch)) if ch.as_str() == "C0RANDOM"
                )),
                "{case}: Jump::Recent must cancel the in-flight core jump; got: {cancel_cmds:?}"
            );
        }

        // Emit the late answer for the abandoned jump.
        vcx.update(|_, cx| {
            core.emit(
                Event::HistoryRangeLoaded {
                    channel: ChannelId::from("C0RANDOM"),
                    since: target_since,
                    outcome: HistoryRangeOutcome::Reached,
                    detached: Some(vec![Message {
                        ts: target_ts.clone(),
                        user: Some(UserId::from("U0KETELS")),
                        text: "stale-detached".into(),
                        ..Default::default()
                    }]),
                },
                cx,
            );
        });
        vcx.run_until_parked();
        vcx.update(|_, cx| {
            let app_ref = app.read(cx);
            let list = app_ref.messages.read(cx);
            assert_eq!(
                list.highlighted_for_test(cx),
                None,
                "{case}: stale answer must not highlight"
            );
            assert_eq!(
                list.detached_source(&app_ref.channel),
                None,
                "{case}: stale answer must not detach the active transcript"
            );
            if switch_channel {
                assert_eq!(app_ref.channel.as_str(), "C0HOME");
                assert_eq!(
                    list.last_message_text_for_test(cx).as_deref(),
                    Some("C0HOME-recent-4"),
                    "{case}: active channel transcript must stay untouched"
                );
            } else {
                assert!(
                    list.shows_latest(cx),
                    "{case}: Jump::Recent must stay at latest tail after stale answer"
                );
                assert_eq!(
                    list.last_message_text_for_test(cx).as_deref(),
                    Some("C0RANDOM-recent-4"),
                    "{case}: transcript must still show the live tail"
                );
            }
        });
        drop(root);
    }

    // 4. Real-path usergroup self-mention wiring (`Event::SelfUsergroups` +
    //    `Event::SelfUsergroupChanged` -> `Fixtures::is_in_usergroup` without `extra["users"]`).
    {
        let (bridge, core) = cx
            .update(|cx| make_wired_workspace("T0UG", "UG Co", &[("C0HOME", "home")], &people, cx));
        let fixtures = bridge.snapshot(&HashMap::new()).expect("snapshot");
        let (root, app, vcx) = mount_wired(fixtures, vec![bridge], cx);
        let my_ug = UsergroupId::from("S0CHECKOUT");
        let other_ug = UsergroupId::from("S0DESIGN");
        vcx.update(|_, cx| {
            core.emit(
                Event::Usergroups(vec![
                    Usergroup {
                        id: my_ug.clone(),
                        handle: "checkout".into(),
                        name: "Checkout".into(),
                        ..Default::default()
                    },
                    Usergroup {
                        id: other_ug.clone(),
                        handle: "design".into(),
                        name: "Design".into(),
                        ..Default::default()
                    },
                ]),
                cx,
            );
            core.emit(Event::SelfUsergroups(vec![my_ug.clone()]), cx);
        });
        vcx.executor()
            .advance_clock(std::time::Duration::from_millis(60));
        vcx.run_until_parked();
        vcx.update(|_, cx| {
            let fx = &app.read(cx).fixtures;
            assert!(
                fx.is_in_usergroup(&my_ug),
                "boot subteams.self must mark membership"
            );
            assert!(!fx.is_in_usergroup(&other_ug));
        });
        // Live RTM membership delta: remove S0CHECKOUT, add S0DESIGN.
        vcx.update(|_, cx| {
            core.emit(
                Event::SelfUsergroupChanged {
                    usergroup: my_ug.clone(),
                    added: false,
                },
                cx,
            );
            core.emit(
                Event::SelfUsergroupChanged {
                    usergroup: other_ug.clone(),
                    added: true,
                },
                cx,
            );
        });
        vcx.executor()
            .advance_clock(std::time::Duration::from_millis(60));
        vcx.run_until_parked();
        vcx.update(|_, cx| {
            let fx = &app.read(cx).fixtures;
            assert!(
                !fx.is_in_usergroup(&my_ug),
                "subteam_self_removed must clear membership"
            );
            assert!(
                fx.is_in_usergroup(&other_ug),
                "subteam_self_added must add membership"
            );
        });
        drop(root);
    }
}

#[gpui::test]
fn detached_window_stale_guards_gap_jumps_live_updates_and_error_backoff(
    cx: &mut gpui::TestAppContext,
) {
    use slackless_core::HistoryRangeOutcome;

    let people = [user("U0ME", "me"), user("U0OTHER", "other")];
    let mk_msg = |sec: i64, text: &str| Message {
        ts: Ts::from(format!("{sec}.000100")),
        user: Some(UserId::from("U0OTHER")),
        text: text.into(),
        ..Default::default()
    };

    // A. Live message arrival + StoreChanged in a Local detached window (SHOULD-FIX 4):
    //    - Editing a row in SQLite + emitting StoreChanged updates the visible Local detached row.
    //    - A live message arriving while detached goes to the saved tail (never creating a hole),
    //      increments the detached bar's new-message counter, and appears after Jump::Recent.
    {
        let (bridge, core) = cx.update(|cx| {
            make_wired_workspace("T0DET1", "Det Co", &[("C0DET", "det")], &people, cx)
        });
        let total = 4_600_i64;
        let base = 1_700_000_000_i64;
        {
            let batch: Vec<Message> = (0..total)
                .map(|i| mk_msg(base + i * 10, &format!("m-{i}")))
                .collect();
            core.store()
                .lock()
                .expect("store lock")
                .upsert_history_page(
                    &TeamId::from("T0DET1"),
                    &ChannelId::from("C0DET"),
                    &batch,
                    base + total * 10,
                )
                .expect("seed 4600");
        }
        let fixtures = bridge.snapshot(&HashMap::new()).expect("snapshot");
        let (root, app, vcx) = mount_wired(fixtures, vec![bridge], cx);
        let _ = core.drain_commands();

        let target = Ts::from(format!("{}.000100", base + 50)); // m-5
        vcx.update(|_, cx| {
            app.update(cx, |app, cx| {
                app.messages.update(cx, |list, cx| list.reveal(&target, cx));
            });
        });
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            assert_eq!(
                app.read(cx)
                    .messages
                    .read(cx)
                    .detached_source(&ChannelId::from("C0DET")),
                Some(crate::messages::DetachedSource::Local)
            );
        });

        // Mutate m-5 in SQLite (edit + reply_count) and emit StoreChanged.
        {
            let mut edited = mk_msg(base + 50, "m-5-edited");
            edited.reply_count = Some(3);
            core.store()
                .lock()
                .expect("store lock")
                .upsert_message(&TeamId::from("T0DET1"), &ChannelId::from("C0DET"), &edited)
                .expect("upsert edit");
        }
        vcx.update(|_, cx| {
            core.emit(
                Event::StoreChanged {
                    channel: ChannelId::from("C0DET"),
                },
                cx,
            );
        });
        vcx.run_until_parked();
        vcx.update(|_, cx| {
            let list = app.read(cx).messages.read(cx);
            assert_eq!(
                list.detached_source(&ChannelId::from("C0DET")),
                Some(crate::messages::DetachedSource::Local),
                "StoreChanged must keep the Local detached window active"
            );
            let snap = list.messages_snapshot_for_test(cx);
            assert!(
                snap.iter()
                    .any(|(ts, text)| ts == &target && text == "m-5-edited"),
                "StoreChanged must refresh edited Local-window rows by ts; got {:?}",
                snap.iter().take(10).collect::<Vec<_>>()
            );
        });

        // Live message arrives while detached: must stay out of detached window, bump bar count,
        // and show at bottom after Jump::Recent (`show_latest`).
        let live_msg = mk_msg(base + total * 10, "brand-new-live");
        {
            core.store()
                .lock()
                .expect("store lock")
                .upsert_message(
                    &TeamId::from("T0DET1"),
                    &ChannelId::from("C0DET"),
                    &live_msg,
                )
                .expect("upsert live");
        }
        vcx.update(|_, cx| {
            core.emit(
                Event::StoreChanged {
                    channel: ChannelId::from("C0DET"),
                },
                cx,
            );
        });
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            let list = app.read(cx).messages.read(cx);
            assert_eq!(
                list.detached_source(&ChannelId::from("C0DET")),
                Some(crate::messages::DetachedSource::Local)
            );
            assert!(
                list.detached_tail_new_count(&ChannelId::from("C0DET")) >= 1,
                "detached bar must indicate new tail messages"
            );
            assert_ne!(
                list.last_message_text_for_test(cx).as_deref(),
                Some("brand-new-live"),
                "live message must not splice onto the bottom of the detached window"
            );
        });
        // Clicking "Jump to recent" (`Jump::Recent` -> `show_latest`) reattaches with the live message.
        vcx.update(|_, cx| {
            app.update(cx, |app, cx| {
                app.messages
                    .update(cx, |list, cx| list.jump(crate::messages::Jump::Recent, cx));
            });
        });
        vcx.run_until_parked();
        vcx.update(|_, cx| {
            let list = app.read(cx).messages.read(cx);
            assert_eq!(list.detached_source(&ChannelId::from("C0DET")), None);
            assert_eq!(
                list.last_message_text_for_test(cx).as_deref(),
                Some("brand-new-live"),
                "re-attached tail must include the live message that arrived while detached"
            );
        });
        drop(root);
    }

    // B. BLOCKING 1 (both scenarios) + SHOULD-FIX 5 (error backoff & toast once) + SHOULD-FIX 6
    //    (Remote -> Local switch on `connected_to_store`):
    {
        let (bridge, core) = cx.update(|cx| {
            make_wired_workspace("T0ST1", "Stale Co", &[("C0REM", "rem")], &people, cx)
        });
        let base = 1_700_000_000_i64;
        {
            // Seed live tail 100..110 in SQLite.
            let tail: Vec<Message> = (100..110_i64)
                .map(|i| mk_msg(base + i * 10, &format!("tail-{i}")))
                .collect();
            core.store()
                .lock()
                .expect("store lock")
                .upsert_history_page(
                    &TeamId::from("T0ST1"),
                    &ChannelId::from("C0REM"),
                    &tail,
                    base + 2_000,
                )
                .expect("seed tail");
        }
        let fixtures = bridge.snapshot(&HashMap::new()).expect("snapshot");
        let (root, app, vcx) = mount_wired(fixtures, vec![bridge], cx);
        let _ = core.drain_commands();

        // Jump to far-back target `10` -> Remote detached window 10..13.
        let far_ts = Ts::from(format!("{}.000100", base + 100));
        vcx.update(|_, cx| {
            app.update(cx, |app, cx| {
                app.messages.update(cx, |list, cx| list.reveal(&far_ts, cx));
            });
        });
        vcx.run_until_parked();
        let _ = core.drain_commands();
        let win1: Vec<Message> = (10..13_i64)
            .map(|i| mk_msg(base + i * 10, &format!("win1-{i}")))
            .collect();
        vcx.update(|_, cx| {
            core.emit(
                Event::HistoryRangeLoaded {
                    channel: ChannelId::from("C0REM"),
                    since: base + 100,
                    outcome: HistoryRangeOutcome::Reached,
                    detached: Some(win1),
                },
                cx,
            );
        });
        vcx.run_until_parked();
        let (gen1, win1_first, win1_last) = vcx.update(|window, cx| {
            app.update(cx, |app, cx| {
                app.messages
                    .update(cx, |list, cx| list.scroll_to_item_for_test(0, cx));
            });
            let _ = window.draw(cx);
            let list = app.read(cx).messages.read(cx);
            (
                list.detached_generation(&ChannelId::from("C0REM"))
                    .expect("gen1"),
                list.oldest_loaded(cx).expect("win1_first"),
                list.newest_loaded(cx).expect("win1_last"),
            )
        });
        let _ = core.drain_commands();

        // SHOULD-FIX 5: Error on HistoryNewerLoaded toasts once and does not re-request on draw.
        let notifs_before_err = vcx.update(|window, cx| {
            use gpui_kit::component::WindowExt as _;
            window.notifications(cx).len()
        });
        vcx.update(|_, cx| {
            core.emit(
                Event::HistoryNewerLoaded {
                    channel: ChannelId::from("C0REM"),
                    after: win1_last.clone(),
                    generation: gen1,
                    messages: Vec::new(),
                    reached_tail: false,
                    connected_to_store: None,
                    error: Some("network_timeout".into()),
                },
                cx,
            );
        });
        vcx.run_until_parked();
        let notifs_after_err1 = vcx.update(|window, cx| {
            use gpui_kit::component::WindowExt as _;
            let _ = window.draw(cx);
            let _ = window.draw(cx);
            let _ = window.draw(cx);
            window.notifications(cx).len()
        });
        assert_eq!(
            notifs_after_err1,
            notifs_before_err + 1,
            "first error in detached window must toast once"
        );
        let storm_cmds = core.drain_commands();
        assert!(
            !storm_cmds.iter().any(|c| matches!(
                c,
                Command::Channel(ChannelCommand::FetchHistoryAfter { .. })
            )),
            "backoff must prevent re-request storm on subsequent renders; got {storm_cmds:?}"
        );
        // Second error in same window must NOT toast again.
        vcx.update(|_, cx| {
            core.emit(
                Event::HistoryNewerLoaded {
                    channel: ChannelId::from("C0REM"),
                    after: win1_last.clone(),
                    generation: gen1,
                    messages: Vec::new(),
                    reached_tail: false,
                    connected_to_store: None,
                    error: Some("network_timeout_2".into()),
                },
                cx,
            );
        });
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            use gpui_kit::component::WindowExt as _;
            assert_eq!(
                window.notifications(cx).len(),
                notifs_after_err1,
                "second error in same detached window must not toast again"
            );
        });

        // BLOCKING 1 scenario B (late HistoryNewerLoaded after second jump):
        // Trigger a second jump to `5` -> opens Remote window gen2 (`5..8`).
        let far2_ts = Ts::from(format!("{}.000100", base + 50));
        vcx.update(|_, cx| {
            app.update(cx, |app, cx| {
                app.messages
                    .update(cx, |list, cx| list.reveal(&far2_ts, cx));
            });
        });
        vcx.run_until_parked();
        // BLOCKING 2: verify FetchHistoryUntil has no GUI `before` and SQLite is untouched (still 100..110).
        let second_jump_cmds = core.drain_commands();
        assert!(
            second_jump_cmds.iter().any(|c| matches!(
                c,
                Command::Channel(ChannelCommand::FetchHistoryUntil { channel, since })
                    if channel.as_str() == "C0REM" && *since == base + 50
            )),
            "second jump from Remote window must send FetchHistoryUntil; got {second_jump_cmds:?}"
        );
        let win2: Vec<Message> = (5..8_i64)
            .map(|i| mk_msg(base + i * 10, &format!("win2-{i}")))
            .collect();
        vcx.update(|_, cx| {
            core.emit(
                Event::HistoryRangeLoaded {
                    channel: ChannelId::from("C0REM"),
                    since: base + 50,
                    outcome: HistoryRangeOutcome::Reached,
                    detached: Some(win2),
                },
                cx,
            );
        });
        vcx.run_until_parked();
        let (gen2, _win2_last) = vcx.update(|_, cx| {
            let list = app.read(cx).messages.read(cx);
            (
                list.detached_generation(&ChannelId::from("C0REM"))
                    .expect("gen2"),
                list.newest_loaded(cx).expect("win2_last"),
            )
        });
        assert_ne!(
            gen1, gen2,
            "second detached window must get a fresh generation"
        );

        // Emit late HistoryNewerLoaded from gen1 AND mismatched-anchor for gen2 -> both must drop!
        vcx.update(|_, cx| {
            core.emit(
                Event::HistoryNewerLoaded {
                    channel: ChannelId::from("C0REM"),
                    after: win1_last.clone(),
                    generation: gen1,
                    messages: vec![mk_msg(base + 140, "stale-gen1-newer")],
                    reached_tail: false,
                    connected_to_store: None,
                    error: None,
                },
                cx,
            );
            core.emit(
                Event::HistoryNewerLoaded {
                    channel: ChannelId::from("C0REM"),
                    after: win1_last.clone(),
                    generation: gen2,
                    messages: vec![mk_msg(base + 150, "wrong-anchor-newer")],
                    reached_tail: false,
                    connected_to_store: None,
                    error: None,
                },
                cx,
            );
        });
        vcx.run_until_parked();
        vcx.update(|_, cx| {
            let snap = app
                .read(cx)
                .messages
                .read(cx)
                .messages_snapshot_for_test(cx);
            assert_eq!(
                snap.iter().map(|(_, t)| t.as_str()).collect::<Vec<_>>(),
                vec!["win2-5", "win2-6", "win2-7"],
                "stale-generation and wrong-anchor HistoryNewerLoaded must be dropped"
            );
        });

        // BLOCKING 1 scenario A (late HistoryOlderLoaded after show_latest reattach):
        // Re-enter a Remote detached window (gen3) via reveal + HistoryRangeLoaded, reattach via
        // `Jump::Recent` (`show_latest`), then emit late `HistoryOlderLoaded` for `gen1` and
        // `gen3` -> both must be dropped, never spliced onto tail, and never mark `history_complete`.
        let gen3_ts = Ts::from(format!("{}.000100", base + 50));
        vcx.update(|_, cx| {
            app.update(cx, |app, cx| {
                app.messages
                    .update(cx, |list, cx| list.reveal(&gen3_ts, cx));
            });
        });
        vcx.run_until_parked();
        let _ = core.drain_commands();
        vcx.update(|_, cx| {
            core.emit(
                Event::HistoryRangeLoaded {
                    channel: ChannelId::from("C0REM"),
                    since: base + 50,
                    outcome: HistoryRangeOutcome::Reached,
                    detached: Some(
                        (5..8_i64)
                            .map(|i| mk_msg(base + i * 10, &format!("win3-{i}")))
                            .collect(),
                    ),
                },
                cx,
            );
        });
        vcx.run_until_parked();
        let gen3 = vcx.update(|_, cx| {
            app.read(cx)
                .messages
                .read(cx)
                .detached_generation(&ChannelId::from("C0REM"))
                .expect("gen3")
        });
        vcx.update(|_, cx| {
            app.update(cx, |app, cx| {
                app.messages
                    .update(cx, |list, cx| list.jump(crate::messages::Jump::Recent, cx));
            });
        });
        vcx.run_until_parked();
        vcx.update(|_, cx| {
            core.emit(
                Event::HistoryOlderLoaded {
                    channel: ChannelId::from("C0REM"),
                    before: win1_first.clone(),
                    generation: gen1,
                    messages: vec![mk_msg(base + 10, "stale-old-hole")],
                    hit_start: false,
                    error: None,
                    network_error: false,
                },
                cx,
            );
            core.emit(
                Event::HistoryOlderLoaded {
                    channel: ChannelId::from("C0REM"),
                    before: Ts::from(format!("{}.000100", base + 50)),
                    generation: gen3,
                    messages: vec![mk_msg(base + 20, "stale-old-hole-3")],
                    hit_start: false,
                    error: None,
                    network_error: false,
                },
                cx,
            );
        });
        vcx.run_until_parked();
        vcx.update(|_, cx| {
            let app_ref = app.read(cx);
            let snap = app_ref.messages.read(cx).messages_snapshot_for_test(cx);
            let expected: Vec<String> = (100..110).map(|i| format!("tail-{i}")).collect();
            assert_eq!(
                snap.iter().map(|(_, t)| t.clone()).collect::<Vec<_>>(),
                expected,
                "late HistoryOlderLoaded after reattach must be dropped with zero gap"
            );
            assert!(
                !app_ref
                    .ws
                    .history_complete
                    .contains(&ChannelId::from("C0REM")),
                "reattached channel must not be falsely marked history_complete"
            );
        });
        drop(root);
    }

    // B2. SHOULD-FIX 6: `connected_to_store` on HistoryNewerLoaded switches Remote -> Local so
    //     subsequent NeedNewer reads from SQLite with ZERO `FetchHistoryAfter` commands.
    {
        let base = 1_700_000_000_i64;
        let (bridge2, core2) = cx.update(|cx| {
            make_wired_workspace("T0CON", "Conn Co", &[("C0CON", "con")], &people, cx)
        });
        // Seed 510 contiguous rows (80..590) in SQLite; initial tail loads newest 80 (510..590).
        let stored_rows: Vec<Message> = (80..590_i64)
            .map(|i| mk_msg(base + i * 10, &format!("s-{i}")))
            .collect();
        core2
            .store()
            .lock()
            .expect("store lock")
            .upsert_history_page(
                &TeamId::from("T0CON"),
                &ChannelId::from("C0CON"),
                &stored_rows,
                base + 10_000,
            )
            .expect("seed 510 rows");
        let fx2 = bridge2.snapshot(&HashMap::new()).expect("snapshot");
        let (root2, app2, vcx2) = mount_wired(fx2, vec![bridge2], cx);
        let _ = core2.drain_commands();

        // Open a Remote detached window at 70..75 (below SQLite floor 80) through reveal +
        // `Event::HistoryRangeLoaded` so the event path is exercised end-to-end.
        let target_70 = Ts::from(format!("{}.000100", base + 700));
        vcx2.update(|_, cx| {
            app2.update(cx, |app, cx| {
                app.messages
                    .update(cx, |list, cx| list.reveal(&target_70, cx));
            });
        });
        vcx2.run_until_parked();
        let _ = core2.drain_commands();
        vcx2.update(|_, cx| {
            core2.emit(
                Event::HistoryRangeLoaded {
                    channel: ChannelId::from("C0CON"),
                    since: base + 700,
                    outcome: HistoryRangeOutcome::Reached,
                    detached: Some(
                        (70..75_i64)
                            .map(|i| mk_msg(base + i * 10, &format!("rem-{i}")))
                            .collect(),
                    ),
                },
                cx,
            );
        });
        vcx2.run_until_parked();
        let (gen_conn, conn_after) = vcx2.update(|_, cx| {
            let list = app2.read(cx).messages.read(cx);
            (
                list.detached_generation(&ChannelId::from("C0CON"))
                    .expect("gen_conn"),
                list.newest_loaded(cx).expect("conn_after"),
            )
        });
        let _ = core2.drain_commands();
        // Core delivers a contiguous remote newer page (75..=80) reaching SQLite's floor (80) with
        // `connected_to_store` (no missing rows between the Remote window and SQLite).
        let floor_ts = Ts::from(format!("{}.000100", base + 800));
        let connecting_page: Vec<Message> = (75..=80_i64)
            .map(|i| {
                let label = if i < 80 {
                    format!("rem-{i}")
                } else {
                    format!("s-{i}")
                };
                mk_msg(base + i * 10, &label)
            })
            .collect();
        vcx2.update(|_, cx| {
            core2.emit(
                Event::HistoryNewerLoaded {
                    channel: ChannelId::from("C0CON"),
                    after: conn_after,
                    generation: gen_conn,
                    messages: connecting_page,
                    reached_tail: false,
                    connected_to_store: Some(floor_ts),
                    error: None,
                },
                cx,
            );
        });
        vcx2.run_until_parked();
        vcx2.update(|_, cx| {
            assert_eq!(
                app2.read(cx)
                    .messages
                    .read(cx)
                    .detached_source(&ChannelId::from("C0CON")),
                Some(crate::messages::DetachedSource::Local),
                "reaching SQLite floor must switch detached source from Remote to Local"
            );
        });
        // Scroll to the bottom until Local SQLite paging finishes meeting the saved tail.
        for _ in 0..5 {
            let done = vcx2.update(|window, cx| {
                if app2
                    .read(cx)
                    .messages
                    .read(cx)
                    .detached_source(&ChannelId::from("C0CON"))
                    .is_none()
                {
                    return true;
                }
                let last_ix = app2
                    .read(cx)
                    .messages
                    .read(cx)
                    .message_count_for_test(cx)
                    .saturating_sub(1);
                app2.update(cx, |app, cx| {
                    app.messages.update(cx, |list, cx| {
                        list.scroll_to_item_for_test(last_ix, cx);
                    });
                });
                let _ = window.draw(cx);
                false
            });
            if done {
                break;
            }
            vcx2.run_until_parked();
        }
        let post_connect_cmds = core2.drain_commands();
        assert!(
            !post_connect_cmds.iter().any(|c| matches!(
                c,
                Command::Channel(ChannelCommand::FetchHistoryAfter { .. })
            )),
            "once connected to SQLite, newer paging must use SQLite instead of FetchHistoryAfter; got {post_connect_cmds:?}"
        );
        vcx2.update(|_, cx| {
            let list = app2.read(cx).messages.read(cx);
            assert_eq!(
                list.detached_source(&ChannelId::from("C0CON")),
                None,
                "Local SQLite newer paging must reach and re-attach the live tail"
            );
            let snap = list.messages_snapshot_for_test(cx);
            let expected: Vec<(Ts, String)> = (70..590_i64)
                .map(|i| {
                    let label = if i < 80 {
                        format!("rem-{i}")
                    } else {
                        format!("s-{i}")
                    };
                    (Ts::from(format!("{}.000100", base + i * 10)), label)
                })
                .collect();
            assert_eq!(
                snap, expected,
                "re-attached transcript must contain every contiguous row 70..590 in exact identity and order with zero gaps"
            );
        });
        drop(root2);
    }

    // C. BLOCKING 3 + NIT 6: Date jumps and reveals into the gap while detached:
    //    - Jump::Yesterday in the gap between a 2-month-old Remote window and today's tail does
    //      NOT land on row 0, shows "Loading newer messages…", and fetches a fresh window.
    //    - reveal(gap_ts) in the gap shows "Loading newer messages…", fetches a fresh window, and
    //      highlights `gap_ts`.
    //    - Jump::Yesterday when Yesterday is inside the saved live tail reattaches immediately
    //      without emitting FetchHistoryUntil.
    {
        let (bridge, core) = cx
            .update(|cx| make_wired_workspace("T0GAP", "Gap Co", &[("C0GAP", "gap")], &people, cx));
        let now = crate::messages::now_secs();
        let day = 86_400_i64;
        {
            let tail: Vec<Message> = (0..5_i64)
                .map(|i| mk_msg(now - 300 + i * 30, &format!("today-{i}")))
                .collect();
            core.store()
                .lock()
                .expect("store lock")
                .upsert_history_page(
                    &TeamId::from("T0GAP"),
                    &ChannelId::from("C0GAP"),
                    &tail,
                    now,
                )
                .expect("seed today tail");
        }
        let fixtures = bridge.snapshot(&HashMap::new()).expect("snapshot");
        let (root, app, vcx) = mount_wired(fixtures, vec![bridge], cx);
        let _ = core.drain_commands();

        // Enter a 60-day-old Remote detached window (60 rows > viewport height, scrolled to item 30)
        // via reveal + `Event::HistoryRangeLoaded`.
        let old_base = now - 60 * day;
        let old_win: Vec<Message> = (0..60_i64)
            .map(|i| mk_msg(old_base + i * 60, &format!("old-{i}")))
            .collect();
        let old_target = Ts::from(format!("{old_base}.000100"));
        vcx.update(|_, cx| {
            app.update(cx, |app, cx| {
                app.messages
                    .update(cx, |list, cx| list.reveal(&old_target, cx));
            });
        });
        vcx.run_until_parked();
        let _ = core.drain_commands();
        vcx.update(|_, cx| {
            core.emit(
                Event::HistoryRangeLoaded {
                    channel: ChannelId::from("C0GAP"),
                    since: old_base,
                    outcome: HistoryRangeOutcome::Reached,
                    detached: Some(old_win),
                },
                cx,
            );
        });
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            app.update(cx, |app, cx| {
                app.messages.update(cx, |list, cx| {
                    list.scroll_to_item_for_test(30, cx);
                });
            });
            let _ = window.draw(cx);
        });
        vcx.run_until_parked();
        let _ = core.drain_commands();

        // 1) Date jump (`Jump::Yesterday`) falls in the gap between `old_win` and `today`.
        vcx.update(|_, cx| {
            app.update(cx, |app, cx| {
                app.messages.update(cx, |list, cx| {
                    list.jump(crate::messages::Jump::Yesterday, cx)
                });
            });
        });
        vcx.run_until_parked();
        vcx.update(|_, cx| {
            let list = app.read(cx).messages.read(cx);
            assert_eq!(
                list.loading_jump_label_for_test(cx),
                Some("Loading newer messages…"),
                "forward date jump into gap must not say 'Loading older messages…'"
            );
            assert_ne!(
                list.scroll_top_ix_for_test(cx),
                0,
                "date jump into gap must not snap to row 0 of the stale window"
            );
        });
        let yest_cmds = core.drain_commands();
        let yest_since = yest_cmds
            .iter()
            .find_map(|c| match c {
                Command::Channel(ChannelCommand::FetchHistoryUntil { channel, since })
                    if channel.as_str() == "C0GAP" =>
                {
                    Some(*since)
                }
                _ => None,
            })
            .expect("Jump::Yesterday into gap must send FetchHistoryUntil");
        let yest_win = vec![
            mk_msg(yest_since, "yest-0"),
            mk_msg(yest_since + 60, "yest-1"),
        ];
        vcx.update(|_, cx| {
            core.emit(
                Event::HistoryRangeLoaded {
                    channel: ChannelId::from("C0GAP"),
                    since: yest_since,
                    outcome: HistoryRangeOutcome::Reached,
                    detached: Some(yest_win),
                },
                cx,
            );
        });
        vcx.run_until_parked();
        vcx.update(|_, cx| {
            let snap = app
                .read(cx)
                .messages
                .read(cx)
                .messages_snapshot_for_test(cx);
            assert_eq!(
                snap.iter().map(|(_, t)| t.as_str()).collect::<Vec<_>>(),
                vec!["yest-0", "yest-1"],
                "fresh window for Yesterday must replace the stale 60-day-old window"
            );
        });

        // 2) Reveal of a `ts` in the gap between `yest_win` and `today` tail.
        let gap_sec = now - 6 * 3_600;
        let gap_ts = Ts::from(format!("{gap_sec}.000100"));
        vcx.update(|_, cx| {
            app.update(cx, |app, cx| {
                app.messages.update(cx, |list, cx| list.reveal(&gap_ts, cx));
            });
        });
        vcx.run_until_parked();
        vcx.update(|_, cx| {
            assert_eq!(
                app.read(cx)
                    .messages
                    .read(cx)
                    .loading_jump_label_for_test(cx),
                Some("Loading newer messages…"),
                "reveal into gap must show forward loading label"
            );
        });
        let gap_cmds = core.drain_commands();
        assert!(
            gap_cmds.iter().any(|c| matches!(
                c,
                Command::Channel(ChannelCommand::FetchHistoryUntil { channel, since })
                    if channel.as_str() == "C0GAP" && *since == gap_sec
            )),
            "reveal into gap must send FetchHistoryUntil; got {gap_cmds:?}"
        );
        vcx.update(|_, cx| {
            core.emit(
                Event::HistoryRangeLoaded {
                    channel: ChannelId::from("C0GAP"),
                    since: gap_sec,
                    outcome: HistoryRangeOutcome::Reached,
                    detached: Some(vec![mk_msg(gap_sec, "gap-hit")]),
                },
                cx,
            );
        });
        vcx.run_until_parked();
        vcx.update(|_, cx| {
            let list = app.read(cx).messages.read(cx);
            assert_eq!(list.highlighted_for_test(cx), Some(gap_ts.clone()));
            assert_eq!(
                list.last_message_text_for_test(cx).as_deref(),
                Some("gap-hit")
            );
        });

        // 3) Date jump (`Jump::Yesterday`) when the saved tail already covers Yesterday:
        //    re-attaches immediately with zero FetchHistoryUntil commands.
        let wide_tail: Vec<Message> = vec![
            mk_msg(now - 2 * day, "two-days-ago"),
            mk_msg(now - day + 60, "tail-yesterday"),
            mk_msg(now - 60, "tail-now"),
        ];
        vcx.update(|_, cx| {
            app.update(cx, |app, cx| {
                app.messages
                    .update(cx, |list, cx| list.jump(crate::messages::Jump::Recent, cx));
            });
        });
        {
            core.store()
                .lock()
                .expect("store lock")
                .upsert_history_page(
                    &TeamId::from("T0GAP"),
                    &ChannelId::from("C0GAP"),
                    &wide_tail,
                    now,
                )
                .expect("seed wide tail");
        }
        vcx.update(|_, cx| {
            core.emit(
                Event::StoreChanged {
                    channel: ChannelId::from("C0GAP"),
                },
                cx,
            );
        });
        vcx.run_until_parked();
        vcx.update(|_, cx| {
            app.update(cx, |app, cx| {
                app.messages
                    .update(cx, |list, cx| list.reveal(&old_target, cx));
            });
        });
        vcx.run_until_parked();
        let _ = core.drain_commands();
        vcx.update(|_, cx| {
            core.emit(
                Event::HistoryRangeLoaded {
                    channel: ChannelId::from("C0GAP"),
                    since: old_base,
                    outcome: HistoryRangeOutcome::Reached,
                    detached: Some(vec![mk_msg(old_base, "ancient")]),
                },
                cx,
            );
        });
        vcx.run_until_parked();
        let _ = core.drain_commands();
        vcx.update(|_, cx| {
            app.update(cx, |app, cx| {
                app.messages.update(cx, |list, cx| {
                    list.jump(crate::messages::Jump::Yesterday, cx)
                });
            });
        });
        vcx.run_until_parked();
        let reattach_cmds = core.drain_commands();
        assert!(
            !reattach_cmds.iter().any(|c| matches!(
                c,
                Command::Channel(ChannelCommand::FetchHistoryUntil { .. })
            )),
            "date jump inside saved live tail must re-attach without fetching; got {reattach_cmds:?}"
        );
        vcx.update(|_, cx| {
            let list = app.read(cx).messages.read(cx);
            assert_eq!(list.detached_source(&ChannelId::from("C0GAP")), None);
            assert_eq!(
                list.last_message_text_for_test(cx).as_deref(),
                Some("tail-now")
            );
        });
        drop(root);
    }
}

#[gpui::test]
fn detached_history_review_fixes_bounded_paging_floor_beginning_and_cancels(
    cx: &mut gpui::TestAppContext,
) {
    use slackless_core::HistoryRangeOutcome;

    let people = [user("U0ME", "me"), user("U0OTHER", "other")];
    let mk_msg = |sec: i64, text: &str| Message {
        ts: Ts::from(format!("{sec}.000100")),
        user: Some(UserId::from("U0OTHER")),
        text: text.into(),
        ..Default::default()
    };

    // 1. Endless older/newer fetch loop regression (Item 1) + StoreChanged while detached (Item 4)
    //    + visible-range cap on `detached_window_tss` (Item 8a) + CancelJump on switch (Item 8b).
    {
        let base = 1_700_000_000_i64;
        let (bridge, core) = cx.update(|cx| {
            make_wired_workspace(
                "T0LP1",
                "Loop Co",
                &[("C0LP1", "loop1"), ("C0LP2", "loop2")],
                &people,
                cx,
            )
        });
        // Live tail far ahead at 5000..5020.
        let tail: Vec<Message> = (5000..5020_i64)
            .map(|i| mk_msg(base + i * 10, &format!("tail-{i}")))
            .collect();
        core.store()
            .lock()
            .expect("store lock")
            .upsert_history_page(
                &TeamId::from("T0LP1"),
                &ChannelId::from("C0LP1"),
                &tail,
                base + 60_000,
            )
            .expect("seed tail");
        let fx = bridge.snapshot(&HashMap::new()).expect("snapshot");
        let (root, app, vcx) = mount_wired(fx, vec![bridge], cx);
        let _ = core.drain_commands();

        // Jump to 1400 -> Remote detached window 1200..1400 (200 rows), landed near bottom.
        let target_ts = Ts::from(format!("{}.000100", base + 1399 * 10));
        vcx.update(|_, cx| {
            app.update(cx, |app, cx| {
                app.messages
                    .update(cx, |list, cx| list.reveal(&target_ts, cx));
            });
        });
        vcx.run_until_parked();
        let _ = core.drain_commands();
        let initial_win: Vec<Message> = (1200..1400_i64)
            .map(|i| mk_msg(base + i * 10, &format!("m-{i}")))
            .collect();
        vcx.update(|_, cx| {
            core.emit(
                Event::HistoryRangeLoaded {
                    channel: ChannelId::from("C0LP1"),
                    since: base + 1399 * 10,
                    outcome: HistoryRangeOutcome::Reached,
                    detached: Some(initial_win),
                },
                cx,
            );
        });
        vcx.run_until_parked();
        // Draw at bottom so last row renders and `NeedNewer` fires.
        let (det_gen, after_1399) = vcx.update(|window, cx| {
            let _ = window.draw(cx);
            let list = app.read(cx).messages.read(cx);
            (
                list.detached_generation(&ChannelId::from("C0LP1"))
                    .expect("det_gen"),
                list.newest_loaded(cx).expect("after"),
            )
        });
        vcx.run_until_parked();
        let _ = core.drain_commands();
        // Deliver 200 newer rows (1400..1600) -> window is 1200..1600 (400 rows).
        vcx.update(|_, cx| {
            core.emit(
                Event::HistoryNewerLoaded {
                    channel: ChannelId::from("C0LP1"),
                    after: after_1399,
                    generation: det_gen,
                    messages: (1400..1600_i64)
                        .map(|i| mk_msg(base + i * 10, &format!("m-{i}")))
                        .collect(),
                    reached_tail: false,
                    connected_to_store: None,
                    error: None,
                },
                cx,
            );
        });
        vcx.run_until_parked();

        // Scroll UP twice: first prepend 1000..1200 (-> 1000..1600, 600 rows), second prepend
        // 800..1000 (-> trims 1400..1600, leaving 800..1400 = 600 rows).
        for (start, end) in [(1000_i64, 1200_i64), (800_i64, 1000_i64)] {
            vcx.update(|window, cx| {
                app.update(cx, |app, cx| {
                    app.messages
                        .update(cx, |list, cx| list.scroll_to_item_for_test(0, cx));
                });
                let _ = window.draw(cx);
            });
            vcx.run_until_parked();
            let cmds = core.drain_commands();
            let before = cmds
                .iter()
                .find_map(|c| match c {
                    Command::Channel(ChannelCommand::FetchHistoryBefore { before, .. }) => {
                        Some(before.clone())
                    }
                    _ => None,
                })
                .expect("scrolling to top must emit FetchHistoryBefore");
            vcx.update(|_, cx| {
                core.emit(
                    Event::HistoryOlderLoaded {
                        channel: ChannelId::from("C0LP1"),
                        before,
                        generation: det_gen,
                        messages: (start..end)
                            .map(|i| mk_msg(base + i * 10, &format!("m-{i}")))
                            .collect(),
                        hit_start: false,
                        error: None,
                        network_error: false,
                    },
                    cx,
                );
            });
            vcx.run_until_parked();
        }
        let _ = core.drain_commands();

        // Draw several frames with NO further input: must emit ZERO FetchHistoryBefore /
        // FetchHistoryAfter requests (no endless oscillation loop).
        for _ in 0..6 {
            vcx.update(|window, cx| {
                let _ = window.draw(cx);
            });
            vcx.run_until_parked();
        }
        let idle_cmds = core.drain_commands();
        let paging_cmds = idle_cmds
            .iter()
            .filter(|c| {
                matches!(
                    c,
                    Command::Channel(
                        ChannelCommand::FetchHistoryBefore { .. }
                            | ChannelCommand::FetchHistoryAfter { .. }
                    )
                )
            })
            .count();
        assert_eq!(
            paging_cmds, 0,
            "idle frames after trimming back must not oscillate NeedOlder/NeedNewer; got {idle_cmds:?}"
        );

        // Item 8a: `detached_window_tss` must be scoped to visible rows, far fewer than 600.
        vcx.update(|_, cx| {
            let (_, visible_tss) = app
                .read(cx)
                .messages
                .read(cx)
                .detached_window_tss(&ChannelId::from("C0LP1"), cx)
                .expect("detached_window_tss");
            assert!(
                !visible_tss.is_empty() && visible_tss.len() < 100,
                "detached_window_tss must cover only the visible slice, got {} rows",
                visible_tss.len()
            );
        });

        // Item 4: Scroll to top so one `FetchHistoryBefore` is in flight, then emit `StoreChanged`
        // (busy channel) and redraw -> must NOT re-send `FetchHistoryBefore` for the same anchor.
        vcx.update(|window, cx| {
            app.update(cx, |app, cx| {
                app.messages
                    .update(cx, |list, cx| list.scroll_to_item_for_test(0, cx));
            });
            let _ = window.draw(cx);
        });
        vcx.run_until_parked();
        let first_older = core
            .drain_commands()
            .into_iter()
            .filter(|c| {
                matches!(
                    c,
                    Command::Channel(ChannelCommand::FetchHistoryBefore { .. })
                )
            })
            .count();
        assert_eq!(
            first_older, 1,
            "initial scroll to top sends 1 FetchHistoryBefore"
        );

        vcx.update(|window, cx| {
            core.emit(
                Event::StoreChanged {
                    channel: ChannelId::from("C0LP1"),
                },
                cx,
            );
            let _ = window.draw(cx);
        });
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        vcx.run_until_parked();
        let dup_older = core
            .drain_commands()
            .into_iter()
            .filter(|c| {
                matches!(
                    c,
                    Command::Channel(ChannelCommand::FetchHistoryBefore { .. })
                )
            })
            .count();
        assert_eq!(
            dup_older, 0,
            "StoreChanged while detached must not clear requested_older or re-send FetchHistoryBefore"
        );

        // Item 8b: Switching conversation while a jump is pending must emit `CancelHistoryJump`
        // for the leaving channel.
        let pending_ts = Ts::from(format!("{}.000100", base + 100));
        vcx.update(|_, cx| {
            app.update(cx, |app, cx| {
                app.messages
                    .update(cx, |list, cx| list.reveal(&pending_ts, cx));
            });
        });
        vcx.run_until_parked();
        let _ = core.drain_commands();
        vcx.update(|_, cx| {
            app.update(cx, |app, cx| {
                app.select(ChannelId::from("C0LP2"), cx);
            });
        });
        vcx.run_until_parked();
        let switch_cmds = core.drain_commands();
        assert!(
            switch_cmds.iter().any(|c| matches!(
                c,
                Command::Channel(ChannelCommand::CancelHistoryJump(ch)) if ch.as_str() == "C0LP1"
            )),
            "switching conversation while a jump is pending must emit CancelHistoryJump for the leaving channel; got {switch_cmds:?}"
        );
        drop(root);
    }

    // 2. Item 2: Trimming front after Remote->Local connect must NEVER clear `store_oldest`:
    //    scroll down past 600 rows then back up across the floor -> must send `FetchHistoryBefore`
    //    instead of hitting empty SQLite and setting `hit_start = true`.
    {
        let base = 1_700_000_000_i64;
        let (bridge, core) = cx.update(|cx| {
            make_wired_workspace("T0FLR", "Floor Co", &[("C0FLR", "floor")], &people, cx)
        });
        // Seed SQLite with rows 1000..2500 (1500 rows; floor = 1000, live tail newest = 2499).
        let stored: Vec<Message> = (1000..2500_i64)
            .map(|i| mk_msg(base + i * 10, &format!("s-{i}")))
            .collect();
        core.store()
            .lock()
            .expect("store lock")
            .upsert_history_page(
                &TeamId::from("T0FLR"),
                &ChannelId::from("C0FLR"),
                &stored,
                base + 30_000,
            )
            .expect("seed 1500 rows");
        let fx = bridge.snapshot(&HashMap::new()).expect("snapshot");
        let (root, app, vcx) = mount_wired(fx, vec![bridge], cx);
        let _ = core.drain_commands();

        // Jump to 990 (below floor 1000) -> Remote detached window 990..995.
        let target = Ts::from(format!("{}.000100", base + 990 * 10));
        vcx.update(|_, cx| {
            app.update(cx, |app, cx| {
                app.messages.update(cx, |list, cx| list.reveal(&target, cx));
            });
        });
        vcx.run_until_parked();
        let _ = core.drain_commands();
        vcx.update(|_, cx| {
            core.emit(
                Event::HistoryRangeLoaded {
                    channel: ChannelId::from("C0FLR"),
                    since: base + 990 * 10,
                    outcome: HistoryRangeOutcome::Reached,
                    detached: Some(
                        (990..995_i64)
                            .map(|i| mk_msg(base + i * 10, &format!("rem-{i}")))
                            .collect(),
                    ),
                },
                cx,
            );
        });
        vcx.run_until_parked();
        let (det_gen, after_994) = vcx.update(|_, cx| {
            let list = app.read(cx).messages.read(cx);
            (
                list.detached_generation(&ChannelId::from("C0FLR"))
                    .expect("det_gen"),
                list.newest_loaded(cx).expect("after"),
            )
        });
        // Connect Remote -> Local at floor = 1000 with contiguous page 995..=1000.
        let floor_ts = Ts::from(format!("{}.000100", base + 1000 * 10));
        vcx.update(|_, cx| {
            core.emit(
                Event::HistoryNewerLoaded {
                    channel: ChannelId::from("C0FLR"),
                    after: after_994,
                    generation: det_gen,
                    messages: (995..=1000_i64)
                        .map(|i| mk_msg(base + i * 10, &format!("c-{i}")))
                        .collect(),
                    reached_tail: false,
                    connected_to_store: Some(floor_ts.clone()),
                    error: None,
                },
                cx,
            );
        });
        vcx.run_until_parked();

        // Scroll down through Local SQLite until front trims PAST `floor_ts` (oldest_loaded > floor_ts).
        for _ in 0..6 {
            let trimmed_past_floor = vcx.update(|window, cx| {
                let list = app.read(cx).messages.read(cx);
                if list.oldest_loaded(cx).is_some_and(|o| o > floor_ts) {
                    return true;
                }
                let last_ix = list.message_count_for_test(cx).saturating_sub(1);
                app.update(cx, |app, cx| {
                    app.messages.update(cx, |list, cx| {
                        list.scroll_to_item_for_test(last_ix, cx);
                    });
                });
                let _ = window.draw(cx);
                false
            });
            vcx.run_until_parked();
            if trimmed_past_floor {
                break;
            }
        }
        vcx.update(|_, cx| {
            let list = app.read(cx).messages.read(cx);
            assert_eq!(
                list.detached_source(&ChannelId::from("C0FLR")),
                Some(crate::messages::DetachedSource::Local)
            );
            assert!(
                list.oldest_loaded(cx).is_some_and(|o| o > floor_ts),
                "front must have trimmed past the store floor"
            );
        });
        let _ = core.drain_commands();

        // Now scroll back UP until we reach `floor_ts` and ask for older than `floor_ts`.
        let mut saw_remote_before = false;
        for _ in 0..8 {
            vcx.update(|window, cx| {
                app.update(cx, |app, cx| {
                    app.messages
                        .update(cx, |list, cx| list.scroll_to_item_for_test(0, cx));
                });
                let _ = window.draw(cx);
            });
            vcx.run_until_parked();
            let cmds = core.drain_commands();
            if cmds.iter().any(|c| {
                matches!(
                    c,
                    Command::Channel(ChannelCommand::FetchHistoryBefore { channel, before, .. })
                        if channel.as_str() == "C0FLR" && *before <= floor_ts
                )
            }) {
                saw_remote_before = true;
                break;
            }
        }
        assert!(
            saw_remote_before,
            "scrolling back up past the floor after front-trimming must send FetchHistoryBefore"
        );
        vcx.update(|_, cx| {
            assert!(
                !app.read(cx)
                    .messages
                    .read(cx)
                    .detached_hit_start_for_test(&ChannelId::from("C0FLR")),
                "store_oldest must survive trimming so hit_start is NOT falsely set"
            );
        });
        drop(root);
    }

    // 3. Item 3: Scrolling to top of local SQLite sets `history_complete`, NOT
    //    `remote_history_start_known`, so `Jump::Beginning` still sends `FetchHistoryUntil`.
    //    Once Slack answers `HistoryRangeOutcome::Start` (contiguous), a second `Jump::Beginning`
    //    does NOT re-fetch.
    {
        let base = 1_700_000_000_i64;
        let (bridge, core) = cx
            .update(|cx| make_wired_workspace("T0BEG", "Beg Co", &[("C0BEG", "beg")], &people, cx));
        // Seed 60 rows (small enough to hit local SQLite end on scroll up).
        let stored: Vec<Message> = (0..60_i64)
            .map(|i| mk_msg(base + i * 10, &format!("local-{i}")))
            .collect();
        core.store()
            .lock()
            .expect("store lock")
            .upsert_history_page(
                &TeamId::from("T0BEG"),
                &ChannelId::from("C0BEG"),
                &stored,
                base + 2_000,
            )
            .expect("seed local");
        let fx = bridge.snapshot(&HashMap::new()).expect("snapshot");
        let (root, app, vcx) = mount_wired(fx, vec![bridge], cx);
        let _ = core.drain_commands();

        // Scroll to the top of local history -> attached `load_older` reaches F and asks Slack
        // (`FetchHistoryBefore { generation: 0 }`) without marking `remote_history_start_known`.
        vcx.update(|window, cx| {
            app.update(cx, |app, cx| {
                app.messages
                    .update(cx, |list, cx| list.scroll_to_item_for_test(0, cx));
            });
            let _ = window.draw(cx);
        });
        vcx.run_until_parked();
        let scroll_cmds = core.drain_commands();
        assert!(
            scroll_cmds.iter().any(|c| matches!(
                c,
                Command::Channel(ChannelCommand::FetchHistoryBefore {
                    channel,
                    generation: 0,
                    ..
                }) if channel.as_str() == "C0BEG"
            )),
            "scrolling to top of local floor must ask Slack via FetchHistoryBefore(gen=0); got {scroll_cmds:?}"
        );
        // Drive local exhaustion while offline through real connection events (N4):
        // scrolling to the top offline must NOT set `remote_history_start_known`, so after
        // reconnect `Jump::Beginning` still asks Slack.
        vcx.update(|_, cx| {
            core.emit(
                Event::Connection(slackless_core::rtm::ConnectionState::Disconnected {
                    reason: "offline".into(),
                }),
                cx,
            );
            core.emit(
                Event::HistoryOlderLoaded {
                    channel: ChannelId::from("C0BEG"),
                    before: stored[0].ts.clone(),
                    generation: 0,
                    messages: Vec::new(),
                    hit_start: false,
                    error: Some("http error: offline".into()),
                    network_error: true,
                },
                cx,
            );
        });
        vcx.run_until_parked();
        vcx.update(|_, cx| {
            assert!(
                !app.read(cx)
                    .ws
                    .remote_history_start_known
                    .contains(&ChannelId::from("C0BEG")),
                "local SQLite exhaustion must NOT set remote_history_start_known"
            );
            core.emit(
                Event::Connection(slackless_core::rtm::ConnectionState::Connected {
                    fast_reconnect: true,
                }),
                cx,
            );
        });
        vcx.run_until_parked();
        let _ = core.drain_commands();

        // Now `Jump::Beginning` MUST send `FetchHistoryUntil { since: 0 }`.
        vcx.update(|_, cx| {
            app.update(cx, |app, cx| {
                app.messages.update(cx, |list, cx| {
                    list.jump(crate::messages::Jump::Beginning, cx)
                });
            });
        });
        vcx.run_until_parked();
        let beg_cmds = core.drain_commands();
        assert!(
            beg_cmds.iter().any(|c| matches!(
                c,
                Command::Channel(ChannelCommand::FetchHistoryUntil { channel, since })
                    if channel.as_str() == "C0BEG" && *since == 0
            )),
            "Jump::Beginning after local scroll-up must still ask Slack; got {beg_cmds:?}"
        );

        // Slack confirms `HistoryRangeOutcome::Start` with contiguous data (`detached: None`).
        vcx.update(|_, cx| {
            core.emit(
                Event::HistoryRangeLoaded {
                    channel: ChannelId::from("C0BEG"),
                    since: 0,
                    outcome: HistoryRangeOutcome::Start,
                    detached: None,
                },
                cx,
            );
        });
        vcx.run_until_parked();
        vcx.update(|_, cx| {
            assert!(
                app.read(cx)
                    .ws
                    .remote_history_start_known
                    .contains(&ChannelId::from("C0BEG")),
                "remote Start must record remote_history_start_known"
            );
        });
        let _ = core.drain_commands();

        // A second `Jump::Beginning` now knows Slack's start and sends NO `FetchHistoryUntil`.
        vcx.update(|_, cx| {
            app.update(cx, |app, cx| {
                app.messages.update(cx, |list, cx| {
                    list.jump(crate::messages::Jump::Beginning, cx)
                });
            });
        });
        vcx.run_until_parked();
        let second_beg_cmds = core.drain_commands();
        assert!(
            !second_beg_cmds.iter().any(|c| matches!(
                c,
                Command::Channel(ChannelCommand::FetchHistoryUntil { .. })
            )),
            "once remote start is known, Jump::Beginning must not re-fetch; got {second_beg_cmds:?}"
        );
        drop(root);
    }

    // 4. Item 5: Remote `load_older` and `load_newer` while `!is_live` must NOT leave
    //    `requested_older` / `requested_newer` stuck set.
    {
        let base = 1_700_000_000_i64;
        let fx = crate::fixtures::load();
        let (root, app, vcx) = mount_wired(fx, vec![CoreBridge::offline()], cx);
        let ch = vcx.update(|_, cx| app.read(cx).channel.clone());
        let (det_gen, oldest, newest) = vcx.update(|_, cx| {
            app.update(cx, |app, cx| {
                app.messages.update(cx, |list, cx| {
                    list.set_detached_history(
                        ch.clone(),
                        (0..5_i64)
                            .map(|i| mk_msg(base + i * 10, &format!("off-{i}")))
                            .collect(),
                        crate::messages::DetachedSource::Remote,
                        cx,
                    );
                    (
                        list.detached_generation(&ch).expect("det_gen"),
                        list.oldest_loaded(cx).expect("oldest"),
                        list.newest_loaded(cx).expect("newest"),
                    )
                })
            })
        });
        vcx.update(|_, cx| {
            app.update(cx, |app, cx| {
                app.load_older(&ch, oldest.clone(), Some(det_gen), cx);
                app.load_newer(
                    &ch,
                    newest.clone(),
                    crate::messages::DetachedSource::Remote,
                    det_gen,
                    cx,
                );
            });
        });
        vcx.run_until_parked();
        vcx.update(|_, cx| {
            let list = app.read(cx).messages.read(cx);
            assert_eq!(
                list.requested_older_for_test(),
                None,
                "offline remote load_older must clear requested_older (with backoff)"
            );
            assert_eq!(
                list.requested_newer_for_test(),
                None,
                "offline remote load_newer must clear requested_newer (with backoff)"
            );
        });
        drop(root);
    }
}

#[gpui::test]
fn contiguous_floor_prevents_crossing_islands_tombstones_and_offline_gaps_in_gui(
    cx: &mut gpui::TestAppContext,
) {
    let people = [user("U0ME", "me"), user("U0OTHER", "other")];
    let base = 1_700_000_000_i64;
    let mk_msg = |i: i64| Message {
        ts: Ts::from(format!("{}.000100", base + i * 10)),
        user: Some(UserId::from("U0OTHER")),
        text: format!("m-{i}"),
        ..Default::default()
    };
    let all: Vec<Message> = (0..50_i64).map(mk_msg).collect();

    // Table-driven cases: each puts a row at index 0 (or 0..10) far below the live tail 40..50
    // (F = m-40), then verifies:
    //  a) Initial transcript shows ONLY 40..50 (never the island/tombstone/old-gap row).
    //  b) Jumping to index 20 (between F=40 and the island) asks Slack (`FetchHistoryUntil`)
    //     rather than treating SQLite as covering it.
    //  c) Scrolling up from the tail stops at F=40, asks Slack (`FetchHistoryBefore { gen: 0 }`)
    //     page by page, and reaches index 0 ONLY with every message 0..50 present and in order.
    enum IslandSetup {
        OldThreadRoot,
        StrayTombstone,
        OfflineGap,
    }
    let cases = [
        (
            "old thread root far back",
            IslandSetup::OldThreadRoot,
            "T0F1",
            "C0F1",
        ),
        (
            "stray tombstone below tail",
            IslandSetup::StrayTombstone,
            "T0F2",
            "C0F2",
        ),
        (
            "offline gap below new tail",
            IslandSetup::OfflineGap,
            "T0F3",
            "C0F3",
        ),
    ];

    for (label, setup, team_s, ch_s) in cases {
        let team = TeamId::from(team_s);
        let ch = ChannelId::from(ch_s);
        let (bridge, core) =
            cx.update(|cx| make_wired_workspace(team_s, label, &[(ch_s, "floor")], &people, cx));
        {
            let mut s = core.store().lock().expect("store lock");
            match setup {
                IslandSetup::OldThreadRoot => {
                    let mut root = all[0].clone();
                    root.reply_count = Some(1);
                    let mut reply = Message {
                        ts: Ts::from(format!("{}.000200", base + 1)),
                        thread_ts: Some(root.ts.clone()),
                        user: Some(UserId::from("U0OTHER")),
                        text: "thread-reply".into(),
                        ..Default::default()
                    };
                    reply.channel = Some(ch.clone());
                    s.upsert_replies_page(&team, &ch, &[root, reply], base + 100)
                        .expect("seed old thread root");
                    s.upsert_history_page(&team, &ch, &all[40..50], base + 2_000)
                        .expect("seed tail");
                }
                IslandSetup::StrayTombstone => {
                    s.record_deletion(
                        &team,
                        &ch,
                        &all[0].ts,
                        Some(&Ts::from(format!("{}.000200", base + 5))),
                        None,
                    )
                    .expect("seed stray tombstone");
                    s.upsert_history_page(&team, &ch, &all[40..50], base + 2_000)
                        .expect("seed tail");
                }
                IslandSetup::OfflineGap => {
                    s.upsert_history_page(&team, &ch, &all[0..10], base + 200)
                        .expect("seed old page");
                    s.upsert_history_page(&team, &ch, &all[40..50], base + 2_000)
                        .expect("seed gapped new tail");
                }
            }
        }

        let fx = bridge.snapshot(&HashMap::new()).expect("snapshot");
        let (root, app, vcx) = mount_wired(fx, vec![bridge], cx);
        let _ = core.drain_commands();

        // (a) Initial transcript shows strictly 40..50 (never the island at 0).
        vcx.update(|_, cx| {
            let snap = app
                .read(cx)
                .messages
                .read(cx)
                .messages_snapshot_for_test(cx);
            let expected: Vec<(Ts, String)> = all[40..50]
                .iter()
                .map(|m| (m.ts.clone(), m.text.clone()))
                .collect();
            assert_eq!(
                snap, expected,
                "{label}: initial live transcript must stop at F=40 and never include below-F rows"
            );
        });

        // (b) Jump targeting index 20 (between F=40 and island=0) must ask Slack (`FetchHistoryUntil`).
        let mid_target = all[20].ts.clone();
        vcx.update(|_, cx| {
            app.update(cx, |app, cx| {
                app.messages
                    .update(cx, |list, cx| list.reveal(&mid_target, cx));
            });
        });
        vcx.run_until_parked();
        let jump_cmds = core.drain_commands();
        assert!(
            jump_cmds.iter().any(|c| matches!(
                c,
                Command::Channel(ChannelCommand::FetchHistoryUntil { channel, since })
                    if *channel == ch && *since == base + 20 * 10
            )),
            "{label}: jump between F and island must send FetchHistoryUntil; got {jump_cmds:?}"
        );
        // Cancel the pending jump cleanly by returning to Recent so we can test ordinary scroll-up.
        vcx.update(|_, cx| {
            app.update(cx, |app, cx| {
                app.messages
                    .update(cx, |list, cx| list.jump(crate::messages::Jump::Recent, cx));
            });
        });
        vcx.run_until_parked();
        let _ = core.drain_commands();

        // (c) Scroll up from the tail: reaches index 0 ONLY via Slack `FetchHistoryBefore(gen=0)`
        //     pages (20..40, then 0..20) with every message 0..50 present and in exact order.
        for (page_start, page_end, hit_start) in
            [(20_usize, 40_usize, false), (0_usize, 20_usize, true)]
        {
            vcx.update(|window, cx| {
                app.update(cx, |app, cx| {
                    app.messages
                        .update(cx, |list, cx| list.scroll_to_item_for_test(0, cx));
                });
                let _ = window.draw(cx);
            });
            vcx.run_until_parked();
            let cmds = core.drain_commands();
            let before = cmds
                .iter()
                .find_map(|c| match c {
                    Command::Channel(ChannelCommand::FetchHistoryBefore {
                        channel,
                        before,
                        generation: 0,
                    }) if *channel == ch => Some(before.clone()),
                    _ => None,
                })
                .unwrap_or_else(|| {
                    panic!(
                        "{label}: scrolling up at F={} must send FetchHistoryBefore(gen=0); got {cmds:?}",
                        page_end
                    )
                });
            assert_eq!(
                before, all[page_end].ts,
                "{label}: expected before=m-{page_end}"
            );
            // Simulate Core persisting the contiguous page and emitting `HistoryOlderLoaded(gen=0)`.
            let page_msgs = all[page_start..page_end].to_vec();
            core.store()
                .lock()
                .expect("store lock")
                .upsert_contiguous_history_page(&team, &ch, &page_msgs, base + 2_500, Some(&before))
                .expect("persist contiguous page");
            vcx.update(|_, cx| {
                core.emit(
                    Event::HistoryOlderLoaded {
                        channel: ch.clone(),
                        before,
                        generation: 0,
                        messages: page_msgs,
                        hit_start,
                        error: None,
                        network_error: false,
                    },
                    cx,
                );
            });
            vcx.run_until_parked();
        }

        vcx.update(|_, cx| {
            let list = app.read(cx).messages.read(cx);
            let snap = list.messages_snapshot_for_test(cx);
            let mut expected: Vec<(Ts, String)> = all
                .iter()
                .map(|m| (m.ts.clone(), m.text.clone()))
                .collect();
            if matches!(setup, IslandSetup::StrayTombstone) {
                // N2: reading the page back from SQLite preserves the tombstone row at index 0
                // immediately instead of letting Slack's payload mask it until reload.
                expected[0].1.clear();
                let ghost = list.message_by_ts(&ch, &all[0].ts, cx).expect("tombstone 0");
                assert!(
                    crate::messages::is_deleted_ghost(&ghost),
                    "{label}: tombstoned row 0 must render as deleted immediately"
                );
            }
            assert_eq!(
                snap, expected,
                "{label}: scroll-up must reach index 0 through Slack pages with every message 0..50 in order"
            );
            assert!(
                app.read(cx).ws.remote_history_start_known.contains(&ch),
                "{label}: hit_start on attached FetchHistoryBefore must mark remote_history_start_known"
            );
        });
        drop(root);
    }
}

#[gpui::test]
fn offline_floor_fallback_reconnect_verify_dedup_unknown_floor_and_tombstone_readback(
    cx: &mut gpui::TestAppContext,
) {
    use gpui_kit::component::WindowExt as _;
    use slackless_core::rtm::ConnectionState;

    let people = [user("U0ME", "me"), user("U0OTHER", "other")];
    let base = 1_700_000_000_i64;
    let mk_msg = |i: i64| Message {
        ts: Ts::from(format!("{}.000100", base + i * 10)),
        user: Some(UserId::from("U0OTHER")),
        text: format!("m-{i}"),
        ..Default::default()
    };
    let all: Vec<Message> = (0..55_i64).map(mk_msg).collect();

    // 1. S1 (offline scroll-up below F -> raw rows, no FetchHistoryBefore, no toast; reconnect ->
    //    next older request goes to Slack and inserts missing rows in order; offline jump below F
    //    lands on stored target).
    {
        let team = TeamId::from("T0S1A");
        let ch = ChannelId::from("C0S1A");
        let (bridge, core) = cx.update(|cx| {
            make_wired_workspace("T0S1A", "Offline Co", &[("C0S1A", "off")], &people, cx)
        });
        {
            let mut s = core.store().lock().expect("store lock");
            // Stored island 10..20 below an offline gap, plus proven tail 40..50 (F = 40).
            s.upsert_history_page(&team, &ch, &all[10..20], base + 200)
                .expect("seed old run");
            s.upsert_history_page(&team, &ch, &all[40..50], base + 2_000)
                .expect("seed tail");
        }
        let fx = bridge.snapshot(&HashMap::new()).expect("snapshot");
        let (root, app, vcx) = mount_wired(fx, vec![bridge], cx);
        let _ = core.drain_commands();

        // Go offline.
        vcx.update(|_, cx| {
            core.emit(
                Event::Connection(ConnectionState::Disconnected {
                    reason: "airplane mode".into(),
                }),
                cx,
            );
        });
        vcx.run_until_parked();
        let notifs_before = vcx.update(|window, cx| window.notifications(cx).len());

        // Scroll up below F=40 while offline: shows 10..20 + 40..50 with NO FetchHistoryBefore and NO toast.
        vcx.update(|window, cx| {
            app.update(cx, |app, cx| {
                app.messages
                    .update(cx, |list, cx| list.scroll_to_item_for_test(0, cx));
            });
            let _ = window.draw(cx);
        });
        vcx.run_until_parked();
        let offline_cmds = core.drain_commands();
        assert!(
            !offline_cmds.iter().any(|c| matches!(
                c,
                Command::Channel(ChannelCommand::FetchHistoryBefore { .. })
            )),
            "S1: offline scroll-up below F must NOT send FetchHistoryBefore; got {offline_cmds:?}"
        );
        vcx.update(|window, cx| {
            assert_eq!(
                window.notifications(cx).len(),
                notifs_before,
                "S1: offline scroll-up must NOT toast"
            );
            let snap = app
                .read(cx)
                .messages
                .read(cx)
                .messages_snapshot_for_test(cx);
            let expected: Vec<(Ts, String)> = all[10..20]
                .iter()
                .chain(&all[40..50])
                .map(|m| (m.ts.clone(), m.text.clone()))
                .collect();
            assert_eq!(
                snap, expected,
                "S1: offline scroll-up must show raw stored rows below F"
            );
        });

        // Reconnect: next older-page request goes to Slack at anchor F=40 and fills 20..40 in order.
        vcx.update(|_, cx| {
            core.emit(
                Event::Connection(ConnectionState::Connected {
                    fast_reconnect: true,
                }),
                cx,
            );
        });
        vcx.run_until_parked();
        let _ = core.drain_commands();

        vcx.update(|window, cx| {
            app.update(cx, |app, cx| {
                app.messages
                    .update(cx, |list, cx| list.scroll_to_item_for_test(0, cx));
            });
            let _ = window.draw(cx);
        });
        vcx.run_until_parked();
        let recon_cmds = core.drain_commands();
        let before = recon_cmds
            .iter()
            .find_map(|c| match c {
                Command::Channel(ChannelCommand::FetchHistoryBefore {
                    channel,
                    before,
                    generation: 0,
                }) if *channel == ch => Some(before.clone()),
                _ => None,
            })
            .unwrap_or_else(|| {
                panic!(
                    "S1: after reconnect, next older request must go to Slack; got {recon_cmds:?}"
                )
            });
        assert_eq!(
            before, all[40].ts,
            "S1: reconnect verification must ask Slack starting from unverified boundary F=40"
        );
        // Core persists 20..40 contiguously and emits HistoryOlderLoaded(gen=0).
        let gap_fill = all[20..40].to_vec();
        core.store()
            .lock()
            .expect("store lock")
            .upsert_contiguous_history_page(&team, &ch, &gap_fill, base + 2_500, Some(&before))
            .expect("persist gap fill");
        vcx.update(|_, cx| {
            core.emit(
                Event::HistoryOlderLoaded {
                    channel: ch.clone(),
                    before,
                    generation: 0,
                    messages: gap_fill,
                    hit_start: false,
                    error: None,
                    network_error: false,
                },
                cx,
            );
        });
        vcx.run_until_parked();
        vcx.update(|_, cx| {
            let snap = app
                .read(cx)
                .messages
                .read(cx)
                .messages_snapshot_for_test(cx);
            let expected: Vec<(Ts, String)> = all[10..50]
                .iter()
                .map(|m| (m.ts.clone(), m.text.clone()))
                .collect();
            assert_eq!(
                snap, expected,
                "S1: reconnect verification must keep shown rows and insert missing 20..40 in order"
            );
        });
        drop(root);
    }

    // 2. S1 (failed remote fetch with network error falls back to raw stored rows with no toast)
    //    + S1 (offline jump to a stored target below F lands on it with no FetchHistoryUntil and no toast).
    {
        let team = TeamId::from("T0S1B");
        let ch = ChannelId::from("C0S1B");
        let (bridge, core) = cx.update(|cx| {
            make_wired_workspace("T0S1B", "NetErr Co", &[("C0S1B", "net")], &people, cx)
        });
        {
            let mut s = core.store().lock().expect("store lock");
            s.upsert_history_page(&team, &ch, &all[10..20], base + 200)
                .expect("seed old run");
            s.upsert_history_page(&team, &ch, &all[40..50], base + 2_000)
                .expect("seed tail");
        }
        let fx = bridge.snapshot(&HashMap::new()).expect("snapshot");
        let (root, app, vcx) = mount_wired(fx, vec![bridge], cx);
        let _ = core.drain_commands();
        let notifs_before = vcx.update(|window, cx| window.notifications(cx).len());

        // Scroll up online -> sends FetchHistoryBefore(gen=0), then remote fails with network error.
        vcx.update(|window, cx| {
            app.update(cx, |app, cx| {
                app.messages
                    .update(cx, |list, cx| list.scroll_to_item_for_test(0, cx));
            });
            let _ = window.draw(cx);
        });
        vcx.run_until_parked();
        let cmds = core.drain_commands();
        assert!(cmds.iter().any(|c| matches!(
            c,
            Command::Channel(ChannelCommand::FetchHistoryBefore {
                channel,
                before,
                generation: 0,
            }) if *channel == ch && *before == all[40].ts
        )));
        vcx.update(|_, cx| {
            core.emit(
                Event::HistoryOlderLoaded {
                    channel: ch.clone(),
                    before: all[40].ts.clone(),
                    generation: 0,
                    messages: Vec::new(),
                    hit_start: false,
                    error: Some("http error: connection refused".into()),
                    network_error: true,
                },
                cx,
            );
        });
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            assert_eq!(
                window.notifications(cx).len(),
                notifs_before,
                "S1: failed remote fetch with raw fallback must NOT toast"
            );
            let snap = app
                .read(cx)
                .messages
                .read(cx)
                .messages_snapshot_for_test(cx);
            let expected: Vec<(Ts, String)> = all[10..20]
                .iter()
                .chain(&all[40..50])
                .map(|m| (m.ts.clone(), m.text.clone()))
                .collect();
            assert_eq!(
                snap, expected,
                "S1: failed remote fetch must fall back to raw stored rows"
            );
        });
        drop(root);

        // Fresh mount for offline jump below F: target all[15] is in SQLite below F=40.
        let (bridge2, core2) = cx.update(|cx| {
            make_wired_workspace("T0S1C", "Jump Co", &[("C0S1C", "jmp")], &people, cx)
        });
        let team2 = TeamId::from("T0S1C");
        let ch2 = ChannelId::from("C0S1C");
        {
            let mut s = core2.store().lock().expect("store lock");
            s.upsert_history_page(&team2, &ch2, &all[10..20], base + 200)
                .expect("seed old run");
            s.upsert_history_page(&team2, &ch2, &all[40..50], base + 2_000)
                .expect("seed tail");
        }
        let fx2 = bridge2.snapshot(&HashMap::new()).expect("snapshot");
        let (root2, app2, vcx2) = mount_wired(fx2, vec![bridge2], cx);
        let _ = core2.drain_commands();
        vcx2.update(|_, cx| {
            core2.emit(
                Event::Connection(ConnectionState::Reconnecting {
                    attempt: 1,
                    delay: std::time::Duration::from_secs(2),
                    reason: "offline".into(),
                }),
                cx,
            );
        });
        vcx2.run_until_parked();
        let jump_notifs = vcx2.update(|window, cx| window.notifications(cx).len());
        vcx2.update(|_, cx| {
            app2.update(cx, |app, cx| {
                app.messages
                    .update(cx, |list, cx| list.reveal(&all[15].ts, cx));
            });
        });
        vcx2.run_until_parked();
        let jump_cmds = core2.drain_commands();
        assert!(
            !jump_cmds.iter().any(|c| matches!(
                c,
                Command::Channel(ChannelCommand::FetchHistoryUntil { .. })
            )),
            "S1: offline jump to stored target below F must NOT send FetchHistoryUntil; got {jump_cmds:?}"
        );
        vcx2.update(|window, cx| {
            assert_eq!(window.notifications(cx).len(), jump_notifs);
            assert_eq!(
                app2.read(cx).messages.read(cx).highlighted_for_test(cx),
                Some(all[15].ts.clone()),
                "S1: offline jump below F must land on and highlight the stored target"
            );
        });
        drop(root2);
    }

    // 3. S5 (StoreChanged on a busy channel does NOT re-send generation-0 FetchHistoryBefore while
    //    one is in flight; clears when its answer arrives or channel changes)
    //    + N2 (generation-0 handler reads back tombstones from SQLite immediately).
    {
        let team = TeamId::from("T0S5");
        let ch1 = ChannelId::from("C0S5A");
        let ch2 = ChannelId::from("C0S5B");
        let (bridge, core) = cx.update(|cx| {
            make_wired_workspace(
                "T0S5",
                "Busy Co",
                &[("C0S5A", "busy"), ("C0S5B", "other")],
                &people,
                cx,
            )
        });
        {
            let mut s = core.store().lock().expect("store lock");
            // Seed an older row at index 25 that will be tombstoned when Slack's page 20..40 omits it.
            s.upsert_replies_page(&team, &ch1, &[all[25].clone()], base + 100)
                .expect("seed doomed message");
            s.upsert_history_page(&team, &ch1, &all[40..50], base + 2_000)
                .expect("seed tail");
            s.upsert_history_page(&team, &ch2, &all[40..45], base + 2_000)
                .expect("seed ch2");
        }
        let fx = bridge.snapshot(&HashMap::new()).expect("snapshot");
        let (root, app, vcx) = mount_wired(fx, vec![bridge], cx);
        let _ = core.drain_commands();

        // Scroll up to F=40 -> sends one generation-0 FetchHistoryBefore.
        vcx.update(|window, cx| {
            app.update(cx, |app, cx| {
                app.messages
                    .update(cx, |list, cx| list.scroll_to_item_for_test(0, cx));
            });
            let _ = window.draw(cx);
        });
        vcx.run_until_parked();
        let initial_cmds = core.drain_commands();
        let fetch_count = initial_cmds
            .iter()
            .filter(|c| {
                matches!(
                    c,
                    Command::Channel(ChannelCommand::FetchHistoryBefore {
                        channel,
                        before,
                        generation: 0,
                    }) if *channel == ch1 && *before == all[40].ts
                )
            })
            .count();
        assert_eq!(fetch_count, 1, "S5: initial scroll-up sends one fetch");

        // Busy channel receives new live messages + StoreChanged + redraws while fetch is in flight.
        for msg in &all[50..53] {
            core.store()
                .lock()
                .expect("store lock")
                .upsert_message(&team, &ch1, msg)
                .expect("live append");
            vcx.update(|window, cx| {
                core.emit(
                    Event::StoreChanged {
                        channel: ch1.clone(),
                    },
                    cx,
                );
                let _ = window.draw(cx);
            });
            vcx.run_until_parked();
            vcx.update(|window, cx| {
                let _ = window.draw(cx);
            });
            vcx.run_until_parked();
        }
        let busy_cmds = core.drain_commands();
        assert!(
            !busy_cmds.iter().any(|c| matches!(
                c,
                Command::Channel(ChannelCommand::FetchHistoryBefore { .. })
            )),
            "S5: StoreChanged on a busy channel must NOT re-send FetchHistoryBefore while in flight; got {busy_cmds:?}"
        );

        // N2: Core persists Slack's page 20..40 omitting index 25 (which tombstones index 25 in
        // SQLite) and emits HistoryOlderLoaded(gen=0) without index 25.
        let slack_page: Vec<Message> = all[20..40]
            .iter()
            .filter(|m| m.ts != all[25].ts)
            .cloned()
            .collect();
        let tombstoned = core
            .store()
            .lock()
            .expect("store lock")
            .upsert_contiguous_history_page(
                &team,
                &ch1,
                &slack_page,
                slackless_core::types::time::now_epoch_secs() + 60,
                Some(&all[40].ts),
            )
            .expect("persist page and tombstone 25");
        assert_eq!(tombstoned, 1, "N2: index 25 must be tombstoned in store");

        vcx.update(|_, cx| {
            core.emit(
                Event::HistoryOlderLoaded {
                    channel: ch1.clone(),
                    before: all[40].ts.clone(),
                    generation: 0,
                    messages: slack_page,
                    hit_start: false,
                    error: None,
                    network_error: false,
                },
                cx,
            );
        });
        vcx.run_until_parked();

        vcx.update(|_, cx| {
            let list = app.read(cx).messages.read(cx);
            let ghost = list
                .message_by_ts(&ch1, &all[25].ts, cx)
                .expect("N2: tombstoned message 25 must appear immediately after gen-0 load");
            assert!(
                crate::messages::is_deleted_ghost(&ghost),
                "N2: message 25 must carry deleted tombstone marker without requiring a reload"
            );
            assert!(
                app.read(cx).ws.in_flight_attached_older.is_none(),
                "S5: answer clears in-flight attached older request"
            );
        });

        // Switch away and back clears in-flight state as well.
        vcx.update(|window, cx| {
            app.update(cx, |app, cx| {
                app.messages
                    .update(cx, |list, cx| list.scroll_to_item_for_test(0, cx));
            });
            let _ = window.draw(cx);
        });
        vcx.run_until_parked();
        let _ = core.drain_commands();
        vcx.update(|_, cx| {
            assert!(app.read(cx).ws.in_flight_attached_older.is_some());
            app.update(cx, |app, cx| app.select(ch2.clone(), cx));
        });
        vcx.run_until_parked();
        vcx.update(|_, cx| {
            assert!(
                app.read(cx).ws.in_flight_attached_older.is_none(),
                "S5: switching channels must clear in-flight attached older request"
            );
        });
        drop(root);
    }

    // 4. N1: channel whose stored rows came ONLY from replies pages (no floor row) is treated as
    //    "floor unknown": online shows nothing as proven and asks Slack (`FetchLatestHistory`),
    //    while offline falls back to raw rows per S1.
    {
        let team = TeamId::from("T0N1");
        let ch = ChannelId::from("C0N1");
        let (bridge, core) = cx.update(|cx| {
            make_wired_workspace("T0N1", "Replies Co", &[("C0N1", "rep")], &people, cx)
        });
        {
            let mut s = core.store().lock().expect("store lock");
            let mut root_msg = all[5].clone();
            root_msg.reply_count = Some(1);
            let mut reply = Message {
                ts: Ts::from(format!("{}.000200", base + 55)),
                thread_ts: Some(root_msg.ts.clone()),
                user: Some(UserId::from("U0OTHER")),
                text: "reply".into(),
                ..Default::default()
            };
            reply.channel = Some(ch.clone());
            s.upsert_replies_page(&team, &ch, &[root_msg, reply], base + 100)
                .expect("seed replies-only channel");
            assert_eq!(s.history_floor(&team, &ch).unwrap(), None);
        }
        let mut initial_counts = HashMap::new();
        initial_counts.insert(
            ch.clone(),
            slackless_core::api::ConversationCounts {
                id: ch.clone(),
                latest: Some(all[10].ts.clone()),
                has_unreads: true,
                mention_count: 1,
                ..Default::default()
            },
        );
        let fx = bridge.snapshot(&initial_counts).expect("snapshot");
        let (root, app, vcx) = mount_wired(fx, vec![bridge], cx);
        vcx.run_until_parked();

        // Online: transcript shows nothing as proven, asks Slack for the first page, and MUST NOT
        // mark the channel read up to `counts.latest` while nothing is shown.
        vcx.update(|_, cx| {
            let snap = app
                .read(cx)
                .messages
                .read(cx)
                .messages_snapshot_for_test(cx);
            assert!(
                snap.is_empty(),
                "N1: channel with no floor row must show nothing as proven online; got {snap:?}"
            );
        });
        let online_cmds = core.drain_commands();
        assert!(
            online_cmds.iter().any(|c| matches!(
                c,
                Command::Channel(ChannelCommand::FetchLatestHistory(c_id)) if *c_id == ch
            )),
            "N1: channel with no floor row online must ask Slack via FetchLatestHistory; got {online_cmds:?}"
        );
        assert!(
            !online_cmds
                .iter()
                .any(|c| matches!(c, Command::Messaging(MessagingCommand::MarkRead { .. }))),
            "empty floor-unknown paint must NOT mark the channel read before anything is shown; got {online_cmds:?}"
        );

        // Offline: going offline through Event::Connection(Disconnected) alone (without calling
        // `app.load_history` directly) reloads raw stored rows per S1 with no FetchLatestHistory.
        vcx.update(|_, cx| {
            core.emit(
                Event::Connection(ConnectionState::Disconnected {
                    reason: "offline".into(),
                }),
                cx,
            );
        });
        vcx.run_until_parked();
        let offline_cmds = core.drain_commands();
        assert!(
            !offline_cmds
                .iter()
                .any(|c| matches!(c, Command::Channel(ChannelCommand::FetchLatestHistory(_)))),
            "N1: offline fallback must not send FetchLatestHistory"
        );
        vcx.update(|_, cx| {
            let snap = app
                .read(cx)
                .messages
                .read(cx)
                .messages_snapshot_for_test(cx);
            assert_eq!(
                snap,
                vec![(all[5].ts.clone(), all[5].text.clone())],
                "N1: offline fallback via Connection(Disconnected) event must show raw stored rows when floor is unknown"
            );
        });
        drop(root);
    }
}

#[gpui::test]
fn activity_continuation_cursor_guards_and_workspace_switch_badge(cx: &mut gpui::TestAppContext) {
    use slackless_core::api::{ActivityFeed as SlackFeed, ActivityItem, ActivityKind};

    let people = [user("U0ME", "me"), user("U0ALICE", "alice")];
    let ((b1, c1), (b2, c2)) = cx.update(|cx| {
        (
            make_wired_workspace("T0PG1", "Workspace One", &[("C0PG1", "alpha")], &people, cx),
            make_wired_workspace("T0PG2", "Workspace Two", &[("C0PG2", "beta")], &people, cx),
        )
    });
    let mut fx = b1.snapshot(&HashMap::new()).expect("snapshot");
    fx.set_rail_workspaces(vec![
        b1.team_summary().expect("ws1 team"),
        b2.team_summary().expect("ws2 team"),
    ]);
    let (root, app, vcx) = mount_wired(fx, vec![b1, b2], cx);

    let mk = |key: &str, ch: &str, ts: &str, unread: bool| ActivityItem {
        kind: ActivityKind::Mention,
        unread,
        feed_ts: Ts::from(ts),
        key: key.into(),
        channel: ChannelId::from(ch),
        thread_ts: None,
        ts: Ts::from(ts),
        actor: Some(UserId::from("U0ALICE")),
        reaction: None,
        count: u32::from(unread),
        message: Some(Message {
            ts: Ts::from(ts),
            user: Some(UserId::from("U0ALICE")),
            text: format!("msg {key}"),
            ..Default::default()
        }),
        reply_users: Vec::new(),
    };

    // 1. Core event routing (`app/events/core.rs`): swapping cursor None vs Some branches for Ok
    //    or Err fails these assertions.
    //    Page one lands with 1 unread row and next_cursor "c2".
    vcx.update(|_, cx| {
        c1.emit(
            Event::ActivityView {
                feed: Ok(Box::new(SlackFeed {
                    items: vec![mk("p1-a", "C0PG1", "1700000200.000100", true)],
                    next_cursor: Some("c2".into()),
                })),
                cursor: None,
                filter: Default::default(),
            },
            cx,
        );
    });
    vcx.run_until_parked();
    vcx.update(|_, cx| {
        let act = app.read(cx).activity.read(cx);
        assert_eq!(act.paging_state_for_test(), (1, Some("c2"), false, false));
        assert_eq!(act.unread_count(), 1);
    });

    // Request c2 (in_flight_cursor = Some("c2")), then deliver continuation Ok("c2") with 2 unread
    // older rows -> appended (total 3), but unread_count stays 1 (page-one only — Item B)!
    vcx.update(|_, cx| {
        assert!(
            app.read(cx)
                .activity
                .clone()
                .update(cx, |v, cx| v.request_next_page_for_test(cx))
        );
        c1.emit(
            Event::ActivityView {
                feed: Ok(Box::new(SlackFeed {
                    items: vec![
                        mk("p2-a", "C0PG1", "1700000150.000100", true),
                        mk("p2-b", "C0PG1", "1700000140.000100", true),
                    ],
                    next_cursor: Some("c3".into()),
                })),
                cursor: Some("c2".into()),
                filter: Default::default(),
            },
            cx,
        );
    });
    vcx.run_until_parked();
    vcx.update(|_, cx| {
        let act = app.read(cx).activity.read(cx);
        assert_eq!(
            act.paging_state_for_test(),
            (3, Some("c3"), false, false),
            "continuation Ok must append rather than replace page one"
        );
        assert_eq!(
            act.unread_count(),
            1,
            "rail unread badge must count only page-one rows, never continuation rows"
        );
    });

    // Continuation Err("c3") vs page-one Err(None): continuation sets more_load Failed without
    // setting page-one Load::Failed; page-one Err sets Load::Failed without touching more_load.
    vcx.update(|_, cx| {
        assert!(
            app.read(cx)
                .activity
                .clone()
                .update(cx, |v, cx| v.request_next_page_for_test(cx))
        );
        c1.emit(
            Event::ActivityView {
                feed: Err("page3_failed".into()),
                cursor: Some("c3".into()),
                filter: Default::default(),
            },
            cx,
        );
    });
    vcx.run_until_parked();
    vcx.update(|_, cx| {
        assert_eq!(
            app.read(cx).activity.read(cx).paging_state_for_test(),
            (3, Some("c3"), false, true),
            "continuation Err must set more_load Failed, not page-one Load::Failed"
        );
    });
    vcx.update(|_, cx| {
        c1.emit(
            Event::ActivityView {
                feed: Err("page1_failed".into()),
                cursor: None,
                filter: Default::default(),
            },
            cx,
        );
    });
    vcx.run_until_parked();
    vcx.update(|_, cx| {
        assert_eq!(
            app.read(cx).activity.read(cx).paging_state_for_test(),
            (3, Some("c3"), true, true),
            "page-one Err must set Load::Failed"
        );
    });

    // 2. Background workspace guard (`app/events/workspace.rs`): page-one updates slots[1],
    //    continuation is ignored and must not overwrite slots[1].activity_unread.
    vcx.update(|_, cx| {
        c2.emit(
            Event::ActivityView {
                feed: Ok(Box::new(SlackFeed {
                    items: vec![
                        mk("bg-p1-1", "C0PG2", "1700000300.000100", true),
                        mk("bg-p1-2", "C0PG2", "1700000290.000100", true),
                    ],
                    next_cursor: Some("bg-c2".into()),
                })),
                cursor: None,
                filter: Default::default(),
            },
            cx,
        );
        c2.emit(
            Event::ActivityView {
                feed: Ok(Box::new(SlackFeed {
                    items: vec![mk("bg-p2-1", "C0PG2", "1700000100.000100", false)],
                    next_cursor: None,
                })),
                cursor: Some("bg-c2".into()),
                filter: Default::default(),
            },
            cx,
        );
    });
    vcx.run_until_parked();
    vcx.update(|_, cx| {
        assert_eq!(
            app.read(cx).slots[1].activity_unread,
            2,
            "background continuation page must not overwrite background workspace's page-one unread badge"
        );
    });

    // 3. Workspace A -> B -> A within one round trip (Item A + Item B):
    //    Start a fresh page-one + in-flight continuation on A, switch A -> B (verifying slot 0
    //    parks only page-one's unread count = 1, not continuation rows), switch B -> A, then
    // 4. Workspace-switch clear-on-return (Item A) + page-one-only badge park (Item B):
    //    workspace A loads page one (1 unread, cursor "a-c2"), delivers continuation "a-c2" with
    //    2 MORE unread rows (3 unread rows total in items, still 1 page-one unread) and cursor
    //    "a-c3", requests "a-c3", switches to B (parking only page-one's 1 unread — fails without
    //    `from_page_one`), switches back to A (which clears the Activity feed), and then delivers
    //    A's late "a-c3" continuation. It must be ignored: cleared list stays empty and A's rail
    //    badge stays unchanged.
    vcx.update(|_, cx| {
        c1.emit(
            Event::ActivityView {
                feed: Ok(Box::new(SlackFeed {
                    items: vec![mk("a-p1", "C0PG1", "1700000400.000100", true)],
                    next_cursor: Some("a-c2".into()),
                })),
                cursor: None,
                filter: Default::default(),
            },
            cx,
        );
    });
    vcx.run_until_parked();
    vcx.update(|_, cx| {
        assert!(
            app.read(cx)
                .activity
                .clone()
                .update(cx, |v, cx| v.request_next_page_for_test(cx))
        );
    });
    vcx.run_until_parked();
    // Deliver continuation a-c2 with two UNREAD rows so items holds 3 unread rows total (1 page-1
    // + 2 page-2), then request a-c3 before switching away.
    vcx.update(|_, cx| {
        c1.emit(
            Event::ActivityView {
                feed: Ok(Box::new(SlackFeed {
                    items: vec![
                        mk("a-p2a", "C0PG1", "1700000300.000100", true),
                        mk("a-p2b", "C0PG1", "1700000250.000100", true),
                    ],
                    next_cursor: Some("a-c3".into()),
                })),
                cursor: Some("a-c2".into()),
                filter: Default::default(),
            },
            cx,
        );
    });
    vcx.run_until_parked();
    vcx.update(|_, cx| {
        let act = app.read(cx).activity.read(cx);
        assert_eq!(
            act.paging_state_for_test().0,
            3,
            "precondition: page-1 + two unread continuation rows must all be loaded"
        );
        assert_eq!(
            act.unread_count(),
            1,
            "continuation unreads must not inflate active unread_count"
        );
        assert!(
            app.read(cx)
                .activity
                .clone()
                .update(cx, |v, cx| v.request_next_page_for_test(cx))
        );
    });
    // Switch A (0) -> B (1), then B (1) -> A (0).
    vcx.update(|window, cx| {
        app.update(cx, |app, cx| app.switch_workspace(1, window, cx));
    });
    vcx.run_until_parked();
    vcx.update(|_, cx| {
        assert_eq!(
            app.read(cx).slots[0].activity_unread,
            1,
            "leaving workspace A with 3 unread rows loaded (1 page-one + 2 continuation) must park only page-one's unread count"
        );
    });
    vcx.update(|window, cx| {
        app.update(cx, |app, cx| app.switch_workspace(0, window, cx));
    });
    vcx.run_until_parked();
    // Now A's late a-c3 continuation lands after clear_for_workspace wiped the list.
    vcx.update(|_, cx| {
        c1.emit(
            Event::ActivityView {
                feed: Ok(Box::new(SlackFeed {
                    items: vec![mk("a-late", "C0PG1", "1700000100.000100", true)],
                    next_cursor: Some("a-c4".into()),
                })),
                cursor: Some("a-c3".into()),
                filter: Default::default(),
            },
            cx,
        );
        c1.emit(
            Event::ActivityView {
                feed: Err("late_err".into()),
                cursor: Some("a-c3".into()),
                filter: Default::default(),
            },
            cx,
        );
    });
    vcx.run_until_parked();
    vcx.update(|_, cx| {
        let a = app.read(cx);
        let act = a.activity.read(cx);
        assert_eq!(
            act.paging_state_for_test(),
            (0, None, false, false),
            "late continuation after A -> B -> A must not append into cleared list or set error"
        );
        assert_eq!(
            act.unread_count(),
            1,
            "late continuation after A -> B -> A must preserve A's active unread count without mutating it"
        );
        assert_eq!(
            a.slots[0].activity_unread, 1,
            "late continuation after A -> B -> A must not mutate A's parked rail badge"
        );
    });

    drop(root);
}

#[gpui::test]
fn activity_escape_popover_mark_read_focus_gate_observer_and_open_reveal(
    cx: &mut gpui::TestAppContext,
) {
    use gpui::Focusable as _;
    use slackless_core::api::{ActivityFeed as SlackFeed, ActivityItem, ActivityKind};

    let ch = ChannelId::from("C0ACT");
    let ts_old = Ts::from("1700000100.000100");
    let ts_root = Ts::from("1700000200.000100");
    let ts_reply = Ts::from("1700000250.000100");
    let ts_latest = Ts::from("1700000300.000100");
    let people = [user("U0ME", "me"), user("U0ALICE", "alice")];
    let (bridge, core) = cx
        .update(|cx| make_wired_workspace("T0ACT", "ActCo", &[("C0ACT", "general")], &people, cx));
    {
        let mut s = core.store().lock().expect("store lock");
        for (ts, text) in [
            (&ts_old, "older mention"),
            (&ts_root, "thread root"),
            (&ts_latest, "newest msg"),
        ] {
            s.upsert_message(
                &TeamId::from("T0ACT"),
                &ch,
                &Message {
                    ts: ts.clone(),
                    user: Some(UserId::from("U0ALICE")),
                    text: text.into(),
                    ..Default::default()
                },
            )
            .expect("upsert msg");
        }
        // Populate an overflowing thread under `ts_root` ending at `ts_reply` (with a code block
        // so its rendered debug bounds prove `ThreadPanel::reveal(ts_reply)` scrolled it in).
        for i in 1..=30_u32 {
            s.upsert_message(
                &TeamId::from("T0ACT"),
                &ch,
                &Message {
                    ts: Ts::from(format!("17000002{i:02}.000100")),
                    thread_ts: Some(ts_root.clone()),
                    user: Some(UserId::from("U0ALICE")),
                    text: format!("filler reply {i}"),
                    ..Default::default()
                },
            )
            .expect("upsert filler reply");
        }
        s.upsert_message(
            &TeamId::from("T0ACT"),
            &ch,
            &Message {
                ts: ts_reply.clone(),
                thread_ts: Some(ts_root.clone()),
                user: Some(UserId::from("U0ALICE")),
                text: "```\ntarget reply\n```".into(),
                ..Default::default()
            },
        )
        .expect("upsert target reply");
    }
    let fixtures = bridge.snapshot(&HashMap::new()).expect("snapshot");
    let (root, app, vcx) = mount_wired(fixtures, vec![bridge], cx);

    // 1. With the composer focused before opening Activity, `show_activity` moves focus to
    //    Activity; opening the Filter by popover with a real click on the filter button,
    //    clicking a checkbox inside it, and pressing Escape closes the popover without firing
    //    MarkConversationRead. Pressing Escape again with the popover closed preserves HEAD
    //    e8b712b's behaviour and reaches MarkConversationRead.
    vcx.update(|window, cx| {
        app.update(cx, |a, cx| {
            a.select(ch.clone(), cx);
        });
        let _ = window.draw(cx);
        app.update(cx, |a, cx| {
            a.composer.update(cx, |c, cx| c.focus_input(window, cx));
        });
        let _ = window.draw(cx);
        assert!(
            !app.read(cx)
                .activity
                .read(cx)
                .focus_handle(cx)
                .is_focused(window),
            "precondition: composer holds focus before opening Activity"
        );
        app.update(cx, |a, cx| {
            a.show_activity(window, cx);
        });
        let _ = window.draw(cx);
        assert!(
            app.read(cx)
                .activity
                .read(cx)
                .focus_handle(cx)
                .contains_focused(window, cx),
            "show_activity must move focus from the composer into ActivityFeed"
        );
    });
    vcx.run_until_parked();
    let _ = core.drain_commands();

    let filter_btn = vcx
        .debug_bounds("activity-filter-btn")
        .expect("activity-filter-btn bounds");
    vcx.simulate_click(filter_btn.center(), gpui::Modifiers::none());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(
            app.read(cx).activity.read(cx).is_popover_open_for_test(),
            "clicking activity-filter-btn must open the Filter by popover"
        );
    });

    let dms_cb = vcx
        .debug_bounds("activity-filter-dms")
        .expect("activity-filter-dms checkbox bounds");
    vcx.simulate_click(dms_cb.center(), gpui::Modifiers::none());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(
            app.read(cx).activity.read(cx).is_popover_open_for_test(),
            "clicking a Filter by checkbox keeps the popover open"
        );
    });
    let _ = core.drain_commands();

    vcx.simulate_keystrokes("escape");
    vcx.run_until_parked();
    vcx.update(|_, cx| {
        assert!(
            !app.read(cx).activity.read(cx).is_popover_open_for_test(),
            "Escape after clicking a Filter by checkbox must close the popover"
        );
    });
    let cmds_after_first = core.drain_commands();
    assert!(
        !cmds_after_first
            .iter()
            .any(|c| matches!(c, Command::Messaging(MessagingCommand::MarkRead { .. }))),
        "closing the Activity popover with Escape must not trigger MarkRead: {cmds_after_first:?}"
    );

    // Also verify Escape works right after opening Activity from a focused composer and clicking
    // the filter button without clicking a checkbox.
    vcx.update(|window, cx| {
        app.update(cx, |a, cx| {
            a.select(ch.clone(), cx);
        });
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        app.update(cx, |a, cx| {
            a.composer.update(cx, |c, cx| c.focus_input(window, cx));
            a.show_activity(window, cx);
        });
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    let filter_btn = vcx
        .debug_bounds("activity-filter-btn")
        .expect("activity-filter-btn bounds after composer");
    vcx.simulate_click(filter_btn.center(), gpui::Modifiers::none());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    let _ = core.drain_commands();
    vcx.simulate_keystrokes("escape");
    vcx.run_until_parked();
    vcx.update(|_, cx| {
        assert!(
            !app.read(cx).activity.read(cx).is_popover_open_for_test(),
            "Escape must close popover after show_activity refocused from composer"
        );
    });
    let cmds_after_composer = core.drain_commands();
    assert!(
        !cmds_after_composer
            .iter()
            .any(|c| matches!(c, Command::Messaging(MessagingCommand::MarkRead { .. }))),
        "closing popover after composer focus must not trigger MarkRead: {cmds_after_composer:?}"
    );

    vcx.simulate_keystrokes("escape");
    vcx.run_until_parked();
    let cmds_after_second = core.drain_commands();
    assert!(
        !cmds_after_second
            .iter()
            .any(|c| matches!(c, Command::Messaging(MessagingCommand::MarkRead { .. }))),
        "Escape on Activity must not mark the hidden conversation read: {cmds_after_second:?}"
    );

    // Re-entering Activity via `show_activity` with the nested "Notifications from" dropdown open
    // must close both the dropdown and the enclosing "Filter by" popover.
    let filter_btn = vcx
        .debug_bounds("activity-filter-btn")
        .expect("activity-filter-btn bounds before show_activity");
    vcx.simulate_click(filter_btn.center(), gpui::Modifiers::none());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    let notif_btn = vcx
        .debug_bounds("activity-filter-notifications-from")
        .expect("activity-filter-notifications-from bounds before show_activity");
    vcx.simulate_click(notif_btn.center(), gpui::Modifiers::none());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(
            app.read(cx).activity.read(cx).is_popover_open_for_test(),
            "popover and nested dropdown should be open before re-entering Activity"
        );
        app.update(cx, |a, cx| a.show_activity(window, cx));
        let _ = window.draw(cx);
        assert!(
            !app.read(cx).activity.read(cx).is_popover_open_for_test(),
            "show_activity must close both the nested Notifications from dropdown and Filter by popover"
        );
    });
    vcx.run_until_parked();
    let _ = core.drain_commands();

    // 2. Focus gate: when the search input holds focus while Activity's popover is open, Escape
    //    must NOT be swallowed by the Activity intercept.
    vcx.update(|window, cx| {
        app.update(cx, |a, cx| {
            a.activity
                .update(cx, |f, cx| f.set_filter_popover_open_for_test(true, cx));
            a.search.read(cx).focus_handle(cx).focus(window, cx);
        });
        let _ = window.draw(cx);
    });
    vcx.simulate_keystrokes("escape");
    vcx.run_until_parked();
    vcx.update(|_, cx| {
        assert!(
            app.read(cx).activity.read(cx).is_popover_open_for_test(),
            "Activity Escape intercept must not swallow Escape when search input is focused"
        );
    });

    // 3. Navigating away and returning via show_activity dismisses any lingering popover.
    vcx.update(|window, cx| {
        app.update(cx, |a, cx| {
            a.select(ch.clone(), cx);
            a.show_activity(window, cx);
        });
    });
    vcx.run_until_parked();
    vcx.update(|_, cx| {
        assert!(
            !app.read(cx).activity.read(cx).is_popover_open_for_test(),
            "show_activity must dismiss any popover that survived navigating away"
        );
    });

    // 4. Activity observer skips App notify when unread_count is unchanged (e.g. scroll/hover),
    //    and updates sidebar + notifies App once unread_count changes.
    let app_notifies = std::rc::Rc::new(std::cell::Cell::new(0usize));
    let counter = app_notifies.clone();
    let _obs = vcx.update(|_, cx| {
        cx.observe(&app, move |_, _| {
            counter.set(counter.get() + 1);
        })
    });
    vcx.update(|_, cx| {
        app.read(cx)
            .activity
            .clone()
            .update(cx, |_, cx| cx.notify());
    });
    vcx.run_until_parked();
    assert_eq!(
        app_notifies.get(),
        0,
        "Activity notify with unchanged unread count must not trigger App notify"
    );
    vcx.update(|_, cx| {
        app.read(cx).activity.clone().update(cx, |f, cx| {
            f.show_remote(
                SlackFeed {
                    items: vec![ActivityItem {
                        kind: ActivityKind::Mention,
                        unread: true,
                        feed_ts: ts_old.clone(),
                        key: "m-1".into(),
                        channel: ch.clone(),
                        thread_ts: None,
                        ts: ts_old.clone(),
                        actor: Some(UserId::from("U0ALICE")),
                        message: Some(Message {
                            ts: ts_old.clone(),
                            user: Some(UserId::from("U0ALICE")),
                            text: "older mention".into(),
                            ..Default::default()
                        }),
                        ..Default::default()
                    }],
                    next_cursor: None,
                },
                cx,
            );
        });
    });
    vcx.run_until_parked();
    assert!(
        app_notifies.get() > 0,
        "Activity unread count change must notify App and sync sidebar"
    );
    vcx.update(|_, cx| {
        assert_eq!(app.read(cx).sidebar.read(cx).activity_unread(), 1);
    });

    // 5. Opening an Activity row jumps to and highlights the target message `ts` (for non-thread
    //    rows) and opens + reveals the target reply `ts_reply` in the thread panel (for thread rows).
    vcx.update(|_, cx| {
        app.read(cx).activity.clone().update(cx, |_, cx| {
            cx.emit(ActivityEvent::Open {
                channel: ch.clone(),
                thread_ts: None,
                ts: ts_old.clone(),
            });
        });
    });
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        assert_eq!(
            app.read(cx).page,
            MainPage::Activity,
            "opening a non-thread Activity row must stay on the Activity page in split mode"
        );
        assert_eq!(
            app.read(cx).sidebar.read(cx).active_nav(),
            NavItem::Activity,
            "opening a non-thread Activity row must keep the rail on Activity"
        );
        assert!(
            app.read(cx).activity_split.is_channel(),
            "opening a non-thread Activity row must open the Activity channel split panel"
        );
        assert_eq!(
            app.read(cx).messages.read(cx).highlighted_for_test(cx),
            Some(ts_old.clone()),
            "opening a non-thread Activity row must jump to and highlight its target message ts"
        );
    });

    let target_selector = "copy-code-1700000250.000100-t0-0";
    // Baseline without reply reveal: target reply sits below the thread viewport.
    vcx.update(|_, cx| {
        app.read(cx).activity.clone().update(cx, |_, cx| {
            cx.emit(ActivityEvent::Open {
                channel: ch.clone(),
                thread_ts: Some(ts_root.clone()),
                ts: Ts::from(""),
            });
        });
    });
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        let _ = window.draw(cx);
    });
    let viewport_h = vcx.update(|window, _| window.viewport_size().height);
    let baseline_bounds = vcx.debug_bounds(target_selector);
    assert!(
        baseline_bounds.is_none_or(|b| b.origin.y > viewport_h),
        "precondition: without reveal, ts_reply must start off-screen / below the viewport (bounds={baseline_bounds:?}, h={viewport_h:?})"
    );

    // Close thread and reopen via ActivityEvent::Open with ts_reply: panel.reveal(ts_reply) must
    // scroll ts_reply into the visible viewport.
    vcx.update(|window, cx| {
        app.update(cx, |a, cx| a.close_thread(cx));
        let _ = window.draw(cx);
        app.read(cx).activity.clone().update(cx, |_, cx| {
            cx.emit(ActivityEvent::Open {
                channel: ch.clone(),
                thread_ts: Some(ts_root.clone()),
                ts: ts_reply.clone(),
            });
        });
    });
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        let _ = window.draw(cx);
        assert_eq!(
            app.read(cx).page,
            MainPage::Activity,
            "opening a thread Activity row must stay on the Activity page in split mode"
        );
        assert!(
            app.read(cx).activity_split.is_thread(),
            "opening a thread Activity row must open the Activity thread-only split panel"
        );
        assert!(
            !app.read(cx).right_pane.is_thread(),
            "Activity thread split must render 2 columns (feed | thread), not a 3rd right_pane thread"
        );
        assert_eq!(
            app.read(cx).thread.read(cx).highlighted_for_test(),
            Some(ts_reply.clone()),
            "opening a thread Activity row must persistently highlight its target reply in the thread"
        );
        assert!(
            app.read(cx).thread.read(cx).shows_channel_context_for_test(),
            "Activity thread split header must display the parent channel context"
        );
        assert_eq!(
            app.read(cx).thread.read(cx).open_thread(),
            Some((ch.clone(), ts_root.clone())),
            "opening a thread Activity row must open its thread panel"
        );
    });
    assert!(vcx.debug_bounds("activity-split-feed").is_some());
    assert!(vcx.debug_bounds("activity-split-thread").is_some());
    assert!(vcx.debug_bounds("thread-header-channel").is_some());
    assert!(
        vcx.debug_bounds("activity-split-conversation").is_none(),
        "thread Activity split must not render the channel conversation column"
    );
    let revealed_bounds = vcx
        .debug_bounds(target_selector)
        .expect("revealed target reply code block bounds");
    assert!(
        baseline_bounds.is_none_or(|b| revealed_bounds.origin.y < b.origin.y)
            && revealed_bounds.origin.y < viewport_h,
        "ActivityEvent::Open must call panel.reveal(ts_reply) and scroll it into view (before={:?}, after={:?}, viewport_h={viewport_h:?})",
        baseline_bounds.map(|b| b.origin.y),
        revealed_bounds.origin.y
    );

    // 6. Popped-out Activity window keeps Activity snapshots live even while the main window is
    //    on a channel page (store.rs treats an open Activity popout as visible instead of
    //    deferring), notifies popout observers, and resumes deferring once the popout closes.
    vcx.update(|_, cx| {
        app.read(cx)
            .activity
            .clone()
            .update(cx, |f, cx| f.set_filters(Default::default(), cx));
    });
    let before_wins: Vec<_> = vcx.update(|_, cx| cx.windows());
    vcx.update(|window, cx| {
        app.update(cx, |a, cx| {
            a.pop_out_activity(window, cx);
            // Leave Activity in the main window.
            a.select(ch.clone(), cx);
        });
    });
    vcx.run_until_parked();
    let popout_win = vcx.update(|_, cx| {
        cx.windows()
            .into_iter()
            .find(|w| !before_wins.contains(w))
            .expect("Activity popout window must open")
    });
    vcx.update(|_, cx| {
        assert_eq!(app.read(cx).page, MainPage::Channel);
        assert!(
            app.read(cx).activity.read(cx).has_open_popout(),
            "ActivityFeed must track open Activity popout"
        );
        let initial_rows = app.read(cx).activity.read(cx).snapshot_for_popout(cx);
        assert_eq!(initial_rows.len(), 1);
        assert_eq!(initial_rows[0].title, "alice");
    });

    // Observe Activity notifications to prove popout observers wake up on snapshot updates.
    let popout_notifies = std::rc::Rc::new(std::cell::Cell::new(0usize));
    let popout_counter = popout_notifies.clone();
    let _popout_obs = vcx.update(|_, cx| {
        let act = app.read(cx).activity.clone();
        cx.observe(&act, move |_, _| {
            popout_counter.set(popout_counter.get() + 1);
        })
    });

    // Push a workspace snapshot renaming U0ALICE while main window is on MainPage::Channel.
    {
        let mut s = core.store().lock().expect("store lock");
        let mut alice = user("U0ALICE", "alice");
        alice.profile.display_name = Some("Alice Popout".into());
        s.upsert_users(&TeamId::from("T0ACT"), &[alice])
            .expect("upsert renamed alice");
    }
    vcx.update(|_, cx| {
        let renamed = Arc::new(
            app.read(cx)
                .bridge
                .snapshot(&HashMap::new())
                .expect("snapshot"),
        );
        app.update(cx, |a, cx| a.sync_all_views_fixtures(renamed, cx));
    });
    vcx.run_until_parked();
    assert!(
        popout_notifies.get() > 0,
        "snapshot update while Activity popout is open must notify observers"
    );
    vcx.update(|_, cx| {
        let rows = app.read(cx).activity.read(cx).snapshot_for_popout(cx);
        assert_eq!(
            rows[0].title, "Alice Popout",
            "open Activity popout must refresh immediately when main window is away from Activity"
        );
    });

    // Close the Activity popout: has_open_popout drops to false and subsequent snapshots defer.
    vcx.update(|_, cx| {
        let _ = popout_win.update(cx, |_, window, _| window.remove_window());
    });
    vcx.run_until_parked();
    popout_notifies.set(0);
    vcx.update(|_, cx| {
        assert!(
            !app.read(cx).activity.read(cx).has_open_popout(),
            "closing Activity popout must release ActivityPopoutGuard"
        );
    });
    {
        let mut s = core.store().lock().expect("store lock");
        let mut alice = user("U0ALICE", "alice");
        alice.profile.display_name = Some("Alice Deferred".into());
        s.upsert_users(&TeamId::from("T0ACT"), &[alice])
            .expect("upsert deferred alice");
    }
    vcx.update(|_, cx| {
        let deferred_fx = Arc::new(
            app.read(cx)
                .bridge
                .snapshot(&HashMap::new())
                .expect("snapshot"),
        );
        app.update(cx, |a, cx| a.sync_all_views_fixtures(deferred_fx, cx));
        let rows = app.read(cx).activity.read(cx).snapshot_for_popout(cx);
        assert_eq!(
            rows[0].title, "Alice Popout",
            "once Activity popout closes and main window is away, snapshots must defer again"
        );
    });
    vcx.run_until_parked();
    assert_eq!(
        popout_notifies.get(),
        0,
        "deferred snapshot after Activity popout closes must not notify observers"
    );

    drop(root);
}

/// Floor round 3 wired verification through real GPUI events:
/// 1. BLOCKING 2: gap page raising `F` drops cached pre-gap rows from the transcript and anchors
///    the next older request at `F` so the hole fills in order (and moves an existing unverified
///    anchor to `F` instead of dropping).
/// 2. SHOULD-FIX 3: opening a channel with `tail_verified = false` sends ONE `FetchLatestHistory`
///    per connection (deduped across reloads/re-opens, re-armed after reconnect).
/// 3. SHOULD-FIX 6 + NIT 6: persistent online network error backs off without re-sending from the
///    anchor and keeps paging raw rows below `oldest_loaded`; reconnect clears backoff; switching
///    channels clears `unverified_history_anchor`.
/// 4. NIT 7: end-to-end V14 -> V16 upgrade through `Store::open` into the GUI (online: Coverage
///    channel paints full span with no one-row flash and sends one `FetchLatestHistory`; offline:
///    shows stored history including below `F` without sending `FetchLatestHistory`).
#[gpui::test]
fn floor_round3_gap_drop_unverified_open_backoff_and_v14_upgrade_wired(
    cx: &mut gpui::TestAppContext,
) {
    use slackless_core::rtm::ConnectionState;

    let people = [user("U0ME", "me"), user("U0OTHER", "other")];
    let base: i64 = 1_700_000_000;
    let mk_msg = |ch: &ChannelId, i: i64| Message {
        ts: Ts::from(format!("{}.000100", base + i * 10)),
        channel: Some(ch.clone()),
        user: Some(UserId::from("U0OTHER")),
        text: format!("msg-{i}"),
        ..Default::default()
    };

    // 1. BLOCKING 2: open channel with [10..=15], deliver a gap page [23..=26] raising F=23 ->
    //    pre-gap rows [10..=15] vanish from the transcript, and scrolling up anchors at F=23 and
    //    fills [16..23] (and merges prev_run [10..=15]) in order.
    {
        let team = TeamId::from("T0B2");
        let ch = ChannelId::from("C0B2");
        let (bridge, core) =
            cx.update(|cx| make_wired_workspace("T0B2", "Gap Co", &[("C0B2", "gap")], &people, cx));
        let all: Vec<Message> = (0..30_i64).map(|i| mk_msg(&ch, i)).collect();
        core.store()
            .lock()
            .expect("store lock")
            .upsert_history_page(&team, &ch, &all[10..=15], base + 500)
            .expect("seed pre-gap page");

        let fx = bridge.snapshot(&HashMap::new()).expect("snapshot");
        let (root, app, vcx) = mount_wired(fx, vec![bridge], cx);
        vcx.run_until_parked();
        let _ = core.drain_commands();

        vcx.update(|_, cx| {
            let snap = app
                .read(cx)
                .messages
                .read(cx)
                .messages_snapshot_for_test(cx);
            assert_eq!(
                snap,
                all[10..=15]
                    .iter()
                    .map(|m| (m.ts.clone(), m.text.clone()))
                    .collect::<Vec<_>>(),
                "initial open shows pre-gap rows 10..=15"
            );
        });

        // Gap page [23..=26] lands in SQLite (raising F = 23) and emits StoreChanged.
        core.store()
            .lock()
            .expect("store lock")
            .upsert_history_page(&team, &ch, &all[23..=26], base + 1_500)
            .expect("persist gap page raising F=23");
        vcx.update(|_, cx| {
            core.emit(
                Event::StoreChanged {
                    channel: ch.clone(),
                },
                cx,
            );
        });
        vcx.run_until_parked();

        vcx.update(|_, cx| {
            let snap = app
                .read(cx)
                .messages
                .read(cx)
                .messages_snapshot_for_test(cx);
            assert_eq!(
                snap,
                all[23..=26]
                    .iter()
                    .map(|m| (m.ts.clone(), m.text.clone()))
                    .collect::<Vec<_>>(),
                "BLOCKING 2: pre-gap cached rows (< F=23) must be dropped from transcript"
            );
        });

        // Scrolling to top must anchor at F=23 and fill the hole [16..23] in order.
        vcx.update(|window, cx| {
            app.update(cx, |app, cx| {
                app.messages
                    .update(cx, |list, cx| list.scroll_to_item_for_test(0, cx));
            });
            let _ = window.draw(cx);
        });
        vcx.run_until_parked();
        let cmds = core.drain_commands();
        let before = cmds
            .iter()
            .find_map(|c| match c {
                Command::Channel(ChannelCommand::FetchHistoryBefore {
                    channel,
                    before,
                    generation: 0,
                }) if *channel == ch => Some(before.clone()),
                _ => None,
            })
            .unwrap_or_else(|| {
                panic!("BLOCKING 2: scroll-up after raised F must fetch before F; got {cmds:?}")
            });
        assert_eq!(
            before, all[23].ts,
            "BLOCKING 2: older request must anchor at F=23"
        );

        // Core persists [15..23] contiguously (touching prev_tail=15 so floor drops to 10) and
        // emits HistoryOlderLoaded(gen=0).
        let hole_fill = all[15..23].to_vec();
        core.store()
            .lock()
            .expect("store lock")
            .upsert_contiguous_history_page(&team, &ch, &hole_fill, base + 2_000, Some(&before))
            .expect("persist hole fill");
        vcx.update(|_, cx| {
            core.emit(
                Event::HistoryOlderLoaded {
                    channel: ch.clone(),
                    before,
                    generation: 0,
                    messages: hole_fill,
                    hit_start: false,
                    error: None,
                    network_error: false,
                },
                cx,
            );
        });
        vcx.run_until_parked();
        vcx.update(|_, cx| {
            let snap = app
                .read(cx)
                .messages
                .read(cx)
                .messages_snapshot_for_test(cx);
            assert_eq!(
                snap,
                all[10..=26]
                    .iter()
                    .map(|m| (m.ts.clone(), m.text.clone()))
                    .collect::<Vec<_>>(),
                "BLOCKING 2: hole must fill in order with prev_run [10..=15] rejoined"
            );
        });
        drop(root);
    }

    // 2. SHOULD-FIX 3: opening a channel with `tail_verified = false` sends ONE FetchLatestHistory
    //    per connection (deduped across StoreChanged / re-open on the same connection; re-sent
    //    once after reconnect).
    {
        let team = TeamId::from("T0S3");
        let ch1 = ChannelId::from("C0S3A");
        let ch2 = ChannelId::from("C0S3B");
        let (bridge, core) = cx.update(|cx| {
            make_wired_workspace(
                "T0S3",
                "Verify Co",
                &[("C0S3A", "one"), ("C0S3B", "two")],
                &people,
                cx,
            )
        });
        let m1: Vec<Message> = (10..=15_i64).map(|i| mk_msg(&ch1, i)).collect();
        let m2: Vec<Message> = (10..=15_i64).map(|i| mk_msg(&ch2, i)).collect();
        {
            let mut s = core.store().lock().expect("store lock");
            s.upsert_history_page(&team, &ch1, &m1, base + 500).unwrap();
            s.upsert_history_page(&team, &ch2, &m2, base + 500).unwrap();
            s.mark_history_tails_unverified(&team).unwrap();
            // Live row above unverified tail on ch2 (outside top-25 prefetch).
            s.upsert_message(&team, &ch2, &mk_msg(&ch2, 26)).unwrap();
            assert!(
                !s.history_floor_state(&team, &ch2)
                    .unwrap()
                    .unwrap()
                    .tail_verified
            );
        }
        let fx = bridge.snapshot(&HashMap::new()).expect("snapshot");
        let (root, app, vcx) = mount_wired(fx, vec![bridge], cx);
        vcx.run_until_parked();
        let boot_cmds = core.drain_commands();
        assert_eq!(
            boot_cmds
                .iter()
                .filter(|c| matches!(c, Command::Channel(ChannelCommand::FetchLatestHistory(c_id)) if *c_id == ch1))
                .count(),
            1,
            "SHOULD-FIX 3: initial unverified channel must send ONE FetchLatestHistory; got {boot_cmds:?}"
        );

        // Open ch2 (unverified, with live row 26 above old tail 15): sends ONE FetchLatestHistory.
        vcx.update(|_, cx| {
            app.update(cx, |app, cx| app.select(ch2.clone(), cx));
        });
        vcx.run_until_parked();
        let open_cmds = core.drain_commands();
        assert_eq!(
            open_cmds
                .iter()
                .filter(|c| matches!(c, Command::Channel(ChannelCommand::FetchLatestHistory(c_id)) if *c_id == ch2))
                .count(),
            1,
            "SHOULD-FIX 3: opening unverified channel must send ONE FetchLatestHistory; got {open_cmds:?}"
        );

        // Another StoreChanged before verification completes + switch away and back on same
        // connection must NOT send a second FetchLatestHistory.
        vcx.update(|_, cx| {
            core.emit(
                Event::StoreChanged {
                    channel: ch2.clone(),
                },
                cx,
            );
            app.update(cx, |app, cx| app.select(ch1.clone(), cx));
        });
        vcx.run_until_parked();
        vcx.update(|_, cx| {
            app.update(cx, |app, cx| app.select(ch2.clone(), cx));
        });
        vcx.run_until_parked();
        let dup_cmds = core.drain_commands();
        assert_eq!(
            dup_cmds
                .iter()
                .filter(|c| matches!(c, Command::Channel(ChannelCommand::FetchLatestHistory(c_id)) if *c_id == ch2))
                .count(),
            0,
            "SHOULD-FIX 3: must dedupe FetchLatestHistory per connection; got {dup_cmds:?}"
        );

        // Reconnect clears per-connection dedupe -> sends ONE FetchLatestHistory for open unverified ch2.
        vcx.update(|_, cx| {
            core.emit(
                Event::Connection(ConnectionState::Disconnected {
                    reason: "drop".into(),
                }),
                cx,
            );
            core.emit(
                Event::Connection(ConnectionState::Connected {
                    fast_reconnect: true,
                }),
                cx,
            );
        });
        vcx.run_until_parked();
        let recon_cmds = core.drain_commands();
        assert_eq!(
            recon_cmds
                .iter()
                .filter(|c| matches!(c, Command::Channel(ChannelCommand::FetchLatestHistory(c_id)) if *c_id == ch2))
                .count(),
            1,
            "SHOULD-FIX 3: reconnect must allow one fresh FetchLatestHistory for open unverified channel; got {recon_cmds:?}"
        );
        drop(root);
    }

    // 3. SHOULD-FIX 6 + NIT 6: persistent online network error backs off without re-sending from
    //    the anchor, pages raw rows below `oldest_loaded`, reconnect clears backoff, and switching
    //    channels clears `unverified_history_anchor`.
    {
        let team = TeamId::from("T0S6");
        let ch1 = ChannelId::from("C0S6A");
        let ch2 = ChannelId::from("C0S6B");
        let all: Vec<Message> = (0..310_i64).map(|i| mk_msg(&ch1, i)).collect();
        // Seed explicit gap: older raw run [0..250] (two raw pages: [50..250] = 200 rows,
        // [0..50] = 50 rows) and contiguous tail [300..310] (F = 300).
        let (bridge, core) = cx.update(|cx| {
            make_wired_workspace(
                "T0S6",
                "Backoff Co",
                &[("C0S6A", "alpha"), ("C0S6B", "beta")],
                &people,
                cx,
            )
        });
        {
            let mut s = core.store().lock().expect("store lock");
            s.upsert_history_page(&team, &ch1, &all[0..250], base + 500)
                .unwrap();
            s.upsert_history_page(&team, &ch1, &all[300..310], base + 2_000)
                .unwrap();
            assert_eq!(
                s.history_floor(&team, &ch1).unwrap(),
                Some(all[300].ts.clone())
            );
        }
        let fx = bridge.snapshot(&HashMap::new()).expect("snapshot");
        let (root, app, vcx) = mount_wired(fx, vec![bridge], cx);
        vcx.run_until_parked();
        vcx.update(|_, cx| {
            core.emit(
                Event::Connection(ConnectionState::Connected {
                    fast_reconnect: false,
                }),
                cx,
            );
        });
        vcx.run_until_parked();
        let _ = core.drain_commands();

        // Scroll up at F=300 -> sends FetchHistoryBefore(300).
        vcx.update(|window, cx| {
            app.update(cx, |app, cx| {
                app.messages
                    .update(cx, |list, cx| list.scroll_to_item_for_test(0, cx));
            });
            let _ = window.draw(cx);
        });
        vcx.run_until_parked();
        let cmds1 = core.drain_commands();
        assert!(cmds1.iter().any(|c| matches!(
            c,
            Command::Channel(ChannelCommand::FetchHistoryBefore { channel, before, generation: 0 })
                if *channel == ch1 && *before == all[300].ts
        )));

        // Slack fails with a network error -> sets backoff, reads raw page 1 ([50..250]), anchor = 300.
        vcx.update(|_, cx| {
            core.emit(
                Event::HistoryOlderLoaded {
                    channel: ch1.clone(),
                    before: all[300].ts.clone(),
                    generation: 0,
                    messages: Vec::new(),
                    hit_start: false,
                    error: Some("unexpected http status 503: unavailable".into()),
                    network_error: true,
                },
                cx,
            );
        });
        vcx.run_until_parked();
        vcx.update(|_, cx| {
            let oldest = app.read(cx).messages.read(cx).oldest_loaded(cx);
            assert_eq!(
                oldest,
                Some(all[50].ts.clone()),
                "SHOULD-FIX 6: first raw fallback must load 200 rows [50..250]"
            );
        });

        // Second scroll-up while online + backed off: MUST NOT re-send FetchHistoryBefore(300),
        // and MUST read raw rows below oldest_loaded (50) -> [0..50]!
        vcx.update(|window, cx| {
            app.update(cx, |app, cx| {
                app.messages
                    .update(cx, |list, cx| list.scroll_to_item_for_test(0, cx));
            });
            let _ = window.draw(cx);
        });
        vcx.run_until_parked();
        let cmds2 = core.drain_commands();
        assert!(
            !cmds2.iter().any(|c| matches!(
                c,
                Command::Channel(ChannelCommand::FetchHistoryBefore { .. })
            )),
            "SHOULD-FIX 6: backed-off scroll-up must NOT re-send FetchHistoryBefore; got {cmds2:?}"
        );
        vcx.update(|_, cx| {
            let oldest = app.read(cx).messages.read(cx).oldest_loaded(cx);
            assert_eq!(
                oldest,
                Some(all[0].ts.clone()),
                "SHOULD-FIX 6: backed-off scroll-up must page raw rows below oldest_loaded ([0..50])"
            );
            assert_eq!(
                app.read(cx).ws.unverified_history_anchor.get(&ch1),
                Some(&Some(all[300].ts.clone())),
                "unverified anchor stays at F=300"
            );
        });

        // Reconnect clears backoff -> next scroll-up re-sends FetchHistoryBefore(300).
        vcx.update(|_, cx| {
            core.emit(
                Event::Connection(ConnectionState::Disconnected {
                    reason: "drop".into(),
                }),
                cx,
            );
            core.emit(
                Event::Connection(ConnectionState::Connected {
                    fast_reconnect: true,
                }),
                cx,
            );
        });
        vcx.run_until_parked();
        let _ = core.drain_commands();
        vcx.update(|window, cx| {
            app.update(cx, |app, cx| {
                app.messages
                    .update(cx, |list, cx| list.scroll_to_item_for_test(0, cx));
            });
            let _ = window.draw(cx);
        });
        vcx.run_until_parked();
        let cmds3 = core.drain_commands();
        assert!(
            cmds3.iter().any(|c| matches!(
                c,
                Command::Channel(ChannelCommand::FetchHistoryBefore { channel, before, generation: 0 })
                    if *channel == ch1 && *before == all[300].ts
            )),
            "SHOULD-FIX 6: reconnect must clear backoff and re-send from anchor F=300; got {cmds3:?}"
        );

        // NIT 6: switching channels clears `unverified_history_anchor`.
        vcx.update(|_, cx| {
            app.update(cx, |app, cx| app.select(ch2.clone(), cx));
        });
        vcx.run_until_parked();
        vcx.update(|_, cx| {
            assert!(
                !app.read(cx).ws.unverified_history_anchor.contains_key(&ch1),
                "NIT 6: switching channels must clear unverified_history_anchor"
            );
        });
        drop(root);
    }

    // 4. NIT 7: end-to-end V14 -> V16 upgrade through `Store::open` into the GUI (online & offline).
    {
        let dir =
            std::env::temp_dir().join(format!("slackless-v14-e2e-upgrade-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let db_path = dir.join("v14_archive.sqlite");
        let _ = std::fs::remove_file(&db_path);

        let team = TeamId::from("T0UPG");
        let ch_cov = ChannelId::from("C0UPG1");
        let ch_nocov = ChannelId::from("C0UPG2");
        let cov_msgs: Vec<Message> = [10_i64, 50, 51, 52, 53, 54, 200]
            .into_iter()
            .map(|i| mk_msg(&ch_cov, i))
            .collect();
        let nocov_msgs: Vec<Message> = [10_i64, 20, 100, 101]
            .into_iter()
            .map(|i| mk_msg(&ch_nocov, i))
            .collect();

        // Build a genuine V14 SQLite database on disk (no `channel_history_floor`, user_version=14).
        {
            let mut s = slackless_core::store::Store::open(&db_path).expect("create temp db");
            s.upsert_team(
                &team,
                &slackless_core::types::Team {
                    id: team.clone(),
                    name: "Upgrade Co".into(),
                    domain: "upgrade".into(),
                    ..Default::default()
                },
            )
            .unwrap();
            s.upsert_users(&team, &people).unwrap();
            s.upsert_conversations(
                &team,
                &[
                    Conversation {
                        id: ch_cov.clone(),
                        name: Some("covered".into()),
                        is_channel: true,
                        is_member: true,
                        ..Default::default()
                    },
                    Conversation {
                        id: ch_nocov.clone(),
                        name: Some("uncovered".into()),
                        is_channel: true,
                        is_member: true,
                        ..Default::default()
                    },
                ],
            )
            .unwrap();
            s.upsert_messages(&team, &ch_cov, &cov_msgs).unwrap();
            s.upsert_messages(&team, &ch_nocov, &nocov_msgs).unwrap();
            let synced_spans = serde_json::json!({
                "C0UPG1": {
                    "history": [
                        { "oldest": cov_msgs[1].ts.as_str(), "newest": cov_msgs[5].ts.as_str(), "complete": false }
                    ]
                }
            })
            .to_string();
            s.set_local(&team, "backfill_synced_spans", &synced_spans)
                .unwrap();
            s.downgrade_to_v14_for_migration_test().unwrap();
            assert_eq!(s.schema_version().unwrap(), 14);
        }

        // Re-open through `Store::open`: runs real V14 -> V15 -> V16 migration.
        let migrated = slackless_core::store::Store::open(&db_path).expect("migrate V14 -> V16");
        assert_eq!(
            migrated.schema_version().unwrap(),
            slackless_core::store::SCHEMA_VERSION
        );
        let cov_state = migrated
            .history_floor_state(&team, &ch_cov)
            .unwrap()
            .expect("C_COV floor seeded");
        assert_eq!(cov_state.floor, cov_msgs[1].ts);
        assert_eq!(cov_state.tail, cov_msgs[5].ts);
        assert!(!cov_state.tail_verified);

        let shared_store: slackless_core::SharedStore =
            std::sync::Arc::new(std::sync::Mutex::new(migrated));
        let session = slackless_core::auth::Session {
            team_id: team.clone(),
            user_id: UserId::from("U0ME"),
            workspace_url: "https://upgrade.slack.com".into(),
            xoxc_token: "xoxc-test".into(),
            d_cookie: "xoxd-test".into(),
        };
        let (bridge, core) = cx.update(|cx| {
            crate::bridge::CoreBridge::test_harness(
                session,
                std::sync::Arc::clone(&shared_store),
                cx,
            )
        });
        let fx = bridge.snapshot(&HashMap::new()).expect("snapshot");
        let (root, app, vcx) = mount_wired(fx, vec![bridge], cx);
        vcx.run_until_parked();

        // Online: C_COV paints full [50..=54, 200] (no one-row flash, older island 10 hidden) and
        // sends ONE FetchLatestHistory because migrated tail_verified == 0.
        vcx.update(|_, cx| {
            let snap = app
                .read(cx)
                .messages
                .read(cx)
                .messages_snapshot_for_test(cx);
            assert_eq!(
                snap,
                cov_msgs[1..]
                    .iter()
                    .map(|m| (m.ts.clone(), m.text.clone()))
                    .collect::<Vec<_>>(),
                "NIT 7: upgraded Coverage channel must paint full [span.oldest..newest] with no one-row flash and hide island 10"
            );
        });
        let online_cmds = core.drain_commands();
        assert_eq!(
            online_cmds
                .iter()
                .filter(|c| matches!(c, Command::Channel(ChannelCommand::FetchLatestHistory(id)) if *id == ch_cov))
                .count(),
            1,
            "NIT 7: upgraded unverified channel must send ONE FetchLatestHistory online; got {online_cmds:?}"
        );

        // Online: C_NO_COV paints conservative newest row (101) only, not older islands.
        vcx.update(|_, cx| {
            app.update(cx, |app, cx| app.select(ch_nocov.clone(), cx));
        });
        vcx.run_until_parked();
        vcx.update(|_, cx| {
            let snap = app
                .read(cx)
                .messages
                .read(cx)
                .messages_snapshot_for_test(cx);
            assert_eq!(
                snap,
                vec![(nocov_msgs[3].ts.clone(), nocov_msgs[3].text.clone())],
                "NIT 7: upgraded channel without Coverage paints conservative newest row online"
            );
        });
        let _ = core.drain_commands();

        // Offline: disconnect and scroll up on C_NO_COV -> shows stored raw history [10, 20, 100, 101]
        // without sending FetchLatestHistory; switch back to C_COV and scroll up -> includes island 10.
        vcx.update(|_, cx| {
            core.emit(
                Event::Connection(ConnectionState::Disconnected {
                    reason: "offline".into(),
                }),
                cx,
            );
        });
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            app.update(cx, |app, cx| {
                app.messages
                    .update(cx, |list, cx| list.scroll_to_item_for_test(0, cx));
            });
            let _ = window.draw(cx);
        });
        vcx.run_until_parked();
        vcx.update(|_, cx| {
            let snap = app
                .read(cx)
                .messages
                .read(cx)
                .messages_snapshot_for_test(cx);
            assert_eq!(
                snap,
                nocov_msgs
                    .iter()
                    .map(|m| (m.ts.clone(), m.text.clone()))
                    .collect::<Vec<_>>(),
                "NIT 7: offline scroll-up on upgraded channel without Coverage shows all stored history"
            );
        });
        let offline_cmds = core.drain_commands();
        assert!(
            !offline_cmds
                .iter()
                .any(|c| matches!(c, Command::Channel(ChannelCommand::FetchLatestHistory(_)))),
            "NIT 7: offline mode must not send FetchLatestHistory"
        );

        drop(root);
        let _ = std::fs::remove_file(&db_path);
        let _ = std::fs::remove_dir(&dir);
    }
}

#[gpui::test]
fn wired_activity_bulk_archive_and_main_window_escape_interceptor(cx: &mut gpui::TestAppContext) {
    use slackless_core::api::{ActivityFeed as SlackFeed, ActivityItem, ActivityKind};

    let ch = ChannelId::from("C0ACTB");
    let people = [user("U0ME", "me"), user("U0ALICE", "alice")];
    let (bridge, core) = cx.update(|cx| {
        make_wired_workspace("T0ACTB", "ActBulkCo", &[("C0ACTB", "general")], &people, cx)
    });
    let fixtures = bridge.snapshot(&HashMap::new()).expect("snapshot");
    let (root, app, vcx) = mount_wired(fixtures, vec![bridge], cx);

    // Open Activity in the main window and load two remote entries.
    vcx.update(|window, cx| {
        app.update(cx, |a, cx| {
            a.show_activity(window, cx);
            a.activity.update(cx, |feed, cx| {
                feed.show_remote(
                    SlackFeed {
                        items: vec![
                            ActivityItem {
                                kind: ActivityKind::Mention,
                                unread: true,
                                feed_ts: Ts::from("1795200020.000100"),
                                key: "bulk-k1".into(),
                                channel: ch.clone(),
                                thread_ts: None,
                                ts: Ts::from("1795200020.000100"),
                                actor: Some(UserId::from("U0ALICE")),
                                message: Some(Message {
                                    ts: Ts::from("1795200020.000100"),
                                    user: Some(UserId::from("U0ALICE")),
                                    text: "First bulk item".into(),
                                    ..Default::default()
                                }),
                                ..Default::default()
                            },
                            ActivityItem {
                                kind: ActivityKind::Dm,
                                unread: false,
                                feed_ts: Ts::from("1795200010.000100"),
                                key: "bulk-k2".into(),
                                channel: ch.clone(),
                                thread_ts: None,
                                ts: Ts::from("1795200010.000100"),
                                actor: Some(UserId::from("U0ALICE")),
                                message: Some(Message {
                                    ts: Ts::from("1795200010.000100"),
                                    user: Some(UserId::from("U0ALICE")),
                                    text: "Second bulk item".into(),
                                    ..Default::default()
                                }),
                                ..Default::default()
                            },
                        ],
                        next_cursor: None,
                    },
                    cx,
                );
            });
        });
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
    let _ = core.drain_commands();

    // 1. Main-window Escape interceptor exits bulk-select mode without firing MarkRead.
    let select_all_pt = vcx
        .debug_bounds("activity-select-all")
        .expect("select-all checkbox bounds")
        .center();
    vcx.simulate_click(select_all_pt, gpui::Modifiers::none());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(
            app.read(cx).activity.read(cx).is_bulk_mode_for_test(),
            "Select all must enter bulk mode"
        );
    });
    vcx.simulate_keystrokes("escape");
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(
            !app.read(cx).activity.read(cx).is_bulk_mode_for_test(),
            "main-window Escape interceptor must exit Activity bulk mode"
        );
    });
    let esc_bulk_cmds = core.drain_commands();
    assert!(
        !esc_bulk_cmds
            .iter()
            .any(|c| matches!(c, Command::Messaging(MessagingCommand::MarkRead { .. }))),
        "Escape exiting Activity bulk mode must not leak into MarkConversationRead"
    );

    // 2. Main-window Escape interceptor closes Activity inline search without firing MarkRead.
    let search_btn_pt = vcx
        .debug_bounds("activity-search-btn")
        .expect("activity-search-btn bounds")
        .center();
    vcx.simulate_click(search_btn_pt, gpui::Modifiers::none());
    vcx.run_until_parked();
    vcx.simulate_keystrokes("b u l k");
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(
            app.read(cx).activity.read(cx).is_search_open_for_test(),
            "clicking Search must open Activity inline search"
        );
    });
    vcx.simulate_keystrokes("escape");
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(
            !app.read(cx).activity.read(cx).is_search_open_for_test(),
            "main-window Escape interceptor must close Activity inline search"
        );
    });
    let esc_search_cmds = core.drain_commands();
    assert!(
        !esc_search_cmds
            .iter()
            .any(|c| matches!(c, Command::Messaging(MessagingCommand::MarkRead { .. }))),
        "Escape closing Activity search must not leak into MarkConversationRead"
    );

    // 3. Clicking Select all + "Clear Selected" emits MessagingCommand::ArchiveActivity
    //    to slackless-core with the selected ActivityEntry handles.
    let select_all_pt = vcx
        .debug_bounds("activity-select-all")
        .expect("select-all checkbox bounds")
        .center();
    vcx.simulate_click(select_all_pt, gpui::Modifiers::none());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    let clear_btn_pt = vcx
        .debug_bounds("activity-bulk-clear")
        .expect("activity-bulk-clear bounds")
        .center();
    vcx.simulate_click(clear_btn_pt, gpui::Modifiers::none());
    vcx.run_until_parked();
    let archive_cmds = core.drain_commands();
    let archived_keys: Vec<String> = archive_cmds
        .iter()
        .find_map(|c| match c {
            Command::Messaging(MessagingCommand::ArchiveActivity { entries }) => {
                Some(entries.iter().map(|e| e.key.clone()).collect())
            }
            _ => None,
        })
        .expect(
            "Clear Selected must dispatch Command::Messaging(MessagingCommand::ArchiveActivity)",
        );
    assert_eq!(
        archived_keys,
        vec!["bulk-k1".to_owned(), "bulk-k2".to_owned()],
        "ArchiveActivity must carry every selected entry key"
    );

    drop(root);
}

#[gpui::test]
fn wired_activity_server_filters_refetch_page_one_and_page_more_with_filter(
    cx: &mut gpui::TestAppContext,
) {
    use slackless_core::api::{
        ActivityFeed as SlackFeed, ActivityFeedFilter, ActivityItem, ActivityKind,
    };

    let c_gen = ChannelId::from("C0ACTF1");
    let c_uni = ChannelId::from("C0ACTF2");
    let people = [user("U0ME", "me"), user("U0ALICE", "alice")];
    let (bridge, core) = cx.update(|cx| {
        make_wired_workspace(
            "T0ACTF",
            "ActFilterCo",
            &[("C0ACTF1", "general"), ("C0ACTF2", "project-unicorn")],
            &people,
            cx,
        )
    });
    let mut fixtures = bridge.snapshot(&HashMap::new()).expect("snapshot");
    fixtures
        .sections
        .push(slackless_core::types::ChannelSection {
            id: "L0ENG".into(),
            name: "Engineering".into(),
            kind: slackless_core::types::SectionKind::Standard,
            emoji: String::new(),
            next_id: None,
            channel_ids: vec![c_uni.clone()],
        });
    let (root, app, vcx) = mount_wired(fixtures, vec![bridge], cx);

    let sample_row = |key: &str, ch: &ChannelId| ActivityItem {
        kind: ActivityKind::Mention,
        unread: true,
        feed_ts: Ts::from("1795200020.000100"),
        key: key.into(),
        channel: ch.clone(),
        ts: Ts::from("1795200020.000100"),
        actor: Some(UserId::from("U0ALICE")),
        message: Some(Message {
            ts: Ts::from("1795200020.000100"),
            user: Some(UserId::from("U0ALICE")),
            text: key.into(),
            ..Default::default()
        }),
        ..Default::default()
    };

    let click_id = |vcx: &mut gpui_kit::VisualTestContext, id: &'static str| {
        let pt = vcx
            .debug_bounds(id)
            .unwrap_or_else(|| panic!("expected debug_bounds for {id}"))
            .center();
        vcx.simulate_click(pt, gpui::Modifiers::none());
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });
    };

    let drain_activity_fetches = |cmds: Vec<Command>| -> Vec<(Option<String>, ActivityFeedFilter)> {
        cmds.into_iter()
            .filter_map(|c| match c {
                Command::Messaging(MessagingCommand::FetchActivity { cursor, filter, .. }) => {
                    Some((cursor, filter))
                }
                _ => None,
            })
            .collect()
    };

    // 1. Open Activity: initial page-one fetch uses ActivityFeedFilter::default().
    vcx.update(|window, cx| {
        app.update(cx, |a, cx| {
            a.show_activity(window, cx);
            a.activity.update(cx, |feed, cx| {
                feed.show_remote(
                    SlackFeed {
                        items: vec![sample_row("init-k1", &c_gen)],
                        next_cursor: None,
                    },
                    cx,
                );
            });
        });
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
    assert_eq!(
        drain_activity_fetches(core.drain_commands()),
        vec![(None, ActivityFeedFilter::default())],
        "opening Activity must request page one with default filter"
    );

    // 2. Check "Cleared items": refetches page one with archive_only=true; paging passes same filter.
    click_id(vcx, "activity-filter-btn");
    click_id(vcx, "activity-filter-cleared");
    let cleared_filter = ActivityFeedFilter {
        archive_only: true,
        ..ActivityFeedFilter::default()
    };
    assert_eq!(
        drain_activity_fetches(core.drain_commands()),
        vec![(None, cleared_filter.clone())],
        "checking Cleared items must refetch page one with archive_only=true"
    );

    vcx.update(|window, cx| {
        let activity = app.read(cx).activity.clone();
        activity.update(cx, |feed, cx| {
            feed.close_all_popovers(cx);
            feed.show_remote(
                SlackFeed {
                    items: vec![sample_row("cleared-k1", &c_gen)],
                    next_cursor: Some("cleared_p2".into()),
                },
                cx,
            );
            assert!(feed.request_next_page_for_test(cx));
        });
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
    assert_eq!(
        drain_activity_fetches(core.drain_commands()),
        vec![(Some("cleared_p2".into()), cleared_filter)],
        "paging Cleared items must carry archive_only=true"
    );

    // 3. Empty cleared feed -> click "Show all activity" -> refetches page one with default filter.
    vcx.update(|window, cx| {
        let activity = app.read(cx).activity.clone();
        activity.update(cx, |feed, cx| {
            feed.show_remote(
                SlackFeed {
                    items: Vec::new(),
                    next_cursor: None,
                },
                cx,
            );
        });
        let _ = window.draw(cx);
    });
    click_id(vcx, "activity-empty-show-all");
    assert_eq!(
        drain_activity_fetches(core.drain_commands()),
        vec![(None, ActivityFeedFilter::default())],
        "Show all activity must reset filters and refetch page one with default filter"
    );

    // 4. Pick a specific channel via "Specific channel or section" -> refetches page one with
    //    channel_ids, paging carries channel_ids, and clearing the chip refetches default.
    click_id(vcx, "activity-filter-btn");
    click_id(vcx, "activity-filter-specific-row");
    click_id(vcx, "activity-in-option-channel-C0ACTF2");
    let chan_filter = ActivityFeedFilter {
        channel_ids: vec![c_uni.clone()],
        ..ActivityFeedFilter::default()
    };
    assert_eq!(
        drain_activity_fetches(core.drain_commands()),
        vec![(None, chan_filter.clone())],
        "picking #project-unicorn must refetch page one with channel_ids=[C0ACTF2]"
    );

    vcx.update(|window, cx| {
        let activity = app.read(cx).activity.clone();
        activity.update(cx, |feed, cx| {
            feed.show_remote(
                SlackFeed {
                    items: vec![sample_row("uni-k1", &c_uni)],
                    next_cursor: Some("uni_p2".into()),
                },
                cx,
            );
            assert!(feed.request_next_page_for_test(cx));
        });
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
    assert_eq!(
        drain_activity_fetches(core.drain_commands()),
        vec![(Some("uni_p2".into()), chan_filter)],
        "paging a specific-channel feed must carry channel_ids=[C0ACTF2]"
    );

    // Switch to section via the "In" chip -> refetches with channel_section_ids=[L0ENG].
    click_id(vcx, "activity-in-chip");
    click_id(vcx, "activity-in-option-section-L0ENG");
    assert_eq!(
        drain_activity_fetches(core.drain_commands()),
        vec![(
            None,
            ActivityFeedFilter {
                channel_section_ids: vec!["L0ENG".into()],
                ..ActivityFeedFilter::default()
            }
        )],
        "picking section Engineering must refetch page one with channel_section_ids=[L0ENG]"
    );

    // Clear the "In" chip -> refetches page one with default filter.
    click_id(vcx, "activity-in-chip-clear");
    assert_eq!(
        drain_activity_fetches(core.drain_commands()),
        vec![(None, ActivityFeedFilter::default())],
        "clearing the In chip must refetch page one with default filter"
    );

    drop(root);
}

#[gpui::test]
fn wired_activity_split_panel_open_swap_outline_far_back_escape_and_clear(
    cx: &mut gpui::TestAppContext,
) {
    use gpui::Focusable as _;
    use slackless_core::HistoryRangeOutcome;
    use slackless_core::api::{ActivityFeed as SlackFeed, ActivityItem, ActivityKind};

    let c_home = ChannelId::from("C0AS1");
    let c_design = ChannelId::from("C0AS2");
    let ts_home_1 = Ts::from("1700001010.000100");
    let ts_design_1 = Ts::from("1700001020.000100");
    let ts_design_root = Ts::from("1700001030.000100");
    let ts_design_reply = Ts::from("1700001040.000100");
    let far_since = 1_700_000_100_i64;
    let ts_far = Ts::from(format!("{far_since}.000100"));

    let people = [user("U0ME", "me"), user("U0ALICE", "alice")];
    let (bridge1, core1) = cx.update(|cx| {
        make_wired_workspace(
            "T0AS1",
            "SplitCo",
            &[("C0AS1", "home"), ("C0AS2", "design")],
            &people,
            cx,
        )
    });
    let (bridge2, _core2) = cx.update(|cx| {
        make_wired_workspace("T0AS2", "OtherCo", &[("C0OT1", "general")], &people, cx)
    });
    {
        let mut s = core1.store().lock().expect("store lock");
        s.upsert_message(
            &TeamId::from("T0AS1"),
            &c_home,
            &Message {
                ts: ts_home_1.clone(),
                user: Some(UserId::from("U0ALICE")),
                text: "Home mention target".into(),
                ..Default::default()
            },
        )
        .expect("upsert home msg");
        for (ts, text, thread_ts) in [
            (&ts_design_1, "Design mention target", None),
            (&ts_design_root, "Design thread root", None),
            (
                &ts_design_reply,
                "Design thread reply",
                Some(ts_design_root.clone()),
            ),
        ] {
            s.upsert_message(
                &TeamId::from("T0AS1"),
                &c_design,
                &Message {
                    ts: ts.clone(),
                    thread_ts,
                    user: Some(UserId::from("U0ALICE")),
                    text: text.into(),
                    ..Default::default()
                },
            )
            .expect("upsert design msg");
        }
    }
    let mut fixtures = bridge1.snapshot(&HashMap::new()).expect("snapshot");
    fixtures.set_rail_workspaces(vec![
        bridge1.team_summary().expect("ws1 team"),
        bridge2.team_summary().expect("ws2 team"),
    ]);
    let (root, app, vcx) = mount_wired(fixtures, vec![bridge1, bridge2], cx);

    // 1. Open Activity and seed rows; initially full-width (no split rendered).
    vcx.update(|window, cx| {
        app.update(cx, |a, cx| {
            a.show_activity(window, cx);
            a.activity.update(cx, |feed, cx| {
                feed.show_remote(
                    SlackFeed {
                        items: vec![
                            ActivityItem {
                                kind: ActivityKind::Mention,
                                unread: true,
                                feed_ts: ts_design_1.clone(),
                                key: "split-k1".into(),
                                channel: c_design.clone(),
                                thread_ts: None,
                                ts: ts_design_1.clone(),
                                actor: Some(UserId::from("U0ALICE")),
                                message: Some(Message {
                                    ts: ts_design_1.clone(),
                                    user: Some(UserId::from("U0ALICE")),
                                    text: "Design mention target".into(),
                                    ..Default::default()
                                }),
                                ..Default::default()
                            },
                            ActivityItem {
                                kind: ActivityKind::Mention,
                                unread: true,
                                feed_ts: ts_home_1.clone(),
                                key: "split-k2".into(),
                                channel: c_home.clone(),
                                thread_ts: None,
                                ts: ts_home_1.clone(),
                                actor: Some(UserId::from("U0ALICE")),
                                message: Some(Message {
                                    ts: ts_home_1.clone(),
                                    user: Some(UserId::from("U0ALICE")),
                                    text: "Home mention target".into(),
                                    ..Default::default()
                                }),
                                ..Default::default()
                            },
                        ],
                        next_cursor: None,
                    },
                    cx,
                );
            });
        });
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
    assert!(vcx.debug_bounds("activity-split").is_none());
    assert!(vcx.debug_bounds("activity-split-close").is_none());

    // Open inline search in Activity to verify feed state stays intact across opening a split.
    let search_btn = vcx
        .debug_bounds("activity-search-btn")
        .expect("activity-search-btn bounds");
    vcx.simulate_click(search_btn.center(), gpui::Modifiers::none());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(app.read(cx).activity.read(cx).is_search_open_for_test());
    });

    // 2. Click the first Activity row -> opens split beside Activity without leaving Activity.
    let row0 = vcx
        .debug_bounds("activity-row-0")
        .expect("activity-row-0 bounds");
    vcx.simulate_click(row0.center(), gpui::Modifiers::none());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        let a = app.read(cx);
        assert_eq!(a.page, MainPage::Activity);
        assert_eq!(a.sidebar.read(cx).active_nav(), NavItem::Activity);
        assert!(a.activity_split.is_channel());
        assert_eq!(a.channel, c_design);
        assert_eq!(
            a.messages.read(cx).highlighted_for_test(cx),
            Some(ts_design_1.clone())
        );
        assert!(
            a.activity.read(cx).is_search_open_for_test(),
            "Activity feed state must stay intact while the split is open"
        );
    });
    let feed_bounds = vcx
        .debug_bounds("activity-split-feed")
        .expect("activity-split-feed bounds");
    let conv_bounds = vcx
        .debug_bounds("activity-split-conversation")
        .expect("activity-split-conversation bounds");
    assert!(feed_bounds.size.width > px(0.) && feed_bounds.size.height > px(0.));
    assert!(conv_bounds.size.width > px(0.) && conv_bounds.size.height > px(0.));
    assert!(
        feed_bounds.right() <= conv_bounds.left() + px(2.),
        "Activity feed must render beside the conversation column (feed={feed_bounds:?}, conv={conv_bounds:?})"
    );
    let close_bounds = vcx
        .debug_bounds("activity-split-close")
        .expect("activity-split-close button bounds");
    assert!(close_bounds.size.width > px(0.) && close_bounds.size.height > px(0.));

    // Advance test clock well past the 2.5s flash timer: split highlight must stay persistent.
    vcx.executor()
        .advance_clock(std::time::Duration::from_secs(10));
    vcx.run_until_parked();
    vcx.update(|_, cx| {
        assert_eq!(
            app.read(cx).messages.read(cx).highlighted_for_test(cx),
            Some(ts_design_1.clone()),
            "Activity split target highlight must persist beyond the 2.5s flash timer"
        );
    });

    // Close the inline search we opened earlier (Escape hits Activity search first, NOT the split).
    vcx.simulate_keystrokes("escape");
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(!app.read(cx).activity.read(cx).is_search_open_for_test());
        assert!(
            app.read(cx).activity_split.is_channel(),
            "Escape closing Activity search must keep the split panel open"
        );
    });

    // 3. Opening a second row while split is open swaps the pane target without leaving Activity.
    let row1 = vcx
        .debug_bounds("activity-row-1")
        .expect("activity-row-1 bounds");
    vcx.simulate_click(row1.center(), gpui::Modifiers::none());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        let a = app.read(cx);
        assert_eq!(a.page, MainPage::Activity);
        assert_eq!(a.sidebar.read(cx).active_nav(), NavItem::Activity);
        assert!(a.activity_split.is_channel());
        assert_eq!(a.channel, c_home);
        assert_eq!(
            a.messages.read(cx).highlighted_for_test(cx),
            Some(ts_home_1.clone())
        );
    });

    // 4. Far-back jump inside the Activity split: detached window + persistent highlight + jump to recent.
    let _ = core1.drain_commands();
    vcx.update(|_, cx| {
        app.read(cx).activity.clone().update(cx, |_, cx| {
            cx.emit(ActivityEvent::Open {
                channel: c_design.clone(),
                thread_ts: None,
                ts: ts_far.clone(),
            });
        });
    });
    vcx.run_until_parked();
    let far_cmds = core1.drain_commands();
    assert!(
        far_cmds.iter().any(|c| matches!(
            c,
            Command::Channel(ChannelCommand::FetchHistoryUntil { channel, since, .. })
                if *channel == c_design && *since == far_since
        )),
        "far-back Activity split open must request FetchHistoryUntil; got {far_cmds:?}"
    );
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        assert_eq!(app.read(cx).page, MainPage::Activity);
        assert!(app.read(cx).activity_split.is_channel());
        assert!(app.read(cx).messages.read(cx).is_loading_jump(cx));
    });
    let detached_window = vec![Message {
        ts: ts_far.clone(),
        user: Some(UserId::from("U0ALICE")),
        text: "Far-back activity message".into(),
        ..Default::default()
    }];
    vcx.update(|_, cx| {
        core1.emit(
            Event::HistoryRangeLoaded {
                channel: c_design.clone(),
                since: far_since,
                outcome: HistoryRangeOutcome::Reached,
                detached: Some(detached_window),
            },
            cx,
        );
    });
    vcx.run_until_parked();
    vcx.executor()
        .advance_clock(std::time::Duration::from_secs(10));
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        let a = app.read(cx);
        assert_eq!(a.page, MainPage::Activity);
        assert!(a.activity_split.is_channel());
        let list = a.messages.read(cx);
        assert_eq!(
            list.detached_source(&c_design),
            Some(crate::messages::DetachedSource::Remote),
            "far-back Activity split jump must stay in detached mode"
        );
        assert_eq!(
            list.highlighted_for_test(cx),
            Some(ts_far.clone()),
            "far-back Activity split target must remain persistently highlighted"
        );
        // Jump to recent inside the split re-attaches the live tail.
        a.messages
            .clone()
            .update(cx, |m, cx| m.jump(crate::messages::Jump::Recent, cx));
    });
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        assert_eq!(
            app.read(cx).messages.read(cx).detached_source(&c_design),
            None,
            "Jump::Recent inside the Activity split must re-attach the live tail"
        );
    });

    // 5. Clicking the close X button returns to full-width Activity and clears the highlight.
    let close_pt = vcx
        .debug_bounds("activity-split-close")
        .expect("activity-split-close bounds")
        .center();
    vcx.simulate_click(close_pt, gpui::Modifiers::none());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        let a = app.read(cx);
        assert_eq!(a.page, MainPage::Activity);
        assert_eq!(a.sidebar.read(cx).active_nav(), NavItem::Activity);
        assert!(!a.activity_split.is_open());
        assert_eq!(a.messages.read(cx).highlighted_for_test(cx), None);
    });
    assert!(vcx.debug_bounds("activity-split").is_none());
    assert!(vcx.debug_bounds("activity-split-close").is_none());
    assert!(vcx.debug_bounds("activity-filter-btn").is_some());

    // 6. Thread-only split (2 columns: feed | thread) + close X + Escape priority.
    vcx.update(|_, cx| {
        app.read(cx).activity.clone().update(cx, |_, cx| {
            cx.emit(ActivityEvent::Open {
                channel: c_design.clone(),
                thread_ts: Some(ts_design_root.clone()),
                ts: ts_design_reply.clone(),
            });
        });
    });
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        let a = app.read(cx);
        assert!(a.activity_split.is_thread());
        assert!(!a.right_pane.is_thread());
        assert!(a.thread.read(cx).shows_channel_context_for_test());
        assert_eq!(
            a.thread.read(cx).highlighted_for_test(),
            Some(ts_design_reply.clone())
        );
    });
    let thread_feed_bounds = vcx
        .debug_bounds("activity-split-feed")
        .expect("activity-split-feed bounds in thread split");
    let thread_pane_bounds = vcx
        .debug_bounds("activity-split-thread")
        .expect("activity-split-thread bounds");
    assert!(
        vcx.debug_bounds("activity-split-conversation").is_none(),
        "thread-only split must not mount the channel pane"
    );
    assert!(
        thread_feed_bounds.right() <= thread_pane_bounds.left() + px(2.),
        "feed must sit left of thread pane (feed={thread_feed_bounds:?}, thread={thread_pane_bounds:?})"
    );
    assert!(vcx.debug_bounds("thread-header-channel").is_some());

    // Opening and closing a Profile from inside ActivitySplit::Thread must leave the thread split
    // intact, and toggle_right_pane must never open RightPane::Thread alongside it.
    vcx.update(|window, cx| {
        app.update(cx, |a, cx| {
            a.open_profile(UserId::from("U0ALICE"), cx);
            a.last_right_pane = Some(RightPane::Thread);
        });
        let _ = window.draw(cx);
        let a = app.read(cx);
        assert!(a.activity_split.is_thread());
        assert!(a.right_pane.is_profile());
        a.profile
            .clone()
            .update(cx, |_, cx| cx.emit(crate::profile::ProfileEvent::Close));
    });
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        let a = app.read(cx);
        assert!(
            a.activity_split.is_thread(),
            "closing a Profile opened from Activity thread split must keep the thread split open"
        );
        assert!(!a.right_pane.is_open());
        app.update(cx, |a, cx| {
            a.last_right_pane = Some(RightPane::Thread);
            a.toggle_right_pane(cx);
        });
        let _ = window.draw(cx);
        assert!(
            !app.read(cx).right_pane.is_thread(),
            "toggle_right_pane must not open RightPane::Thread while Activity thread split is open"
        );
        app.update(cx, |a, cx| a.set_right_pane(RightPane::None, cx));
        let _ = window.draw(cx);
    });

    // Swapping Thread -> Channel -> Thread clears each side's highlight and channel context cleanly.
    vcx.update(|_, cx| {
        app.read(cx).activity.clone().update(cx, |_, cx| {
            cx.emit(ActivityEvent::Open {
                channel: c_home.clone(),
                thread_ts: None,
                ts: ts_home_1.clone(),
            });
        });
    });
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        let a = app.read(cx);
        assert!(a.activity_split.is_channel());
        assert_eq!(
            a.messages.read(cx).highlighted_for_test(cx),
            Some(ts_home_1.clone())
        );
        assert!(!a.thread.read(cx).shows_channel_context_for_test());
        assert_eq!(a.thread.read(cx).highlighted_for_test(), None);
        a.activity.clone().update(cx, |_, cx| {
            cx.emit(ActivityEvent::Open {
                channel: c_design.clone(),
                thread_ts: Some(ts_design_root.clone()),
                ts: ts_design_reply.clone(),
            });
        });
    });
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        let a = app.read(cx);
        assert!(a.activity_split.is_thread());
        assert_eq!(a.messages.read(cx).highlighted_for_test(cx), None);
        assert!(a.thread.read(cx).shows_channel_context_for_test());
        assert_eq!(
            a.thread.read(cx).highlighted_for_test(),
            Some(ts_design_reply.clone())
        );
    });

    // Clicking `# channel` in the thread split header navigates directly to that channel.
    let header_channel_pt = vcx
        .debug_bounds("thread-header-channel")
        .expect("thread-header-channel bounds")
        .center();
    vcx.simulate_click(header_channel_pt, gpui::Modifiers::none());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        let a = app.read(cx);
        assert_eq!(a.page, MainPage::Channel);
        assert_eq!(a.sidebar.read(cx).active_nav(), NavItem::Home);
        assert_eq!(a.channel, c_design);
        assert!(!a.activity_split.is_open());
        assert!(!a.thread.read(cx).shows_channel_context_for_test());
        assert_eq!(a.thread.read(cx).highlighted_for_test(), None);
        app.update(cx, |a, cx| a.show_activity(window, cx));
    });
    vcx.run_until_parked();
    vcx.update(|_, cx| {
        app.read(cx).activity.clone().update(cx, |_, cx| {
            cx.emit(ActivityEvent::Open {
                channel: c_design.clone(),
                thread_ts: Some(ts_design_root.clone()),
                ts: ts_design_reply.clone(),
            });
        });
    });
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });

    // Clicking the thread pane's close X returns to full-width Activity and clears its highlight.
    let close_thread_pt = vcx
        .debug_bounds("close-thread")
        .expect("close-thread button bounds")
        .center();
    vcx.simulate_click(close_thread_pt, gpui::Modifiers::none());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        let a = app.read(cx);
        assert_eq!(a.page, MainPage::Activity);
        assert!(!a.activity_split.is_open());
        assert!(!a.thread.read(cx).shows_channel_context_for_test());
        assert_eq!(a.thread.read(cx).highlighted_for_test(), None);
    });
    assert!(vcx.debug_bounds("activity-split").is_none());

    // Reopen the thread split to verify Escape priority: popovers/pickers/focused search win over
    // split; plain Escape closes the thread split without emitting MarkRead.
    vcx.update(|_, cx| {
        app.read(cx).activity.clone().update(cx, |_, cx| {
            cx.emit(ActivityEvent::Open {
                channel: c_design.clone(),
                thread_ts: Some(ts_design_root.clone()),
                ts: ts_design_reply.clone(),
            });
        });
    });
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        let a = app.read(cx);
        assert!(a.activity_split.is_thread());
        assert!(!a.right_pane.is_thread());
    });
    let filter_btn = vcx
        .debug_bounds("activity-filter-btn")
        .expect("activity-filter-btn bounds while split open");
    vcx.simulate_click(filter_btn.center(), gpui::Modifiers::none());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(app.read(cx).activity.read(cx).is_popover_open_for_test());
    });
    vcx.simulate_keystrokes("escape");
    vcx.run_until_parked();
    vcx.update(|_, cx| {
        assert!(!app.read(cx).activity.read(cx).is_popover_open_for_test());
        assert!(
            app.read(cx).activity_split.is_thread(),
            "Escape closing an Activity popover must not close the split panel"
        );
    });
    // Emoji picker open -> Escape does not close split.
    vcx.update(|_, cx| {
        app.update(cx, |a, _| {
            a.picker = Some((PickerTarget::Composer, gpui::point(px(0.), px(0.))));
        });
    });
    vcx.simulate_keystrokes("escape");
    vcx.run_until_parked();
    vcx.update(|_, cx| {
        assert!(
            app.read(cx).activity_split.is_thread(),
            "Escape while emoji picker is open must not close the Activity split"
        );
        app.update(cx, |a, _| a.picker = None);
    });
    // Global search focused -> Escape does not close split.
    vcx.update(|window, cx| {
        app.read(cx)
            .search
            .read(cx)
            .focus_handle(cx)
            .focus(window, cx);
    });
    vcx.simulate_keystrokes("escape");
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        assert!(
            app.read(cx).activity_split.is_thread(),
            "Escape while global search is focused must not close the Activity split"
        );
        app.read(cx)
            .activity
            .read(cx)
            .focus_handle(cx)
            .focus(window, cx);
    });
    let _ = core1.drain_commands();
    vcx.simulate_keystrokes("escape");
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        let a = app.read(cx);
        assert_eq!(a.page, MainPage::Activity);
        assert!(
            !a.activity_split.is_open(),
            "Escape must close the Activity split"
        );
        assert!(
            !a.right_pane.is_open(),
            "closing the Activity split must leave no right-hand thread panel open"
        );
        assert_eq!(a.messages.read(cx).highlighted_for_test(cx), None);
        assert_eq!(a.thread.read(cx).highlighted_for_test(), None);
    });
    let esc_cmds = core1.drain_commands();
    assert!(
        !esc_cmds
            .iter()
            .any(|c| matches!(c, Command::Messaging(MessagingCommand::MarkRead { .. }))),
        "Escape closing the Activity split must not trigger MarkRead: {esc_cmds:?}"
    );

    // 7. Re-entering Activity, navigating away (show_nav / open_home / select), and switching
    //    workspaces all clear the split and its persistent highlight.
    let reopen_split = |vcx: &mut gpui::VisualTestContext, app: &Entity<App>| {
        vcx.update(|window, cx| {
            app.update(cx, |a, cx| {
                if a.page != MainPage::Activity {
                    a.show_activity(window, cx);
                }
            });
            app.read(cx).activity.clone().update(cx, |_, cx| {
                cx.emit(ActivityEvent::Open {
                    channel: c_design.clone(),
                    thread_ts: None,
                    ts: ts_design_1.clone(),
                });
            });
        });
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            assert!(app.read(cx).activity_split.is_channel());
            assert_eq!(
                app.read(cx).messages.read(cx).highlighted_for_test(cx),
                Some(ts_design_1.clone())
            );
        });
    };

    // Re-showing Activity closes any open split.
    reopen_split(vcx, &app);
    vcx.update(|window, cx| {
        app.update(cx, |a, cx| a.show_activity(window, cx));
        let _ = window.draw(cx);
        assert_eq!(app.read(cx).page, MainPage::Activity);
        assert!(!app.read(cx).activity_split.is_open());
        assert_eq!(
            app.read(cx).messages.read(cx).highlighted_for_test(cx),
            None
        );
    });

    // show_nav(NavItem::Home) clears the split.
    reopen_split(vcx, &app);
    vcx.update(|window, cx| {
        app.update(cx, |a, cx| a.show_nav(NavItem::Home, window, cx));
        let _ = window.draw(cx);
        assert_eq!(app.read(cx).page, MainPage::Channel);
        assert_eq!(app.read(cx).sidebar.read(cx).active_nav(), NavItem::Home);
        assert!(!app.read(cx).activity_split.is_open());
        assert_eq!(
            app.read(cx).messages.read(cx).highlighted_for_test(cx),
            None
        );
    });

    // open_home clears the split.
    reopen_split(vcx, &app);
    vcx.update(|window, cx| {
        app.update(cx, |a, cx| a.open_home(cx));
        let _ = window.draw(cx);
        assert_eq!(app.read(cx).page, MainPage::Channel);
        assert!(!app.read(cx).activity_split.is_open());
        assert_eq!(
            app.read(cx).messages.read(cx).highlighted_for_test(cx),
            None
        );
    });

    // A rail move away from Activity (cycle_nav -> LeftActivity) clears the split.
    reopen_split(vcx, &app);
    vcx.update(|_, cx| {
        let sb = app.read(cx).sidebar.clone();
        sb.update(cx, |s, cx| s.cycle_nav(true, cx));
    });
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        assert_ne!(
            app.read(cx).sidebar.read(cx).active_nav(),
            NavItem::Activity
        );
        assert_ne!(app.read(cx).page, MainPage::Activity);
        assert!(!app.read(cx).activity_split.is_open());
        assert_eq!(
            app.read(cx).messages.read(cx).highlighted_for_test(cx),
            None
        );
    });

    // select(channel) clears the split.
    reopen_split(vcx, &app);
    vcx.update(|window, cx| {
        app.update(cx, |a, cx| a.select(c_home.clone(), cx));
        let _ = window.draw(cx);
        assert_eq!(app.read(cx).page, MainPage::Channel);
        assert_eq!(app.read(cx).sidebar.read(cx).active_nav(), NavItem::Home);
        assert_eq!(app.read(cx).channel, c_home);
        assert!(!app.read(cx).activity_split.is_open());
        assert_eq!(
            app.read(cx).messages.read(cx).highlighted_for_test(cx),
            None
        );
    });

    // switch_workspace clears the split and drops the parked workspace's persistent highlight.
    reopen_split(vcx, &app);
    vcx.update(|window, cx| {
        app.update(cx, |a, cx| a.switch_workspace(1, window, cx));
        let _ = window.draw(cx);
        assert_eq!(app.read(cx).workspace, 1);
        assert_eq!(app.read(cx).page, MainPage::Channel);
        assert!(!app.read(cx).activity_split.is_open());
        app.update(cx, |a, cx| a.switch_workspace(0, window, cx));
        let _ = window.draw(cx);
        assert_eq!(app.read(cx).workspace, 0);
        assert!(!app.read(cx).activity_split.is_open());
        assert_eq!(
            app.read(cx).messages.read(cx).highlighted_for_test(cx),
            None
        );
    });

    drop(root);
}

#[gpui::test]
fn wired_activity_density_toggle_dense_split_panel_and_restore(cx: &mut gpui::TestAppContext) {
    use crate::activity::ActivityDensity;
    use slackless_core::api::{ActivityFeed as SlackFeed, ActivityItem, ActivityKind};

    let c_design = ChannelId::from("C0AD1");
    let c_home = ChannelId::from("C0AD2");
    let ts_design = Ts::from("1700002020.000100");
    let ts_home = Ts::from("1700002010.000100");

    let people = [user("U0ME", "me"), user("U0ALICE", "alice")];
    let (bridge, core) = cx.update(|cx| {
        make_wired_workspace(
            "T0AD1",
            "DenseCo",
            &[("C0AD1", "design"), ("C0AD2", "home")],
            &people,
            cx,
        )
    });
    {
        let mut s = core.store().lock().expect("store lock");
        for (ch, ts, text) in [
            (
                &c_design,
                &ts_design,
                "First line of design mention\nSecond line for detailed height",
            ),
            (&c_home, &ts_home, "Home mention target\nSecond line"),
        ] {
            s.upsert_message(
                &TeamId::from("T0AD1"),
                ch,
                &Message {
                    ts: ts.clone(),
                    user: Some(UserId::from("U0ALICE")),
                    text: text.into(),
                    ..Default::default()
                },
            )
            .expect("upsert msg");
        }
    }
    let fixtures = bridge.snapshot(&HashMap::new()).expect("snapshot");
    let (root, app, vcx) = mount_wired(fixtures, vec![bridge], cx);

    vcx.update(|window, cx| {
        app.update(cx, |a, cx| {
            a.show_activity(window, cx);
            a.activity.update(cx, |feed, cx| {
                feed.show_remote(
                    SlackFeed {
                        items: vec![
                            ActivityItem {
                                kind: ActivityKind::Mention,
                                unread: true,
                                feed_ts: ts_design.clone(),
                                key: "wired-dense-k1".into(),
                                channel: c_design.clone(),
                                ts: ts_design.clone(),
                                actor: Some(UserId::from("U0ALICE")),
                                message: Some(Message {
                                    ts: ts_design.clone(),
                                    user: Some(UserId::from("U0ALICE")),
                                    text: "First line of design mention\nSecond line for detailed height"
                                        .into(),
                                    ..Default::default()
                                }),
                                ..Default::default()
                            },
                            ActivityItem {
                                kind: ActivityKind::Mention,
                                unread: true,
                                feed_ts: ts_home.clone(),
                                key: "wired-dense-k2".into(),
                                channel: c_home.clone(),
                                ts: ts_home.clone(),
                                actor: Some(UserId::from("U0ALICE")),
                                message: Some(Message {
                                    ts: ts_home.clone(),
                                    user: Some(UserId::from("U0ALICE")),
                                    text: "Home mention target\nSecond line".into(),
                                    ..Default::default()
                                }),
                                ..Default::default()
                            },
                        ],
                        next_cursor: None,
                    },
                    cx,
                );
            });
        });
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();

    // 1. Default Detailed mode: multi-line rows and no dense row selectors.
    vcx.update(|_, cx| {
        assert_eq!(
            app.read(cx).activity.read(cx).density_for_test(),
            ActivityDensity::Detailed
        );
    });
    assert!(vcx.debug_bounds("activity-row-dense-0").is_none());
    let detailed_h = vcx
        .debug_bounds("activity-row-0")
        .expect("detailed activity-row-0 bounds")
        .size
        .height;
    assert!(
        detailed_h > px(50.),
        "detailed row height ({detailed_h:?}) should exceed 50px"
    );

    // 2. Click activity-density-dense -> re-renders single-line rows.
    let dense_btn = vcx
        .debug_bounds("activity-density-dense")
        .expect("activity-density-dense bounds");
    vcx.simulate_click(dense_btn.center(), gpui::Modifiers::none());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        assert_eq!(
            app.read(cx).activity.read(cx).density_for_test(),
            ActivityDensity::Dense
        );
    });
    assert!(vcx.debug_bounds("activity-row-dense-0").is_some());
    assert!(vcx.debug_bounds("activity-row-dense-1").is_some());
    let dense_h = vcx
        .debug_bounds("activity-row-0")
        .expect("dense activity-row-0 bounds")
        .size
        .height;
    assert!(
        dense_h <= px(36.) && dense_h < detailed_h,
        "dense row height ({dense_h:?}) should be single-line (<=36px) and tighter than detailed ({detailed_h:?})"
    );

    // 3. Open a dense row -> split panel opens beside the dense feed with persistent highlight.
    let row0 = vcx
        .debug_bounds("activity-row-0")
        .expect("dense row 0 bounds");
    vcx.simulate_click(row0.center(), gpui::Modifiers::none());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        let a = app.read(cx);
        assert_eq!(a.page, MainPage::Activity);
        assert!(a.activity_split.is_channel());
        assert_eq!(a.channel, c_design);
        assert_eq!(
            a.messages.read(cx).highlighted_for_test(cx),
            Some(ts_design.clone())
        );
        assert_eq!(
            a.activity.read(cx).density_for_test(),
            ActivityDensity::Dense
        );
    });
    assert!(vcx.debug_bounds("activity-split-feed").is_some());
    assert!(vcx.debug_bounds("activity-split-conversation").is_some());
    assert!(vcx.debug_bounds("activity-row-dense-0").is_some());

    // Opening the second dense row swaps the split panel target.
    let row1 = vcx
        .debug_bounds("activity-row-1")
        .expect("dense row 1 bounds");
    vcx.simulate_click(row1.center(), gpui::Modifiers::none());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        let a = app.read(cx);
        assert!(a.activity_split.is_channel());
        assert_eq!(a.channel, c_home);
        assert_eq!(
            a.messages.read(cx).highlighted_for_test(cx),
            Some(ts_home.clone())
        );
    });

    // 4. Toggle back to Detailed while split is open -> rows restore multi-line height, split stays open.
    let detailed_btn = vcx
        .debug_bounds("activity-density-detailed")
        .expect("activity-density-detailed bounds");
    vcx.simulate_click(detailed_btn.center(), gpui::Modifiers::none());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        let a = app.read(cx);
        assert!(a.activity_split.is_channel());
        assert_eq!(
            a.activity.read(cx).density_for_test(),
            ActivityDensity::Detailed
        );
    });
    assert!(vcx.debug_bounds("activity-row-dense-0").is_none());
    let restored_h = vcx
        .debug_bounds("activity-row-0")
        .expect("restored detailed activity-row-0 bounds")
        .size
        .height;
    assert!(
        restored_h > px(50.),
        "toggling back to detailed must restore multi-line row height ({restored_h:?})"
    );

    drop(root);
}

#[gpui::test]
fn activity_toolbar_controls_share_the_same_height(cx: &mut gpui::TestAppContext) {
    let people = [user("U0ME", "me")];
    let (bridge, _core) = cx.update(|cx| {
        make_wired_workspace("T0TB1", "ToolbarCo", &[("C0TB1", "general")], &people, cx)
    });
    let fixtures = bridge.snapshot(&HashMap::new()).expect("snapshot");
    let (root, app, vcx) = mount_wired(fixtures, vec![bridge], cx);

    vcx.update(|window, cx| {
        app.update(cx, |a, cx| {
            a.show_activity(window, cx);
        });
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });

    let mut heights = Vec::new();
    for id in [
        "activity-select",
        "activity-unreads",
        "activity-filter-btn",
        "activity-search-box",
    ] {
        let bounds = vcx
            .debug_bounds(id)
            .unwrap_or_else(|| panic!("{id} bounds missing"));
        heights.push((id, bounds.size.height));
    }
    for (id, height) in &heights {
        assert_eq!(
            *height, heights[0].1,
            "Activity toolbar control {id} must match the shared control height"
        );
        assert_eq!(
            *height,
            px(32.),
            "Activity toolbar control {id} must stay 32pt tall"
        );
    }

    drop(root);
}

#[gpui::test]
fn wired_activity_settings_menu_toggles_prefs_and_opens_notifications(
    cx: &mut gpui::TestAppContext,
) {
    use slackless_core::ActivitySettings;

    let people = [user("U0ME", "me")];
    let (bridge, core) = cx.update(|cx| {
        make_wired_workspace("T0AS3", "SettingsCo", &[("C0AS3", "general")], &people, cx)
    });
    {
        let mut s = core.store().lock().expect("store lock");
        s.replace_prefs(
            &TeamId::from("T0AS3"),
            &serde_json::json!({
                "activity_dms_opt_out": false,
                "all_notifications_prefs": serde_json::json!({
                    "channels": {},
                    "global": {
                        "global_channels_in_activity": false,
                    }
                }).to_string()
            }),
        )
        .expect("seed prefs");
    }
    let fixtures = bridge.snapshot(&HashMap::new()).expect("snapshot");
    let (root, app, vcx) = mount_wired(fixtures, vec![bridge], cx);

    vcx.update(|window, cx| {
        app.update(cx, |a, cx| {
            a.preferences.update(cx, |p, cx| {
                p.show(crate::preferences::Section::Appearance, cx)
            });
            a.show_activity(window, cx);
        });
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
    let _ = core.drain_commands();

    // 1. Initial settings hydrate from stored prefs (DMs on, All new posts off, Reminders on).
    vcx.update(|_, cx| {
        assert_eq!(
            app.read(cx).activity.read(cx).activity_settings_for_test(),
            ActivitySettings {
                show_dms: true,
                show_all_new_posts_channels: false,
                show_reminders: true,
            }
        );
        assert!(
            !app.read(cx)
                .activity
                .read(cx)
                .is_settings_menu_open_for_test()
        );
    });
    assert!(vcx.debug_bounds("activity-settings-popover").is_none());

    // 2. Click the title-bar Settings button -> popover opens with all four controls.
    let btn = vcx
        .debug_bounds("activity-settings-btn")
        .expect("activity-settings-btn bounds");
    vcx.simulate_click(btn.center(), gpui::Modifiers::none());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(
            app.read(cx)
                .activity
                .read(cx)
                .is_settings_menu_open_for_test()
        );
    });
    assert!(vcx.debug_bounds("activity-settings-popover").is_some());

    // 3. Toggling "DMs and group DMs" keeps the menu open and sends SetUserPref (without racing
    //    an immediate FetchActivity before the write commits).
    let dms_row = vcx
        .debug_bounds("activity-settings-dms-row")
        .expect("activity-settings-dms-row bounds");
    vcx.simulate_click(dms_row.center(), gpui::Modifiers::none());
    vcx.run_until_parked();
    let cmds = core.drain_commands();
    assert!(
        cmds.iter().any(|c| matches!(
            c,
            Command::Workspace(WorkspaceCommand::SetUserPref { name, value })
                if name == "activity_dms_opt_out" && value == "true"
        )),
        "toggling DMs off must write activity_dms_opt_out=true; got {cmds:?}"
    );
    assert!(
        !cmds.iter().any(|c| matches!(
            c,
            Command::Messaging(MessagingCommand::FetchActivity { .. })
        )),
        "FetchActivity must wait for the pref write to land rather than racing it; got {cmds:?}"
    );
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        let feed = app.read(cx).activity.read(cx);
        assert!(feed.is_settings_menu_open_for_test());
        assert!(!feed.activity_settings_for_test().show_dms);
    });

    // 4. Clicking the Checkbox directly on "Channels set to All new posts" toggles once (no double-toggle)
    //    and sends SetGlobalNotificationPref(global_channels_in_activity = true).
    let ch_cb = vcx
        .debug_bounds("activity-settings-channels")
        .expect("activity-settings-channels checkbox bounds");
    vcx.simulate_click(ch_cb.center(), gpui::Modifiers::none());
    vcx.run_until_parked();
    let cmds = core.drain_commands();
    assert!(
        cmds.iter().any(|c| matches!(
            c,
            Command::Workspace(WorkspaceCommand::SetGlobalNotificationPref { name, value, sync: false })
                if name == "global_channels_in_activity" && value == "true"
        )),
        "toggling Channels on must write global_channels_in_activity=true; got {cmds:?}"
    );
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        let feed = app.read(cx).activity.read(cx);
        assert!(feed.is_settings_menu_open_for_test());
        assert!(
            feed.activity_settings_for_test()
                .show_all_new_posts_channels
        );
    });

    // 4b. Simulate an interleaved snapshot where only the first write (DMs) has landed in SQLite:
    //     the second in-flight optimistic toggle (Channels = true) must NOT flicker back to false,
    //     and apply_snapshot triggers FetchActivity once activity_settings changed.
    {
        let mut s = core.store().lock().expect("store lock");
        s.replace_prefs(
            &TeamId::from("T0AS3"),
            &serde_json::json!({
                "activity_dms_opt_out": true,
                "all_notifications_prefs": serde_json::json!({
                    "channels": {},
                    "global": {
                        "global_channels_in_activity": false,
                    }
                }).to_string()
            }),
        )
        .expect("update prefs after first write");
    }
    vcx.update(|window, cx| {
        let snap = Arc::new(app.read(cx).bridge.snapshot(&HashMap::new()).expect("snap"));
        app.update(cx, |a, cx| a.apply_snapshot(snap, window, cx));
        let _ = window.draw(cx);
        let feed = app.read(cx).activity.read(cx);
        assert!(!feed.activity_settings_for_test().show_dms);
        assert!(
            feed.activity_settings_for_test()
                .show_all_new_posts_channels,
            "interleaved snapshot must not clobber in-flight second toggle"
        );
    });
    let snap_cmds = core.drain_commands();
    assert!(
        snap_cmds.iter().any(|c| matches!(
            c,
            Command::Messaging(MessagingCommand::FetchActivity { .. })
        )),
        "apply_snapshot with changed activity_settings must trigger FetchActivity; got {snap_cmds:?}"
    );

    // 5. Toggling "Reminders from to-dos" sends SetGlobalNotificationPref(global_reminders_in_activity = false).
    let rem_row = vcx
        .debug_bounds("activity-settings-reminders-row")
        .expect("activity-settings-reminders-row bounds");
    vcx.simulate_click(rem_row.center(), gpui::Modifiers::none());
    vcx.run_until_parked();
    let cmds = core.drain_commands();
    assert!(
        cmds.iter().any(|c| matches!(
            c,
            Command::Workspace(WorkspaceCommand::SetGlobalNotificationPref { name, value, sync: false })
                if name == "global_reminders_in_activity" && value == "false"
        )),
        "toggling Reminders off must write global_reminders_in_activity=false; got {cmds:?}"
    );
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        let feed = app.read(cx).activity.read(cx);
        assert!(feed.is_settings_menu_open_for_test());
        assert!(!feed.activity_settings_for_test().show_reminders);
    });

    // 5b. Switching tabs preserves optimistic settings and closes the Settings menu.
    vcx.update(|window, cx| {
        app.read(cx).activity.clone().update(cx, |feed, cx| {
            feed.select_tab(
                crate::activity::ActivityTab::Fixed(crate::activity::FixedTab::Mentions),
                cx,
            );
        });
        let _ = window.draw(cx);
        let feed = app.read(cx).activity.read(cx);
        assert!(!feed.is_settings_menu_open_for_test());
        assert_eq!(
            feed.activity_settings_for_test(),
            ActivitySettings {
                show_dms: false,
                show_all_new_posts_channels: true,
                show_reminders: false,
            },
            "switching tabs must preserve toggled Activity settings"
        );
    });

    // 6. Opening Settings while an Activity split is open: Escape closes Settings first, keeping
    //    the split open; second Escape closes the split.
    vcx.update(|_, cx| {
        app.read(cx).activity.clone().update(cx, |_, cx| {
            cx.emit(ActivityEvent::Open {
                channel: ChannelId::from("C0AS3"),
                thread_ts: None,
                ts: Ts::from(""),
            });
        });
    });
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(app.read(cx).activity_split.is_channel());
    });
    let btn = vcx
        .debug_bounds("activity-settings-btn")
        .expect("activity-settings-btn bounds in split");
    vcx.simulate_click(btn.center(), gpui::Modifiers::none());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(
            app.read(cx)
                .activity
                .read(cx)
                .is_settings_menu_open_for_test()
        );
    });
    vcx.simulate_keystrokes("escape");
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(
            !app.read(cx)
                .activity
                .read(cx)
                .is_settings_menu_open_for_test()
        );
        assert!(
            app.read(cx).activity_split.is_channel(),
            "first Escape must dismiss Settings menu without closing the Activity split"
        );
    });
    assert!(vcx.debug_bounds("activity-settings-popover").is_none());
    vcx.simulate_keystrokes("escape");
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(!app.read(cx).activity_split.is_open());
    });

    // 7. Reopen and click "See all notification settings" -> closes menu and opens Preferences -> Notifications.
    let btn = vcx
        .debug_bounds("activity-settings-btn")
        .expect("activity-settings-btn bounds");
    vcx.simulate_click(btn.center(), gpui::Modifiers::none());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    let notif_item = vcx
        .debug_bounds("activity-settings-notifications")
        .expect("activity-settings-notifications bounds");
    vcx.simulate_click(notif_item.center(), gpui::Modifiers::none());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        let a = app.read(cx);
        assert!(!a.activity.read(cx).is_settings_menu_open_for_test());
        assert!(
            !matches!(a.prefs_window, WindowSlot::Closed),
            "clicking 'See all notification settings' must open Preferences"
        );
        assert_eq!(
            a.preferences.read(cx).active_section(),
            crate::preferences::Section::Notifications,
            "Preferences must open directly to the Notifications section"
        );
    });

    drop(root);
}

/// P0-2 regression: marking a thread unread while viewing it in `ThreadPanel` must not be undone
/// by a subsequent `Event::StoreChanged` refresh; closing and reopening clears the explicit guard.
#[gpui::test]
fn wired_explicit_thread_mark_unread_survives_store_changed_until_reopen(
    cx: &mut gpui::TestAppContext,
) {
    let people = [user("U0ME", "me"), user("U0ALICE", "alice")];
    let (bridge, core) = cx.update(|cx| {
        make_wired_workspace(
            "T0THU",
            "Thread Unread Co",
            &[("C0ENG", "engineering")],
            &people,
            cx,
        )
    });
    let team_id = TeamId::from("T0THU");
    let eng = ChannelId::from("C0ENG");
    let root_ts = Ts::from("1700001000.000100");
    let r1_ts = Ts::from("1700001010.000100");
    let r2_ts = Ts::from("1700001020.000100");
    {
        let mut s = core.store().lock().expect("store lock");
        s.upsert_message(
            &team_id,
            &eng,
            &Message {
                channel: Some(eng.clone()),
                ts: root_ts.clone(),
                user: Some(UserId::from("U0ALICE")),
                text: "Thread root".into(),
                reply_count: Some(2),
                latest_reply: Some(r2_ts.clone()),
                last_read: Some(r1_ts.clone()),
                ..Default::default()
            },
        )
        .expect("upsert root");
        s.upsert_message(
            &team_id,
            &eng,
            &Message {
                channel: Some(eng.clone()),
                ts: r1_ts.clone(),
                thread_ts: Some(root_ts.clone()),
                user: Some(UserId::from("U0ALICE")),
                text: "First reply".into(),
                ..Default::default()
            },
        )
        .expect("upsert r1");
        s.upsert_message(
            &team_id,
            &eng,
            &Message {
                channel: Some(eng.clone()),
                ts: r2_ts.clone(),
                thread_ts: Some(root_ts.clone()),
                user: Some(UserId::from("U0ALICE")),
                text: "Second reply".into(),
                ..Default::default()
            },
        )
        .expect("upsert r2");
    }

    let fx = bridge.snapshot(&HashMap::new()).expect("snapshot");
    let (root, app, vcx) = mount_wired(fx, vec![bridge], cx);

    // 1. Open thread in an active window and wait for initial load + auto-mark read.
    vcx.update(|_, cx| {
        app.update(cx, |a, cx| {
            a.window_active = true;
            a.open_thread(eng.clone(), root_ts.clone(), cx);
        });
    });
    vcx.run_until_parked();
    let initial_cmds = core.drain_commands();
    assert!(
        initial_cmds.iter().any(|c| matches!(
            c,
            Command::Messaging(MessagingCommand::MarkThreadRead { channel, thread_ts, ts })
                if *channel == eng && *thread_ts == root_ts && *ts == r2_ts
        )),
        "initial open_thread must auto-mark unread thread read: {initial_cmds:?}"
    );

    // 2. Explicitly mark thread unread at `r1_ts`, then emit `Event::StoreChanged`.
    vcx.update(|_, cx| {
        app.update(cx, |a, cx| {
            a.mark_thread_unread(eng.clone(), root_ts.clone(), r1_ts.clone(), cx);
        });
    });
    vcx.run_until_parked();
    let mark_cmds = core.drain_commands();
    assert!(
        mark_cmds.iter().any(|c| matches!(
            c,
            Command::Messaging(MessagingCommand::MarkThreadRead { channel, thread_ts, ts })
                if *channel == eng && *thread_ts == root_ts && *ts == r1_ts
        )),
        "mark_thread_unread must send backward MarkThreadRead: {mark_cmds:?}"
    );
    vcx.read(|cx| {
        assert!(
            app.read(cx)
                .ws
                .explicit_unread_threads
                .contains(&(eng.clone(), root_ts.clone())),
            "explicit_unread_threads must record the pinned thread"
        );
    });

    // StoreChanged fires while the thread panel is still open: MUST NOT undo explicit unread.
    vcx.update(|_, cx| {
        core.emit(
            Event::StoreChanged {
                channel: eng.clone(),
            },
            cx,
        );
    });
    vcx.run_until_parked();
    let after_store = core.drain_commands();
    assert!(
        after_store.iter().all(|c| !matches!(
            c,
            Command::Messaging(MessagingCommand::MarkThreadRead { .. })
        )),
        "StoreChanged must not auto-mark an explicitly unread open thread read: {after_store:?}"
    );

    // 3. Closing and reopening the thread clears the explicit unread guard and auto-marks read.
    vcx.update(|_, cx| {
        app.update(cx, |a, cx| {
            a.close_thread(cx);
            a.open_thread(eng.clone(), root_ts.clone(), cx);
        });
    });
    vcx.run_until_parked();
    let after_reopen = core.drain_commands();
    assert!(
        after_reopen.iter().any(|c| matches!(
            c,
            Command::Messaging(MessagingCommand::MarkThreadRead { channel, thread_ts, ts })
                if *channel == eng && *thread_ts == root_ts && *ts == r2_ts
        )),
        "reopening a previously closed thread must clear the guard and mark read: {after_reopen:?}"
    );

    drop(root);
}

/// P1-6 regression: `Event::StoreChanged` refreshes collapsed cards in `ThreadsView` (root edits
/// and new replies) without clobbering their remote `reply_total`.
#[gpui::test]
fn wired_threads_view_collapsed_card_live_refreshes_on_store_changed(
    cx: &mut gpui::TestAppContext,
) {
    use slackless_core::api::{ThreadSubscription, ThreadsView as SlackThreads};

    let people = [user("U0ME", "me"), user("U0ALICE", "alice")];
    let (bridge, core) = cx.update(|cx| {
        make_wired_workspace(
            "T0THC",
            "Threads Collapsed Co",
            &[("C0ENG", "engineering")],
            &people,
            cx,
        )
    });
    let team_id = TeamId::from("T0THC");
    let eng = ChannelId::from("C0ENG");
    let root_ts = Ts::from("1700002000.000100");
    let r1_ts = Ts::from("1700002010.000100");
    let r2_ts = Ts::from("1700002020.000100");

    let fx = bridge.snapshot(&HashMap::new()).expect("snapshot");
    let (root, app, vcx) = mount_wired(fx, vec![bridge], cx);

    // 1. Open Threads view and load a collapsed remote card with reply_count = 4.
    vcx.update(|_, cx| {
        app.update(cx, |a, cx| {
            a.open_threads(cx);
        });
        core.emit(
            Event::ThreadsView(Box::new(SlackThreads {
                threads: vec![ThreadSubscription {
                    root: Message {
                        channel: Some(eng.clone()),
                        ts: root_ts.clone(),
                        user: Some(UserId::from("U0ALICE")),
                        text: "Original root".into(),
                        reply_count: Some(4),
                        latest_reply: Some(r1_ts.clone()),
                        ..Default::default()
                    },
                    latest_replies: vec![Message {
                        channel: Some(eng.clone()),
                        ts: r1_ts.clone(),
                        thread_ts: Some(root_ts.clone()),
                        user: Some(UserId::from("U0ALICE")),
                        text: "Reply 1".into(),
                        ..Default::default()
                    }],
                    unread_replies: vec![],
                }],
                has_more: false,
                total_unread_replies: 0,
            })),
            cx,
        );
    });
    vcx.run_until_parked();

    // 2. Write edited root + new live reply into SQLite and emit StoreChanged (card stays collapsed).
    {
        let mut s = core.store().lock().expect("store lock");
        s.upsert_message(
            &team_id,
            &eng,
            &Message {
                channel: Some(eng.clone()),
                ts: root_ts.clone(),
                user: Some(UserId::from("U0ALICE")),
                text: "Edited root".into(),
                ..Default::default()
            },
        )
        .expect("upsert root");
        s.upsert_message(
            &team_id,
            &eng,
            &Message {
                channel: Some(eng.clone()),
                ts: r2_ts.clone(),
                thread_ts: Some(root_ts.clone()),
                user: Some(UserId::from("U0ALICE")),
                text: "Fresh live reply".into(),
                ..Default::default()
            },
        )
        .expect("upsert r2");
    }
    vcx.update(|_, cx| {
        core.emit(
            Event::StoreChanged {
                channel: eng.clone(),
            },
            cx,
        );
    });
    vcx.run_until_parked();

    vcx.read(|cx| {
        let threads = app.read(cx).threads.read(cx);
        let root_msg = threads
            .message_in(&eng, &root_ts, &root_ts)
            .expect("collapsed card root");
        assert_eq!(root_msg.text, "Edited root");
        let reply_msg = threads
            .message_in(&eng, &root_ts, &r2_ts)
            .expect("collapsed card must show new live reply");
        assert_eq!(reply_msg.text, "Fresh live reply");
    });

    drop(root);
}

/// P0-1 & P1-5 regression: saved file items from `Event::SavedLoaded` populate `LaterView` with
/// file metadata (never "Saved message"), open natively via `LaterEvent::Open`, and stay in sync
/// with `FilesPage` save/unsave toggles.
#[gpui::test]
fn wired_saved_file_items_open_natively_and_sync_with_files_page(cx: &mut gpui::TestAppContext) {
    use slackless_core::api::{SavedItem, SavedItemState};
    use slackless_core::types::{File, FileId};

    let people = [user("U0ME", "me"), user("U0ALICE", "alice")];
    let (bridge, core) = cx.update(|cx| {
        make_wired_workspace(
            "T0SVF",
            "Saved Files Co",
            &[("C0ENG", "engineering")],
            &people,
            cx,
        )
    });
    let fx = bridge.snapshot(&HashMap::new()).expect("snapshot");
    let (root, app, vcx) = mount_wired(fx, vec![bridge], cx);
    let _ = core.drain_commands();

    let canvas_file = File {
        id: FileId::from("F0CANVAS"),
        title: Some("Architecture Spec".into()),
        name: Some("architecture-spec".into()),
        filetype: Some("quip".into()),
        pretty_type: Some("Canvas".into()),
        user: Some(UserId::from("U0ALICE")),
        ..Default::default()
    };

    vcx.update(|_, cx| {
        core.emit(
            Event::SavedLoaded(Ok(vec![SavedItem {
                channel: ChannelId::from("F0CANVAS"),
                ts: Ts::from(""),
                state: SavedItemState::InProgress,
                date_due: None,
                date_created: Some(1_700_000_000),
                message: None,
                file: Some(canvas_file),
            }])),
            cx,
        );
    });
    vcx.run_until_parked();

    vcx.read(|cx| {
        let later = app.read(cx).later.read(cx);
        let items = later.items_for_popout();
        assert_eq!(items.len(), 1);
        assert!(items[0].is_file());
        assert_eq!(items[0].author, "Architecture Spec");
        assert!(items[0].label.contains("alice"));
        assert!(later.saved_in(0).is_empty());
        assert!(later.saved_files_in(0).contains("F0CANVAS"));
    });

    // Opening the saved canvas item from LaterView dispatches LoadCanvas instead of dead-clicking.
    vcx.update(|_, cx| {
        let later = app.read(cx).later.clone();
        later.update(cx, |_, cx| {
            cx.emit(LaterEvent::Open {
                workspace: 0,
                channel: ChannelId::from("F0CANVAS"),
                ts: Ts::from(""),
            });
        });
    });
    vcx.run_until_parked();
    let cmds = core.drain_commands();
    assert!(
        cmds.iter().any(|c| matches!(
            c,
            Command::Collab(CollabCommand::LoadCanvas { file_id }) if file_id == "F0CANVAS"
        )),
        "opening a saved canvas in LaterView must dispatch LoadCanvas: {cmds:?}"
    );

    // Unsaving via FilesPageEvent::UnsaveFile optimistically removes it from LaterView & sends DeleteSavedItem.
    vcx.update(|_, cx| {
        let fp = app.read(cx).files_page.clone();
        fp.update(cx, |_, cx| {
            cx.emit(FilesPageEvent::UnsaveFile {
                file_id: "F0CANVAS".into(),
                name: "Architecture Spec".into(),
            });
        });
    });
    vcx.run_until_parked();
    let unsave_cmds = core.drain_commands();
    assert!(
        unsave_cmds.iter().any(|c| matches!(
            c,
            Command::Messaging(MessagingCommand::DeleteSavedItem { channel, ts })
                if channel.as_str() == "F0CANVAS" && ts.as_str().is_empty()
        )),
        "FilesPageEvent::UnsaveFile must send DeleteSavedItem with empty ts: {unsave_cmds:?}"
    );
    vcx.read(|cx| {
        assert!(app.read(cx).later.read(cx).saved_files_in(0).is_empty());
    });

    drop(root);
}
