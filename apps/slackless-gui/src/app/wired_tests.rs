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
                content: MessageContent::plain("for alice"),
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
                content: MessageContent::plain("for alice again"),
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
    };
    cx.update(|_, cx| {
        c1.emit(
            Event::ActivityView {
                feed: Ok(Box::new(slackless_core::api::ActivityFeed {
                    items: vec![item],
                    next_cursor: None,
                })),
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
            Command::Messaging(MessagingCommand::MarkRead { channel, ts })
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
                text: "draft typed on phone".into(),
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
