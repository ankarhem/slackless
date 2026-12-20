use std::sync::Mutex;

use gpui_kit::gpui::{TestAppContext, gpui};
use slackless_core::MessagingCommand;

use crate::actions::MessageAction;
use crate::emoji::EmojiChoice;
use crate::messages::MessageList;

use super::*;

#[gpui::test]
fn popout_message_actions_mutate_state_and_forward_commands(cx: &mut TestAppContext) {
    let fixtures = Arc::new(crate::fixtures::load());
    let channel = ChannelId::from("C0GENERAL");
    let sent: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let sent_cb = sent.clone();
    let send: CommandForward = Arc::new(move |cmd| {
        let tag = match cmd {
            Command::Messaging(MessagingCommand::AddReaction { name, .. }) => format!("add:{name}"),
            Command::Messaging(MessagingCommand::RemoveReaction { name, .. }) => {
                format!("rm:{name}")
            }
            Command::Messaging(MessagingCommand::EditMessage { content, .. }) => {
                format!("edit:{}", content.text)
            }
            Command::Messaging(MessagingCommand::SaveItem { .. }) => "save".to_owned(),
            Command::Messaging(MessagingCommand::DeleteSavedItem { .. }) => "unsave".to_owned(),
            Command::Messaging(MessagingCommand::SetPinned { pinned, .. }) => {
                format!("pin:{pinned}")
            }
            _ => "other".to_owned(),
        };
        sent_cb.lock().unwrap().push(tag);
    });
    type JumpRecord = (ChannelId, Option<Ts>, bool);
    let jumped: Arc<Mutex<Vec<JumpRecord>>> = Arc::new(Mutex::new(Vec::new()));
    let jumped_cb = jumped.clone();
    let on_jump: JumpHandler = Rc::new(move |ch, ts, is_thread, _| {
        jumped_cb.lock().unwrap().push((ch, ts, is_thread));
    });

    cx.update(gpui_kit::init);
    let later = cx.update(LaterView::new);
    let mut popout_slot: Option<Entity<PopoutWindow>> = None;
    let vcx = cx.add_window(|window, cx| {
        let win = cx.new(|cx| {
            PopoutWindow::new(
                PopoutRequest {
                    kind: PopoutKind::Conversation {
                        channel: channel.clone(),
                        on_jump,
                    },
                    title: "# general".to_owned(),
                    fixtures: fixtures.clone(),
                    store: None,
                    team: None,
                    send,
                    later_sync: Some((later.downgrade(), 0)),
                    display_id: None,
                },
                window,
                cx,
            )
        });
        popout_slot = Some(win.clone());
        gpui_kit::component::Root::new(win, window, cx)
    });
    let popout = popout_slot.unwrap();
    let mut vcx = gpui_kit::VisualTestContext::from_window(vcx.into(), cx);

    let first = vcx.read(|cx| popout.read(cx).messages[0].clone());
    let ts = first.ts.clone();
    vcx.update(|window, cx| {
        popout.update(cx, |win, cx| {
            win.handle_message_action(
                channel.clone(),
                first.clone(),
                MessageAction::React("eyes".to_owned()),
                window,
                cx,
            );
            win.handle_message_action(
                channel.clone(),
                first.clone(),
                MessageAction::ToggleReaction("eyes".to_owned()),
                window,
                cx,
            );
            // Pick reaction via in-window EmojiPicker
            win.handle_message_action(
                channel.clone(),
                first.clone(),
                MessageAction::PickReaction(point(px(200.), px(200.))),
                window,
                cx,
            );
            assert!(win.picker.is_some());
            win.pick_emoji(
                &EmojiChoice {
                    name: "rocket".to_owned(),
                    glyph: Some("🚀".to_owned()),
                },
                window,
                cx,
            );
            assert!(win.picker.is_none());
            // Inline edit inside the popped-out window
            win.handle_message_action(
                channel.clone(),
                first.clone(),
                MessageAction::Edit,
                window,
                cx,
            );
            let input = win.editing.as_ref().unwrap().2.clone();
            input.update(cx, |s, cx| {
                s.set_value("Updated inline".to_owned(), window, cx)
            });
            win.save_edit(Some(window), cx);
            assert!(win.editing.is_none());
            assert_eq!(win.messages[0].text, "Updated inline");

            win.handle_message_action(
                channel.clone(),
                first.clone(),
                MessageAction::SaveForLater,
                window,
                cx,
            );
            assert!(win.saved.contains(&ts));
            win.handle_message_action(
                channel.clone(),
                first.clone(),
                MessageAction::SaveForLater,
                window,
                cx,
            );
            assert!(!win.saved.contains(&ts));
            win.handle_message_action(
                channel.clone(),
                first.clone(),
                MessageAction::TogglePin,
                window,
                cx,
            );
            win.handle_message_action(
                channel.clone(),
                first.clone(),
                MessageAction::ReplyInThread,
                window,
                cx,
            );
        });
    });

    assert_eq!(
        *sent.lock().unwrap(),
        vec![
            "add:eyes",
            "rm:eyes",
            "add:rocket",
            "edit:Updated inline",
            "save",
            "unsave",
            "pin:true"
        ]
    );
    assert_eq!(*jumped.lock().unwrap(), vec![(channel, Some(ts), true)]);
}

#[gpui::test]
fn open_popout_targets_the_requested_display(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let second_display = DisplayId::from(2u64);
    cx.simulate_display_added(second_display, None);

    cx.update(|cx| {
        let opts0 = popout_window_options("# general", false, Some(second_display), 0, cx);
        let opts1 = popout_window_options("# general", false, Some(second_display), 1, cx);
        assert_eq!(opts0.display_id, Some(second_display));
        assert_eq!(opts1.display_id, Some(second_display));
        let b0 = opts0.window_bounds.unwrap().get_bounds();
        let b1 = opts1.window_bounds.unwrap().get_bounds();
        assert_eq!(b1.origin.x - b0.origin.x, px(28.));
        assert_eq!(b1.origin.y - b0.origin.y, px(28.));

        let default_opts = popout_window_options("# general", false, None, 0, cx);
        assert_eq!(default_opts.display_id, None);
    });
}

#[gpui::test]
fn popout_emoji_picker_occludes_scroll_wheel_from_messages(cx: &mut TestAppContext) {
    let fixtures = Arc::new(crate::fixtures::load());
    let channel = ChannelId::from("C0GENERAL");
    let send: CommandForward = Arc::new(|_| {});
    let on_jump: JumpHandler = Rc::new(|_, _, _, _| {});

    cx.update(gpui_kit::init);
    let mut popout_slot: Option<Entity<PopoutWindow>> = None;
    let vcx = cx.add_window(|window, cx| {
        let win = cx.new(|cx| {
            let mut w = PopoutWindow::new(
                PopoutRequest {
                    kind: PopoutKind::Conversation {
                        channel: channel.clone(),
                        on_jump,
                    },
                    title: "# general".to_owned(),
                    fixtures: fixtures.clone(),
                    store: None,
                    team: None,
                    send,
                    later_sync: None,
                    display_id: None,
                },
                window,
                cx,
            );
            // Ensure the transcript is taller than the viewport so it is scrollable.
            let seed = w.messages.clone();
            for i in 0..8 {
                for m in &seed {
                    let mut dup = m.clone();
                    dup.ts = Ts::from(format!("17600{i}0000.{}", m.ts.as_str()));
                    w.messages.push(dup);
                }
            }
            w
        });
        popout_slot = Some(win.clone());
        gpui_kit::component::Root::new(win, window, cx)
    });
    let popout = popout_slot.unwrap();
    let mut vcx = gpui_kit::VisualTestContext::from_window(vcx.into(), cx);
    vcx.run_until_parked();

    // Open the emoji picker inside the popout window and settle layout.
    vcx.update(|window, cx| {
        popout.update(cx, |win, cx| {
            win.open_picker(
                PopoutPickerTarget::Composer,
                point(px(360.), px(420.)),
                window,
                cx,
            );
        });
    });
    vcx.run_until_parked();

    let offset_before = vcx.read(|cx| popout.read(cx).scroll.offset());
    // Scroll inside the emoji picker overlay; the underlying message list must not move.
    vcx.simulate_event(gpui::ScrollEvent {
        position: point(px(260.), px(260.)),
        delta: gpui::ScrollDelta::Pixels(point(px(0.), px(120.))),
        touch_phase: gpui::TouchPhase::Moved,
        ..Default::default()
    });
    vcx.run_until_parked();
    let offset_after = vcx.read(|cx| popout.read(cx).scroll.offset());
    assert_eq!(
        offset_before, offset_after,
        "scrolling over the popout emoji picker must not scroll the underlying messages"
    );
}

#[gpui::test]
fn huddle_popout_thread_starts_empty_filters_root_and_uses_composer(cx: &mut TestAppContext) {
    use slackless_core::huddle::{HuddlePhase, HuddleSessionSnapshot};
    use slackless_core::types::MessageSubtype;

    let mut fixtures = crate::fixtures::load();
    let channel = ChannelId::from("C0GENERAL");
    let root_ts = Ts::from("1795500000.000100");
    let reply_ts = Ts::from("1795500001.000200");
    fixtures.threads.insert(
        (channel.clone(), root_ts.clone()),
        vec![
            Message {
                ts: root_ts.clone(),
                subtype: Some(MessageSubtype::HuddleThread),
                text: "A huddle started".to_owned(),
                ..Default::default()
            },
            Message {
                ts: reply_ts.clone(),
                thread_ts: Some(root_ts.clone()),
                text: "Agenda link".to_owned(),
                ..Default::default()
            },
        ],
    );
    let fixtures = Arc::new(fixtures);

    type SentRecord = (ChannelId, Option<Ts>, String, bool);
    let sent: Arc<Mutex<Vec<SentRecord>>> = Arc::new(Mutex::new(Vec::new()));
    let sent_cb = sent.clone();
    let send: CommandForward = Arc::new(move |cmd| {
        if let Command::Messaging(MessagingCommand::SendMessage {
            channel,
            content,
            thread_ts,
            broadcast,
        }) = cmd
        {
            sent_cb
                .lock()
                .unwrap()
                .push((channel, thread_ts, content.text, broadcast));
        }
    });
    let on_jump: JumpHandler = Rc::new(|_, _, _, _| {});
    let on_open_canvas: CanvasOpenHandler = Rc::new(|_, _| {});

    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });
    let initial_snap = HuddleSessionSnapshot {
        phase: HuddlePhase::Connected,
        channel: channel.clone(),
        thread_root_ts: None,
        ..Default::default()
    };
    let dock = cx.update(|cx| {
        crate::huddle_state::HuddleState::new(
            fixtures.clone(),
            initial_snap.clone(),
            Vec::new(),
            cx,
        )
    });
    let mut popout_slot: Option<Entity<PopoutWindow>> = None;
    let win_handle = cx.add_window(|window, cx| {
        let win = cx.new(|cx| {
            PopoutWindow::new(
                PopoutRequest {
                    kind: PopoutKind::Huddle {
                        source: dock.downgrade(),
                        on_jump,
                        on_open_canvas,
                    },
                    title: "Huddle".to_owned(),
                    fixtures: fixtures.clone(),
                    store: None,
                    team: None,
                    send,
                    later_sync: None,
                    display_id: None,
                },
                window,
                cx,
            )
        });
        popout_slot = Some(win.clone());
        gpui_kit::component::Root::new(win, window, cx)
    });
    let popout = popout_slot.unwrap();
    let mut vcx = gpui_kit::VisualTestContext::from_window(win_handle.into(), cx);
    vcx.run_until_parked();

    // 1. Brand-new huddle with thread_root_ts == None must NOT leak channel messages!
    vcx.read(|cx| {
        let win = popout.read(cx);
        assert!(
            win.huddle_thread_messages(&initial_snap).is_empty(),
            "fresh huddle thread must start empty, never pulling channel history"
        );
    });

    // 2. Once thread_root_ts is set, only actual replies appear (root huddle_thread is filtered).
    let with_root = HuddleSessionSnapshot {
        thread_root_ts: Some(root_ts.clone()),
        ..initial_snap.clone()
    };
    vcx.update(|_, cx| {
        dock.update(cx, |d, cx| d.update_session(with_root.clone(), cx));
    });
    vcx.run_until_parked();
    vcx.read(|cx| {
        let msgs = popout.read(cx).huddle_thread_messages(&with_root);
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].ts, reply_ts);
        assert_eq!(msgs[0].text, "Agenda link");
    });

    // 3. Submitting through PopoutWindow's real Composer sends into the huddle thread!
    vcx.update(|_, cx| {
        popout.update(cx, |win, cx| {
            let content = crate::composer::content_of("https://example.com", &win.fixtures);
            win.send_content(content, cx);
        });
    });
    {
        let recorded = sent.lock().unwrap();
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].0, channel);
        assert_eq!(recorded[0].1, Some(root_ts.clone()));
        assert_eq!(recorded[0].2, "https://example.com");
    }

    // 4. Once Slack echoes the reply with server-normalized text and server `ts`,
    //    `huddle_thread_messages` must NOT show a duplicate.
    let now_ts = Ts::from(format!(
        "{}.123456",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
    ));
    let echoed = Message {
        ts: now_ts,
        thread_ts: Some(root_ts.clone()),
        user: Some(fixtures.self_user.clone()),
        text: "<https://example.com>".to_owned(),
        ..Default::default()
    };
    let mut updated_fixtures = crate::fixtures::load();
    updated_fixtures.threads.insert(
        (channel.clone(), root_ts.clone()),
        vec![
            Message {
                ts: root_ts.clone(),
                subtype: Some(MessageSubtype::HuddleThread),
                text: "A huddle started".to_owned(),
                ..Default::default()
            },
            Message {
                ts: reply_ts,
                thread_ts: Some(root_ts.clone()),
                text: "Agenda link".to_owned(),
                ..Default::default()
            },
            echoed,
        ],
    );
    vcx.update(|_, cx| {
        popout.update(cx, |win, _| {
            win.fixtures = Arc::new(updated_fixtures);
            let msgs = win.huddle_thread_messages(&with_root);
            assert_eq!(
                msgs.len(),
                2,
                "echoed server reply must deduplicate against the optimistic local entry"
            );
        });
    });
}

#[gpui::test]
fn huddle_popout_thread_drawer_skips_store_queries_on_unrelated_huddle_notifies(
    cx: &mut TestAppContext,
) {
    use slackless_core::huddle::{HuddleAudioLevels, HuddlePhase, HuddleSessionSnapshot};

    let fixtures = Arc::new(crate::fixtures::load());
    let store: SharedStore = Arc::new(Mutex::new(
        slackless_core::store::Store::open_in_memory().unwrap(),
    ));
    let send: CommandForward = Arc::new(|_| {});
    let on_jump: JumpHandler = Rc::new(|_, _, _, _| {});
    let on_open_canvas: CanvasOpenHandler = Rc::new(|_, _| {});
    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });
    let state = cx.update(|cx| {
        crate::huddle_state::HuddleState::new(
            fixtures.clone(),
            HuddleSessionSnapshot {
                phase: HuddlePhase::Connected,
                channel: ChannelId::from("C0GENERAL"),
                ..Default::default()
            },
            Vec::new(),
            cx,
        )
    });
    let mut popout_slot: Option<Entity<PopoutWindow>> = None;
    let win_handle = cx.add_window(|window, cx| {
        let win = cx.new(|cx| {
            PopoutWindow::new(
                PopoutRequest {
                    kind: PopoutKind::Huddle {
                        source: state.downgrade(),
                        on_jump,
                        on_open_canvas,
                    },
                    title: "Huddle".to_owned(),
                    fixtures: fixtures.clone(),
                    store: Some(store),
                    team: Some(TeamId::from("T1")),
                    send,
                    later_sync: None,
                    display_id: None,
                },
                window,
                cx,
            )
        });
        popout_slot = Some(win.clone());
        gpui_kit::component::Root::new(win, window, cx)
    });
    let popout = popout_slot.unwrap();
    let mut vcx = gpui_kit::VisualTestContext::from_window(win_handle.into(), cx);
    vcx.update(|_, cx| {
        popout.update(cx, |win, _| win.huddle_drawer = Some(HuddleDrawer::Thread));
    });
    let before = vcx.read(|cx| popout.read(cx).reload_gen);

    // Audio levels notify ~8x/s while people talk: neither they nor a mute may touch SQLite.
    vcx.update(|_, cx| {
        state.update(cx, |s, cx| {
            let levels = HuddleAudioLevels {
                local_rms: 0.5,
                ..Default::default()
            };
            s.update_levels(levels, cx);
        });
    });
    vcx.update(|_, cx| state.update(cx, |s, cx| s.set_muted_local(true, cx)));
    vcx.run_until_parked();
    assert_eq!(
        vcx.read(|cx| popout.read(cx).reload_gen),
        before,
        "unrelated huddle notifies must not re-query the thread from the store"
    );

    // A thread root showing up re-queries once.
    vcx.update(|_, cx| {
        state.update(cx, |s, cx| {
            s.apply_room_meta(None, None, Some(Ts::from("1700000001.000100")), cx);
        });
    });
    vcx.run_until_parked();
    assert_eq!(vcx.read(|cx| popout.read(cx).reload_gen), before + 1);
}

#[gpui::test]
fn popout_reloads_only_when_its_own_conversation_changes(cx: &mut TestAppContext) {
    let fixtures = Arc::new(crate::fixtures::load());
    let (team, general) = (TeamId::from("T1"), ChannelId::from("C0GENERAL"));
    let store: SharedStore = Arc::new(Mutex::new(
        slackless_core::store::Store::open_in_memory().unwrap(),
    ));
    let send: CommandForward = Arc::new(|_| {});
    let on_jump: JumpHandler = Rc::new(|_, _, _, _| {});
    cx.update(gpui_kit::init);
    let mut popout_slot: Option<Entity<PopoutWindow>> = None;
    let mut list_slot: Option<Entity<MessageList>> = None;
    let win_handle = cx.add_window(|window, cx| {
        let list = MessageList::new(fixtures.clone(), general.clone(), window, cx);
        let win = cx.new(|cx| {
            PopoutWindow::new(
                PopoutRequest {
                    kind: PopoutKind::Conversation {
                        channel: general.clone(),
                        on_jump,
                    },
                    title: "# general".to_owned(),
                    fixtures: fixtures.clone(),
                    store: Some(store.clone()),
                    team: Some(team.clone()),
                    send,
                    later_sync: None,
                    display_id: None,
                },
                window,
                cx,
            )
        });
        popout_slot = Some(win.clone());
        list_slot = Some(list);
        gpui_kit::component::Root::new(win, window, cx)
    });
    let (popout, list) = (popout_slot.unwrap(), list_slot.unwrap());
    let mut vcx = gpui_kit::VisualTestContext::from_window(win_handle.into(), cx);
    vcx.run_until_parked();

    // The main window's message list notifies on every scroll, hover and selection: none of
    // that is a store change, so it must not re-read the conversation.
    let queries = vcx.read(|cx| popout.read(cx).reload_gen);
    vcx.update(|_, cx| list.update(cx, |_, cx| cx.notify()));
    vcx.run_until_parked();
    assert_eq!(
        vcx.read(|cx| popout.read(cx).reload_gen),
        queries,
        "a main-list notify alone must not re-query the store"
    );

    let fresh = Message {
        ts: Ts::from("1700000001.000100"),
        text: "fresh".to_owned(),
        ..Default::default()
    };
    (store.lock().unwrap())
        .upsert_message(&team, &general, &fresh)
        .unwrap();

    // Writes to other conversations (another channel, another workspace's) leave it as it is.
    let elsewhere = [
        (team.clone(), ChannelId::from("C0RANDOM")),
        (TeamId::from("T2"), general.clone()),
    ];
    for (team, channel) in elsewhere {
        vcx.update(|_, cx| super::store_changed(&team, &channel, cx));
        vcx.run_until_parked();
        let shown = vcx.read(|cx| popout.read(cx).messages.len());
        assert_eq!(shown, 0, "{channel} in {team} is another window's");
    }
    vcx.update(|_, cx| super::store_changed(&team, &general, cx));
    vcx.run_until_parked();
    let texts: Vec<String> = vcx.read(|cx| {
        let win = popout.read(cx);
        win.messages.iter().map(|m| m.text.clone()).collect()
    });
    assert_eq!(
        texts,
        ["fresh"],
        "a write to its own conversation shows at once"
    );
}

#[gpui::test]
fn popout_mark_unread_edit_mrkdwn_refresh_edits_and_readonly_skips_composer(
    cx: &mut TestAppContext,
) {
    let fixtures = Arc::new(crate::fixtures::load());
    let channel = ChannelId::from("C0GENERAL");
    let sent: Arc<Mutex<Vec<Command>>> = Arc::new(Mutex::new(Vec::new()));
    let sent_cb = sent.clone();
    let send: CommandForward = Arc::new(move |cmd| {
        sent_cb.lock().unwrap().push(cmd);
    });
    let on_jump: JumpHandler = Rc::new(|_, _, _, _| {});

    cx.update(gpui_kit::init);
    let later = cx.update(LaterView::new);
    let mut conv_slot: Option<Entity<PopoutWindow>> = None;
    let mut readonly_slot: Option<Entity<PopoutWindow>> = None;
    let mut thread_slot: Option<Entity<PopoutWindow>> = None;
    let vcx = cx.add_window(|window, cx| {
        thread_slot = Some(cx.new(|cx| {
            PopoutWindow::new(
                PopoutRequest {
                    kind: PopoutKind::Thread {
                        channel: channel.clone(),
                        thread_ts: Ts::from("1700000000.000100"),
                        on_jump: on_jump.clone(),
                    },
                    title: "Thread".to_owned(),
                    fixtures: fixtures.clone(),
                    store: None,
                    team: None,
                    send: send.clone(),
                    later_sync: None,
                    display_id: None,
                },
                window,
                cx,
            )
        }));
        let conv = cx.new(|cx| {
            PopoutWindow::new(
                PopoutRequest {
                    kind: PopoutKind::Conversation {
                        channel: channel.clone(),
                        on_jump: on_jump.clone(),
                    },
                    title: "# general".to_owned(),
                    fixtures: fixtures.clone(),
                    store: None,
                    team: None,
                    send: send.clone(),
                    later_sync: None,
                    display_id: None,
                },
                window,
                cx,
            )
        });
        let readonly = cx.new(|cx| {
            PopoutWindow::new(
                PopoutRequest {
                    kind: PopoutKind::Later {
                        source: later.downgrade(),
                        on_jump,
                    },
                    title: "Saved".to_owned(),
                    fixtures: fixtures.clone(),
                    store: None,
                    team: None,
                    send,
                    later_sync: None,
                    display_id: None,
                },
                window,
                cx,
            )
        });
        conv_slot = Some(conv.clone());
        readonly_slot = Some(readonly);
        gpui_kit::component::Root::new(conv, window, cx)
    });
    let conv = conv_slot.unwrap();
    let readonly = readonly_slot.unwrap();
    let mut vcx = gpui_kit::VisualTestContext::from_window(vcx.into(), cx);

    // 1. Read-only popouts do NOT allocate Composer or EmojiPicker.
    vcx.read(|cx| {
        let ro = readonly.read(cx);
        assert!(ro.composer.is_none());
        assert!(ro.emoji_picker.is_none());
        let co = conv.read(cx);
        assert!(co.composer.is_some());
        assert!(co.emoji_picker.is_some());
    });

    vcx.update(|window, cx| {
        conv.update(cx, |win, cx| {
            // 2. MarkUnread on the first message sends ts_just_before (strictly before clicked ts).
            let first = win.messages[0].clone();
            win.handle_message_action(
                channel.clone(),
                first.clone(),
                MessageAction::MarkUnread,
                window,
                cx,
            );
            // 3. start_edit preserves raw mrkdwn formatting & mentions rather than plain_text.
            let formatted = Message {
                ts: Ts::from("1700000999.000100"),
                text: "*bold* cc <@U0BOB>".to_owned(),
                ..Default::default()
            };
            win.start_edit(channel.clone(), &formatted, window, cx);
            let edit_val = win.editing.as_ref().unwrap().2.read(cx).value().to_string();
            assert_eq!(edit_val, "*bold* cc <@U0BOB>");
            win.editing = None;

            // 4. apply_refreshed_messages detects remote edits/reactions even when len & last ts match!
            let mut edited_batch = win.messages.clone();
            edited_batch[0].text = "Remotely edited!".to_owned();
            win.apply_refreshed_messages(edited_batch, cx);
            assert_eq!(win.messages[0].text, "Remotely edited!");

            // 5. send_content strips tracking params and converts emoticons.
            let content = crate::composer::content_of(
                "hi :) https://example.com/?utm_source=test&keep=1",
                &win.fixtures,
            );
            win.send_content(content, cx);
        });
    });

    let cmds = sent.lock().unwrap();
    match &cmds[0] {
        Command::Messaging(MessagingCommand::MarkUnread { ts, .. }) => {
            let first_ts = vcx.read(|cx| conv.read(cx).messages[0].ts.clone());
            assert_eq!(*ts, crate::threads_cards::ts_just_before(&first_ts));
            assert_ne!(*ts, first_ts);
        }
        other => panic!("expected MarkUnread for MarkUnread, got {other:?}"),
    }
    match cmds.last().unwrap() {
        Command::Messaging(MessagingCommand::SendMessage { content, .. }) => {
            assert!(content.text.contains(":slightly_smiling_face:"));
            assert!(!content.text.contains("utm_source"));
            assert!(content.text.contains("keep=1"));
        }
        other => panic!("expected SendMessage, got {other:?}"),
    }
    drop(cmds);

    // 6. "Send to channel" on a reply goes through the same checks as a typed message.
    let thread = thread_slot.unwrap();
    vcx.update(|window, cx| {
        let reply = Message {
            ts: Ts::from("1700000998.000100"),
            text: "see https://example.com/?utm_source=test&keep=1".to_owned(),
            ..Default::default()
        };
        thread.update(cx, |win, cx| {
            win.handle_message_action(
                channel.clone(),
                reply,
                MessageAction::SendToChannel,
                window,
                cx,
            );
        });
    });
    match sent.lock().unwrap().last() {
        Some(Command::Messaging(MessagingCommand::SendMessage {
            content,
            broadcast: true,
            ..
        })) => {
            assert!(!content.text.contains("utm_source"));
            assert!(content.text.contains("keep=1"));
        }
        other => panic!("expected a broadcast SendMessage, got {other:?}"),
    }
}

#[gpui::test]
fn popout_huddle_renders_all_drawers_popovers_themes_and_floating_panel(cx: &mut TestAppContext) {
    use crate::huddle_state::HuddleState;
    use crate::popout::floating_controls::HuddleFloatingPanel;
    use crate::theme::{self, SlackTheme};
    use slackless_core::huddle::{
        HuddleAudioLevels, HuddleDataEvent, HuddleDrawMessage, HuddleDrawSegment, HuddlePhase,
        HuddleReactionKind, HuddleSessionSnapshot, VideoFrame, VideoFrameData, VideoTileKey,
    };

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        theme::init(cx);
    });
    let fixtures = Arc::new(crate::fixtures::load());
    let channel = fixtures.channels[0].id.clone();
    let peer = fixtures
        .people()
        .find(|u| u.id != fixtures.self_user)
        .unwrap()
        .id
        .clone();

    let state = cx.update(|cx| {
        let snap = HuddleSessionSnapshot {
            phase: HuddlePhase::Connected,
            channel: channel.clone(),
            call_id: "R0POP".into(),
            attendee_id: "att-me".into(),
            topic: Some("Design Critique".into()),
            background_id: Some("meadow".into()),
            jukebox_song: Some("lofi".into()),
            captions_enabled: true,
            video: true,
            sharing: true,
            share_source_id: Some("monitor:1".into()),
            started_at_secs: 1_700_000_000,
            ..Default::default()
        };
        let entity = HuddleState::new(fixtures.clone(), snap, vec![peer.clone()], cx);
        entity.update(cx, |s, cx| {
            s.update_levels(
                HuddleAudioLevels {
                    local_rms: 0.35,
                    active_speakers: vec![(peer.clone(), 0.9)],
                    muted_peers: vec![],
                },
                cx,
            );
            s.update_video_frame(
                VideoTileKey::RemoteCamera(peer.clone()),
                &VideoFrame {
                    width: 4,
                    height: 4,
                    data: VideoFrameData::Bgra(Arc::new(vec![180u8; 64])),
                },
                cx,
            );
            s.apply_data_event(
                &HuddleDataEvent::Reaction {
                    user: peer.clone(),
                    emoji: "tada".into(),
                    kind: HuddleReactionKind::Standard,
                    emoji_url: None,
                    at_ms: 0,
                },
                cx,
            );
            s.apply_data_event(
                &HuddleDataEvent::Caption {
                    user: peer.clone(),
                    text: "Looks great!".into(),
                    is_partial: false,
                    at_ms: 0,
                    lang: Some("en".into()),
                },
                cx,
            );
            s.apply_data_event(
                &HuddleDataEvent::Draw {
                    user: peer.clone(),
                    message: HuddleDrawMessage::New {
                        item_id: "d1".into(),
                        segment: HuddleDrawSegment {
                            a: [0.1, 0.1],
                            b: [0.2, 0.3],
                            c: [0.4, 0.5],
                            d: [0.6, 0.7],
                        },
                    },
                    at_ms: 0,
                },
                cx,
            );
        });
        entity
    });

    let sent: Arc<Mutex<Vec<Command>>> = Arc::new(Mutex::new(Vec::new()));
    let sent_cb = sent.clone();
    let send: CommandForward = Arc::new(move |cmd| {
        sent_cb.lock().unwrap().push(cmd);
    });
    let on_jump: JumpHandler = Rc::new(|_, _, _, _| {});
    let on_open_canvas: CanvasOpenHandler = Rc::new(|_, _| {});

    let mut popout_slot: Option<Entity<PopoutWindow>> = None;
    let state_in = state.clone();
    let fixtures_in = fixtures.clone();
    let vcx = cx.add_window(|window, cx| {
        let win = cx.new(|cx| {
            PopoutWindow::new(
                PopoutRequest {
                    kind: PopoutKind::Huddle {
                        source: state_in.downgrade(),
                        on_jump,
                        on_open_canvas,
                    },
                    title: "Huddle".to_owned(),
                    fixtures: fixtures_in,
                    store: None,
                    team: None,
                    send,
                    later_sync: None,
                    display_id: None,
                },
                window,
                cx,
            )
        });
        popout_slot = Some(win.clone());
        gpui_kit::component::Root::new(win, window, cx)
    });
    let popout = popout_slot.unwrap();
    let mut vcx = gpui_kit::VisualTestContext::from_window(vcx.into(), cx);

    // Cycle themes, backgrounds, ALL drawers (Thread/Notes/Diagnostics), and ALL popovers
    // (Invite/Devices/Camera/Share/Reactions/Theme/More/Music) while drawing every frame cleanly.
    for (mode, bg, drawer, popover) in [
        (SlackTheme::Dark, None, None, None),
        (
            SlackTheme::Light,
            Some("meadow"),
            Some(HuddleDrawer::Thread),
            Some(HuddlePopover::Reactions),
        ),
        (
            SlackTheme::Dark,
            Some("midnight"),
            Some(HuddleDrawer::Notes),
            Some(HuddlePopover::Theme),
        ),
        (
            SlackTheme::Light,
            Some("meadow"),
            Some(HuddleDrawer::Captions),
            None,
        ),
        (
            SlackTheme::Dark,
            Some("midnight"),
            Some(HuddleDrawer::Captions),
            None,
        ),
        (
            SlackTheme::Light,
            Some("sky"),
            Some(HuddleDrawer::Diagnostics),
            Some(HuddlePopover::More),
        ),
        (
            SlackTheme::Dark,
            Some("forest"),
            None,
            Some(HuddlePopover::Share),
        ),
        (
            SlackTheme::Light,
            Some("sunset"),
            None,
            Some(HuddlePopover::Invite),
        ),
        (
            SlackTheme::Dark,
            Some("aurora"),
            None,
            Some(HuddlePopover::Devices),
        ),
        (
            SlackTheme::Light,
            Some("lavender"),
            None,
            Some(HuddlePopover::Camera),
        ),
        (SlackTheme::Dark, None, None, Some(HuddlePopover::Music)),
    ] {
        vcx.update(|window, cx| {
            theme::activate(mode, cx);
            state.update(cx, |s, cx| {
                s.set_background_local(bg.unwrap_or_default().to_owned(), cx);
            });
            popout.update(cx, |win, cx| {
                win.huddle_drawer = drawer;
                win.huddle_popover = popover;
                cx.notify();
            });
            let _ = window.draw(cx);
        });
    }

    // Also mount and draw `HuddleFloatingPanel` with draw mode on and off.
    let state_float = state.clone();
    let float_win = cx.add_window(|window, cx| {
        let panel = cx.new(|cx| HuddleFloatingPanel::new(state_float.downgrade(), window, cx));
        gpui_kit::component::Root::new(panel, window, cx)
    });
    let mut float_vcx = gpui_kit::VisualTestContext::from_window(float_win.into(), cx);
    float_vcx.update(|window, cx| {
        let _ = window.draw(cx);
        state.update(cx, |s, cx| s.set_draw_mode(true, cx));
        let _ = window.draw(cx);
        state.update(cx, |s, cx| s.set_draw_mode(false, cx));
        let _ = window.draw(cx);
    });
}

#[gpui::test]
fn huddle_popout_drawer_actions_escape_precedence_draw_end_and_session_switch_invariants(
    cx: &mut TestAppContext,
) {
    use gpui::{KeyDownEvent, Keystroke};
    use slackless_core::huddle::{HuddleDrawMessage, HuddleDrawSegment, HuddleSessionSnapshot};
    use slackless_core::{HuddleCommand, HuddleControlCommand, MessagingCommand};

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });
    let fixtures = Arc::new(crate::fixtures::load());
    let ch_a = fixtures.channels[0].id.clone();
    let ch_b = fixtures.channels[1].id.clone();
    let state = cx.update(|cx| {
        HuddleState::new(
            fixtures.clone(),
            HuddleSessionSnapshot {
                phase: slackless_core::huddle::HuddlePhase::Connected,
                channel: ch_a.clone(),
                call_id: "R_ACT".into(),
                thread_root_ts: Some(Ts::from("1700000010.000100")),
                ..Default::default()
            },
            vec![fixtures.self_user.clone()],
            cx,
        )
    });
    let sent: Arc<Mutex<Vec<Command>>> = Arc::new(Mutex::new(Vec::new()));
    let sent_cb = sent.clone();
    let send: CommandForward = Arc::new(move |cmd| sent_cb.lock().unwrap().push(cmd));
    let on_jump: JumpHandler = Rc::new(|_, _, _, _| {});
    let on_open_canvas: CanvasOpenHandler = Rc::new(|_, _| {});
    let mut popout_slot: Option<Entity<PopoutWindow>> = None;
    let state_in = state.clone();
    let fixtures_in = fixtures.clone();
    let win_handle = cx.add_window(|window, cx| {
        let win = cx.new(|cx| {
            PopoutWindow::new(
                PopoutRequest {
                    kind: PopoutKind::Huddle {
                        source: state_in.downgrade(),
                        on_jump,
                        on_open_canvas,
                    },
                    title: "Huddle".into(),
                    fixtures: fixtures_in,
                    store: None,
                    team: None,
                    send,
                    later_sync: None,
                    display_id: None,
                },
                window,
                cx,
            )
        });
        popout_slot = Some(win.clone());
        gpui_kit::component::Root::new(win, window, cx)
    });
    let popout = popout_slot.unwrap();
    let mut vcx = gpui_kit::VisualTestContext::from_window(win_handle.into(), cx);

    // 1. Message actions inside the Huddle thread drawer operate on huddle_thread_store_msgs
    //    (even though `self.messages` is empty for Huddle popouts).
    let ts_msg = Ts::from("1700000011.000100");
    let ts_eph = Ts::from("1700000012.000100");
    let msg = Message {
        ts: ts_msg.clone(),
        text: "Huddle note".into(),
        ..Default::default()
    };
    let eph = Message {
        ts: ts_eph.clone(),
        text: "Ephemeral".into(),
        ..Default::default()
    };
    vcx.update(|window, cx| {
        popout.update(cx, |win, cx| {
            assert!(win.messages.is_empty());
            win.huddle_thread_store_msgs = vec![msg.clone(), eph.clone()];
            win.handle_message_action(
                ch_a.clone(),
                msg.clone(),
                crate::actions::MessageAction::ToggleReaction("thumbsup".into()),
                window,
                cx,
            );
            assert_eq!(win.huddle_thread_store_msgs[0].reactions.len(), 1);
            win.handle_message_action(
                ch_a.clone(),
                eph.clone(),
                crate::actions::MessageAction::DismissEphemeral,
                window,
                cx,
            );
            assert_eq!(win.huddle_thread_store_msgs.len(), 1);
            // Pin / MarkUnread / Edit in huddle thread drawer operate on huddle_thread_store_msgs.
            win.huddle_thread_root_cache = Some(Ts::from("1700000010.000100"));
            win.handle_message_action(
                ch_a.clone(),
                msg.clone(),
                crate::actions::MessageAction::TogglePin,
                window,
                cx,
            );
            assert!(win.huddle_thread_store_msgs[0].pinned_to.contains(&ch_a));
            win.handle_message_action(
                ch_a.clone(),
                msg.clone(),
                crate::actions::MessageAction::MarkUnread,
                window,
                cx,
            );
            win.handle_message_action(
                ch_a.clone(),
                msg.clone(),
                crate::actions::MessageAction::Edit,
                window,
                cx,
            );
            assert!(win.editing.is_some());
            // Draw the huddle thread drawer with inline edit and then cancel edit via Escape.
            // Without a live MessageStore, `huddle_thread_messages` merges `huddle_thread_local`.
            win.huddle_thread_local.push(msg.clone());
            win.huddle_drawer = Some(HuddleDrawer::Thread);
        });
        let _ = window.draw(cx);
        popout.update(cx, |win, cx| {
            let esc_edit = KeyDownEvent {
                keystroke: Keystroke::parse("escape").unwrap(),
                is_held: false,
                prefer_character_input: false,
            };
            win.handle_huddle_key_down(&esc_edit, window, cx);
            assert!(win.editing.is_none());
        });
        let _ = window.draw(cx);
    });
    assert!(
        sent.lock().unwrap().iter().any(|c| matches!(
            c,
            Command::Messaging(MessagingCommand::AddReaction { name, .. }) if name == "thumbsup"
        )),
        "ToggleReaction in huddle thread drawer must emit AddReaction"
    );
    assert!(
        sent.lock().unwrap().iter().any(|c| matches!(
            c,
            Command::Messaging(MessagingCommand::SetPinned { pinned: true, .. })
        )),
        "TogglePin in huddle thread drawer must emit SetPinned"
    );
    assert!(
        sent.lock().unwrap().iter().any(|c| matches!(
            c,
            Command::Messaging(MessagingCommand::MarkThreadRead { thread_ts, .. })
                if thread_ts == &Ts::from("1700000010.000100")
        )),
        "MarkUnread in huddle thread drawer must emit MarkThreadRead for the huddle thread root"
    );

    // Right-clicking a message row in the huddle thread drawer opens its context menu cleanly.
    let row_center = vcx
        .debug_bounds("huddle-thread-row-1700000011.000100")
        .expect("huddle thread message row must be laid out with bounds")
        .center();
    let focus_before = vcx.update(|window, cx| window.focused(cx));
    vcx.simulate_mouse_down(
        row_center,
        gpui::MouseButton::Right,
        gpui::Modifiers::default(),
    );
    vcx.simulate_mouse_up(
        row_center,
        gpui::MouseButton::Right,
        gpui::Modifiers::default(),
    );
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    let focus_after = vcx.update(|window, cx| window.focused(cx));
    assert_ne!(
        focus_after, focus_before,
        "right-clicking a huddle thread message row must open and focus its context menu"
    );
    // Dismiss the context menu with Escape before testing drawer/popover Escape stack.
    vcx.simulate_keystrokes("escape");
    vcx.run_until_parked();

    // 2. Escape dismisses strictly one layer at a time: draw_mode (sending Draw End!) -> popover -> drawer.
    let esc = KeyDownEvent {
        keystroke: Keystroke::parse("escape").unwrap(),
        is_held: false,
        prefer_character_input: false,
    };
    vcx.update(|window, cx| {
        state.update(cx, |s, cx| s.set_draw_mode(true, cx));
        popout.update(cx, |win, cx| {
            win.huddle_draw_mode = true;
            win.huddle_drawing_active = true;
            win.huddle_draw_local_item = "screen-1".into();
            win.huddle_draw_local_segments.push(HuddleDrawSegment {
                a: [0.1, 0.1],
                b: [0.2, 0.2],
                c: [0.3, 0.3],
                d: [0.4, 0.4],
            });
            win.huddle_popover = Some(HuddlePopover::More);
            win.huddle_drawer = Some(HuddleDrawer::Thread);
            // 1st Escape exits draw mode and sends HuddleDrawMessage::End without closing popover/drawer.
            win.handle_huddle_key_down(&esc, window, cx);
            assert!(!win.huddle_draw_mode);
            assert!(!win.huddle_drawing_active);
            assert!(win.huddle_popover == Some(HuddlePopover::More));
            assert!(win.huddle_drawer == Some(HuddleDrawer::Thread));
            // 2nd Escape closes popover without closing drawer.
            win.handle_huddle_key_down(&esc, window, cx);
            assert!(win.huddle_popover.is_none());
            assert!(win.huddle_drawer == Some(HuddleDrawer::Thread));
            // 3rd Escape closes drawer.
            win.handle_huddle_key_down(&esc, window, cx);
            assert!(win.huddle_drawer.is_none());
        });
    });
    assert!(
        sent.lock().unwrap().iter().any(|c| matches!(
            c,
            Command::Huddle(HuddleCommand::Control(HuddleControlCommand::SendDraw(
                HuddleDrawMessage::End { item_id }
            ))) if item_id == "screen-1"
        )),
        "canceling an active stroke via Escape must send HuddleDrawMessage::End"
    );

    // 3. Switching huddle channel/root bumps reload_gen and clears cached huddle thread messages
    //    even while the drawer is closed.
    let gen_before = vcx.read(|cx| popout.read(cx).reload_gen);
    vcx.update(|_, cx| {
        popout.update(cx, |win, _| {
            win.huddle_thread_root_cache = Some(Ts::from("1700000010.000100"));
        });
        state.update(cx, |s, cx| {
            let mut snap = s.session().clone();
            snap.channel = ch_b.clone();
            snap.thread_root_ts = None;
            s.update_session(snap, cx);
        });
    });
    vcx.read(|cx| {
        let win = popout.read(cx);
        assert!(win.reload_gen > gen_before);
        assert!(win.huddle_thread_root_cache.is_none());
        assert!(win.huddle_thread_store_msgs.is_empty());
    });
}

#[gpui::test]
fn apply_refreshed_messages_does_not_scroll_to_bottom_on_tail_deletion(cx: &mut TestAppContext) {
    let fixtures = Arc::new(crate::fixtures::load());
    let ch = fixtures.channels[0].id.clone();
    cx.update(gpui_kit::init);
    let mut slot: Option<Entity<PopoutWindow>> = None;
    let handle = cx.add_window(|window, cx| {
        let win = cx.new(|cx| {
            PopoutWindow::new(
                PopoutRequest {
                    kind: PopoutKind::Conversation {
                        channel: ch.clone(),
                        on_jump: Rc::new(|_, _, _, _| {}),
                    },
                    title: "# general".into(),
                    fixtures: fixtures.clone(),
                    store: None,
                    team: None,
                    send: Arc::new(|_| {}),
                    later_sync: None,
                    display_id: None,
                },
                window,
                cx,
            )
        });
        slot = Some(win.clone());
        gpui_kit::component::Root::new(win, window, cx)
    });
    let popout = slot.unwrap();
    let mut vcx = gpui_kit::VisualTestContext::from_window(handle.into(), cx);
    let m1 = Message {
        ts: Ts::from("1700000001.000100"),
        text: "one".into(),
        ..Default::default()
    };
    let m2 = Message {
        ts: Ts::from("1700000002.000100"),
        text: "two".into(),
        ..Default::default()
    };
    vcx.update(|_, cx| {
        popout.update(cx, |win, cx| {
            win.apply_refreshed_messages(vec![m1.clone(), m2.clone()], cx);
            assert_eq!(win.messages.len(), 2);
            // Deleting the last message shrinks the tail; must update messages cleanly without panic.
            win.apply_refreshed_messages(vec![m1.clone()], cx);
            assert_eq!(win.messages.len(), 1);
        });
    });
}

#[gpui::test]
fn huddle_diagnostics_drawer_copies_sanitized_flight_recorder_trace(cx: &mut TestAppContext) {
    use crate::huddle_state::HuddleState;
    use slackless_core::huddle::HuddleSessionSnapshot;
    use slackless_core::huddle::flight_recorder::{
        FlightEvent, HuddleFlightRecorder, parse_trace_jsonl, set_active_recorder,
    };

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });
    let fixtures = Arc::new(crate::fixtures::load());
    let ch = fixtures.channels[0].id.clone();
    let huddle_state = cx.update(|cx| {
        HuddleState::new(
            fixtures.clone(),
            HuddleSessionSnapshot {
                phase: slackless_core::huddle::HuddlePhase::Connected,
                channel: ch.clone(),
                call_id: "R_TRACE".into(),
                ..Default::default()
            },
            vec![fixtures.self_user.clone()],
            cx,
        )
    });

    let mut slot: Option<Entity<PopoutWindow>> = None;
    let state_in = huddle_state.clone();
    let fixtures_in = fixtures.clone();
    let handle = cx.add_window(|window, cx| {
        let win = cx.new(|cx| {
            PopoutWindow::new(
                PopoutRequest {
                    kind: PopoutKind::Huddle {
                        source: state_in.downgrade(),
                        on_jump: Rc::new(|_, _, _, _| {}),
                        on_open_canvas: Rc::new(|_, _| {}),
                    },
                    title: "Huddle".into(),
                    fixtures: fixtures_in,
                    store: None,
                    team: None,
                    send: Arc::new(|_| {}),
                    later_sync: None,
                    display_id: None,
                },
                window,
                cx,
            )
        });
        slot = Some(win.clone());
        gpui_kit::component::Root::new(win, window, cx)
    });
    let popout = slot.unwrap();
    let mut vcx = gpui_kit::VisualTestContext::from_window(handle.into(), cx);

    // Seed an active in-memory flight recorder with a milestone event and open Diagnostics drawer.
    let rec = HuddleFlightRecorder::new_in_memory();
    rec.record(FlightEvent::PeerState {
        state: "Connected".into(),
    });
    set_active_recorder(Some(rec));

    vcx.update(|window, cx| {
        popout.update(cx, |win, cx| {
            win.huddle_drawer = Some(HuddleDrawer::Diagnostics);
            cx.notify();
        });
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();

    let btn_center = vcx
        .debug_bounds("huddle-diag-copy-trace")
        .expect("Copy huddle trace button must render in Diagnostics drawer")
        .center();
    vcx.simulate_click(btn_center, gpui::Modifiers::default());
    vcx.run_until_parked();

    let clip = vcx
        .read_from_clipboard()
        .and_then(|item| item.text())
        .expect("clicking Copy huddle trace must populate clipboard");
    let parsed = parse_trace_jsonl(&clip).expect("clipboard content must be valid JSONL trace");
    assert_eq!(parsed.len(), 1);
    assert!(matches!(
        &parsed[0].event,
        FlightEvent::PeerState { state } if state == "Connected"
    ));

    set_active_recorder(None);
}

#[gpui::test]
fn popout_activity_canvas_and_huddle_stage_popovers_render_and_dispatch_commands(
    cx: &mut TestAppContext,
) {
    use crate::huddle_state::HuddleState;
    use slackless_core::huddle::{
        HuddleAudioLevels, HuddleDrawMessage, HuddleDrawSegment, HuddlePhase, HuddleReactionKind,
        HuddleSessionSnapshot, VideoFrame, VideoFrameData, VideoTileKey,
    };
    use slackless_core::{Command, HuddleCommand, HuddleControlCommand};
    use std::cell::RefCell;

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });
    let fixtures = Arc::new(crate::fixtures::load());
    let ch = fixtures.channels[0].id.clone();

    // 1. PopoutKind::Canvas renders document & allows read-only inspection.
    let doc = crate::canvas::CanvasDoc::from_markdown(
        "Popout Spec".into(),
        "Live".into(),
        "# Popout Spec\n\nDetails here.",
    );
    let fx_c = fixtures.clone();
    let ch_c = ch.clone();
    let win_c = cx.add_window(move |window, cx| {
        let win = cx.new(|cx| {
            PopoutWindow::new(
                PopoutRequest {
                    kind: PopoutKind::Canvas {
                        doc,
                        file_id: Some("F0POP".into()),
                        channel: Some(ch_c),
                        open_browser_url: Some("https://acme.slack.com/docs/T1/F0POP".into()),
                        on_jump: Rc::new(|_, _, _, _| {}),
                    },
                    title: "Popout Spec".into(),
                    fixtures: fx_c,
                    store: None,
                    team: None,
                    send: Arc::new(|_| {}),
                    later_sync: None,
                    display_id: None,
                },
                window,
                cx,
            )
        });
        gpui_kit::component::Root::new(win, window, cx)
    });
    let mut vcx_c = gpui_kit::VisualTestContext::from_window(win_c.into(), cx);
    vcx_c.update(|window, cx| {
        let _ = window.draw(cx);
    });

    // 2. PopoutKind::Huddle with remote camera, remote screen share, annotations, reactions, and popovers.
    let sent: Arc<std::sync::Mutex<Vec<Command>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
    let sent_cb = sent.clone();
    let peer = fixtures
        .people()
        .find(|u| u.id != fixtures.self_user)
        .map(|u| u.id.clone())
        .unwrap_or_else(|| slackless_core::types::UserId::from("U0PEER"));
    let huddle_state = cx.update(|cx| {
        let st = HuddleState::new(
            fixtures.clone(),
            HuddleSessionSnapshot {
                phase: HuddlePhase::Connected,
                channel: ch.clone(),
                call_id: "R_STAGE".into(),
                topic: Some("Design critique".into()),
                video: true,
                sharing: false,
                captions_enabled: true,
                ..Default::default()
            },
            vec![fixtures.self_user.clone(), peer.clone()],
            cx,
        );
        let vs = st.read(cx).video_store();
        vs.update(cx, |store, cx| {
            let _ = store.register_popout(cx);
        });
        st.update(cx, |h, cx| {
            let frame = VideoFrame {
                width: 4,
                height: 4,
                data: VideoFrameData::Bgra(Arc::new(vec![180u8; 4 * 4 * 4])),
            };
            h.update_video_frame(VideoTileKey::RemoteCamera(peer.clone()), &frame, cx);
            h.update_video_frame(VideoTileKey::RemoteScreen(peer.clone()), &frame, cx);
            h.update_levels(
                HuddleAudioLevels {
                    local_rms: 0.3,
                    active_speakers: vec![(peer.clone(), 0.9)],
                    muted_peers: vec![],
                },
                cx,
            );
            h.apply_data_event(
                &slackless_core::huddle::HuddleDataEvent::Reaction {
                    user: peer.clone(),
                    emoji: "tada".into(),
                    kind: HuddleReactionKind::Standard,
                    emoji_url: None,
                    at_ms: 0,
                },
                cx,
            );
            h.apply_data_event(
                &slackless_core::huddle::HuddleDataEvent::Draw {
                    user: peer.clone(),
                    message: HuddleDrawMessage::New {
                        item_id: "s1".into(),
                        segment: HuddleDrawSegment {
                            a: [0.1, 0.1],
                            b: [0.2, 0.3],
                            c: [0.4, 0.5],
                            d: [0.6, 0.7],
                        },
                    },
                    at_ms: 0,
                },
                cx,
            );
        });
        st
    });

    let slot: Rc<RefCell<Option<Entity<PopoutWindow>>>> = Rc::new(RefCell::new(None));
    let slot_in = slot.clone();
    let state_in = huddle_state.clone();
    let fx_h = fixtures.clone();
    let win_h = cx.add_window(move |window, cx| {
        let win = cx.new(|cx| {
            PopoutWindow::new(
                PopoutRequest {
                    kind: PopoutKind::Huddle {
                        source: state_in.downgrade(),
                        on_jump: Rc::new(|_, _, _, _| {}),
                        on_open_canvas: Rc::new(|_, _| {}),
                    },
                    title: "Huddle Stage".into(),
                    fixtures: fx_h,
                    store: None,
                    team: None,
                    send: Arc::new(move |cmd| sent_cb.lock().expect("lock").push(cmd)),
                    later_sync: None,
                    display_id: None,
                },
                window,
                cx,
            )
        });
        *slot_in.borrow_mut() = Some(win.clone());
        gpui_kit::component::Root::new(win, window, cx)
    });
    let popout = slot.borrow_mut().take().expect("mounted PopoutWindow");
    let mut vcx_h = gpui_kit::VisualTestContext::from_window(win_h.into(), cx);

    // Every anchored HuddlePopover renders its popover surface; Share renders its modal.
    for (name, pop) in [
        ("More", HuddlePopover::More),
        ("Camera", HuddlePopover::Camera),
        ("Reactions", HuddlePopover::Reactions),
        ("Theme", HuddlePopover::Theme),
        ("Invite", HuddlePopover::Invite),
        ("Devices", HuddlePopover::Devices),
    ] {
        vcx_h.update(|window, cx| {
            popout.update(cx, |w, cx| {
                w.huddle_popover = Some(pop);
                cx.notify();
            });
            let _ = window.draw(cx);
        });
        assert!(
            vcx_h
                .debug_bounds("popout-huddle-popover-surface")
                .is_some(),
            "popover {name} must render popout-huddle-popover-surface"
        );
    }

    // Escape dismisses overlays strictly top-down: popover first, leaving drawer open, then drawer.
    let esc_key = gpui::KeyDownEvent {
        keystroke: gpui::Keystroke::parse("escape").expect("escape key"),
        is_held: false,
        prefer_character_input: false,
    };
    vcx_h.update(|window, cx| {
        popout.update(cx, |w, cx| {
            w.huddle_drawer = Some(HuddleDrawer::Diagnostics);
            w.huddle_popover = Some(HuddlePopover::Share);
            cx.notify();
        });
        let _ = window.draw(cx);
        popout.update(cx, |w, cx| w.handle_huddle_key_down(&esc_key, window, cx));
        assert!(
            popout.read(cx).huddle_popover.is_none(),
            "first Escape must close the active Share popover"
        );
        assert!(
            matches!(
                popout.read(cx).huddle_drawer,
                Some(HuddleDrawer::Diagnostics)
            ),
            "first Escape must keep the underlying drawer open"
        );
        popout.update(cx, |w, cx| w.handle_huddle_key_down(&esc_key, window, cx));
        assert!(
            popout.read(cx).huddle_drawer.is_none(),
            "second Escape must close the drawer"
        );
        let _ = window.draw(cx);
    });

    // Clicking the camera button toggles video off and dispatches HuddleControlCommand::SetCamera.
    vcx_h.update(|window, cx| {
        popout.update(cx, |w, cx| {
            w.huddle_selected_camera = Some(0);
            cx.notify();
        });
        let _ = window.draw(cx);
    });
    let video_pt = vcx_h
        .debug_bounds("popout-huddle-video")
        .expect("camera toggle button must render")
        .center();
    vcx_h.simulate_click(video_pt, gpui::Modifiers::default());
    vcx_h.run_until_parked();
    let cmds = sent.lock().expect("lock");
    assert!(
        cmds.iter().any(|c| matches!(
            c,
            Command::Huddle(HuddleCommand::Control(HuddleControlCommand::SetCamera {
                enabled: false,
                device_index: Some(0),
                ..
            }))
        )),
        "clicking camera button while video=true must dispatch SetCamera(false), got: {:?}",
        *cmds
    );
}

#[gpui::test]
fn popout_activity_body_message_actions_and_secret_guard_dispatch_expected_outcomes(
    cx: &mut TestAppContext,
) {
    use gpui_kit::component::WindowExt as _;
    use slackless_core::MessagingCommand;
    use slackless_core::api::MessageContent;
    use std::cell::RefCell;

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });
    let fixtures = Arc::new(crate::fixtures::load());
    let ch = fixtures.channels[0].id.clone();

    // 1. PopoutKind::Activity renders live ActivityFeed entries cleanly.
    let feed = cx.update(|cx| crate::activity::ActivityFeed::new(fixtures.clone(), cx));
    let feed_in = feed.clone();
    let fx_a = fixtures.clone();
    let win_a = cx.add_window(move |window, cx| {
        let win = cx.new(|cx| {
            PopoutWindow::new(
                PopoutRequest {
                    kind: PopoutKind::Activity {
                        source: feed_in.downgrade(),
                        on_jump: Rc::new(|_, _, _, _| {}),
                    },
                    title: "Activity".into(),
                    fixtures: fx_a,
                    store: None,
                    team: None,
                    send: Arc::new(|_| {}),
                    later_sync: None,
                    display_id: None,
                },
                window,
                cx,
            )
        });
        gpui_kit::component::Root::new(win, window, cx)
    });
    let mut vcx_a = gpui_kit::VisualTestContext::from_window(win_a.into(), cx);
    vcx_a.update(|window, cx| {
        let _ = window.draw(cx);
    });

    // 2. PopoutKind::Conversation: message actions emit exact commands/jumps & secret-guard blocks leaked token.
    let sent: Arc<std::sync::Mutex<Vec<Command>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
    let sent_cb = sent.clone();
    type JumpLog = Rc<RefCell<Vec<(ChannelId, Option<Ts>, bool)>>>;
    let jumped: JumpLog = Rc::new(RefCell::new(Vec::new()));
    let jumped_cb = jumped.clone();
    let slot: Rc<RefCell<Option<Entity<PopoutWindow>>>> = Rc::new(RefCell::new(None));
    let slot_in = slot.clone();
    let ch_in = ch.clone();
    let fx_c = fixtures.clone();
    let win_c = cx.add_window(move |window, cx| {
        let win = cx.new(|cx| {
            PopoutWindow::new(
                PopoutRequest {
                    kind: PopoutKind::Conversation {
                        channel: ch_in,
                        on_jump: Rc::new(move |c, ts, open_t, _| {
                            jumped_cb.borrow_mut().push((c, ts, open_t));
                        }),
                    },
                    title: "#general".into(),
                    fixtures: fx_c,
                    store: None,
                    team: None,
                    send: Arc::new(move |cmd| sent_cb.lock().expect("lock").push(cmd)),
                    later_sync: None,
                    display_id: None,
                },
                window,
                cx,
            )
        });
        *slot_in.borrow_mut() = Some(win.clone());
        gpui_kit::component::Root::new(win, window, cx)
    });
    let popout = slot.borrow_mut().take().expect("mounted PopoutWindow");
    let mut vcx_c = gpui_kit::VisualTestContext::from_window(win_c.into(), cx);

    let msg = vcx_c.update(|window, cx| {
        let _ = window.draw(cx);
        popout
            .read(cx)
            .messages
            .first()
            .cloned()
            .expect("fixture conversation must have at least one message")
    });
    vcx_c.update(|window, cx| {
        for action in [
            crate::actions::MessageAction::React("rocket".into()),
            crate::actions::MessageAction::ToggleReaction("rocket".into()),
            crate::actions::MessageAction::SaveForLater,
            crate::actions::MessageAction::SaveForLater,
            crate::actions::MessageAction::CopyText,
            crate::actions::MessageAction::CopyLink,
            crate::actions::MessageAction::Forward,
            crate::actions::MessageAction::ReplyInThread,
        ] {
            popout.update(cx, |w, cx| {
                w.handle_message_action(ch.clone(), msg.clone(), action, window, cx);
            });
        }
        // Leaked Slack token must be blocked by secret guard and open a confirmation dialog.
        let leaked = format!(
            "token={}",
            ["xoxb", "1234567890", "abcdefghij123456"].join("-")
        );
        popout.update(cx, |w, cx| {
            w.send_content_guarded(MessageContent::plain(leaked), Some(window), cx);
        });
        let _ = window.draw(cx);
        assert!(
            window.has_active_dialog(cx),
            "secret-like token in popout composer must open confirmation dialog instead of sending"
        );
    });
    let cmds = sent.lock().expect("lock");
    assert!(cmds.iter().any(|c| matches!(
        c,
        Command::Messaging(MessagingCommand::AddReaction { name, .. }) if name == "rocket"
    )));
    assert!(cmds.iter().any(|c| matches!(
        c,
        Command::Messaging(MessagingCommand::RemoveReaction { name, .. }) if name == "rocket"
    )));
    assert!(
        cmds.iter()
            .any(|c| matches!(c, Command::Messaging(MessagingCommand::SaveItem { .. })))
    );
    assert!(cmds.iter().any(|c| matches!(
        c,
        Command::Messaging(MessagingCommand::DeleteSavedItem { .. })
    )));
    assert!(
        !cmds
            .iter()
            .any(|c| matches!(c, Command::Messaging(MessagingCommand::SendMessage { .. }))),
        "secret-guarded message must NOT be sent before confirmation"
    );
    assert_eq!(
        jumped.borrow().len(),
        1,
        "ReplyInThread in popout must invoke on_jump once"
    );
}

#[gpui::test]
fn popout_later_canvas_files_and_huddle_popovers_and_stage_draw_emit_commands(
    cx: &mut TestAppContext,
) {
    use gpui::{Modifiers, MouseButton};
    use slackless_core::huddle::{
        HuddleDataEvent, HuddleDrawMessage, HuddlePhase, HuddleSessionSnapshot, ScreenSource,
        VideoFrame, VideoTileKey,
    };
    use slackless_core::{CollabCommand, HuddleCommand, HuddleControlCommand};
    use std::cell::RefCell;

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });
    let fixtures = Arc::new(crate::fixtures::load());
    let ch = fixtures.channels[0].id.clone();

    // 1. PopoutKind::Later renders saved items and clicking an item invokes on_jump.
    let later_view = cx.update(|cx| {
        let lv = crate::later::LaterView::new(cx);
        lv.update(cx, |v, cx| v.add_todo("Follow up on deploy".into(), cx));
        lv
    });
    type JumpLog = Rc<RefCell<Vec<(ChannelId, Option<Ts>, bool)>>>;
    let jumped: JumpLog = Rc::new(RefCell::new(Vec::new()));
    let jumped_cb = jumped.clone();
    let fx_l = fixtures.clone();
    let lv_in = later_view.clone();
    let win_l = cx.add_window(move |window, cx| {
        let win = cx.new(|cx| {
            PopoutWindow::new(
                PopoutRequest {
                    kind: PopoutKind::Later {
                        source: lv_in.downgrade(),
                        on_jump: Rc::new(move |c, ts, t, _| {
                            jumped_cb.borrow_mut().push((c, ts, t));
                        }),
                    },
                    title: "Later".into(),
                    fixtures: fx_l,
                    store: None,
                    team: None,
                    send: Arc::new(|_| {}),
                    later_sync: None,
                    display_id: None,
                },
                window,
                cx,
            )
        });
        gpui_kit::component::Root::new(win, window, cx)
    });
    let mut vcx_l = gpui_kit::VisualTestContext::from_window(win_l.into(), cx);
    vcx_l.update(|window, cx| {
        let _ = window.draw(cx);
    });
    let later_pt = vcx_l
        .debug_bounds("popout-later-0")
        .expect("saved item row 0 in Later popout")
        .center();
    vcx_l.simulate_click(later_pt, Modifiers::default());
    vcx_l.run_until_parked();
    assert_eq!(
        jumped.borrow().len(),
        1,
        "clicking a Later popout item must jump to its message"
    );

    // 2. PopoutKind::Canvas wires live canvas callbacks to CollabCommand (Comments click -> LoadCanvasComments).
    let canvas_cmds: Arc<std::sync::Mutex<Vec<Command>>> =
        Arc::new(std::sync::Mutex::new(Vec::new()));
    let canvas_cmds_cb = canvas_cmds.clone();
    let fx_c = fixtures.clone();
    let ch_c = ch.clone();
    let win_c = cx.add_window(move |window, cx| {
        let doc = crate::canvas::CanvasDoc::from_markdown(
            "Popout Spec".into(),
            "Live".into(),
            "# Popout Spec\n\nBody text",
        );
        let win = cx.new(|cx| {
            PopoutWindow::new(
                PopoutRequest {
                    kind: PopoutKind::Canvas {
                        doc,
                        file_id: Some("F0PCAN".into()),
                        channel: Some(ch_c),
                        open_browser_url: Some("https://acme.slack.com/docs/T01/F0PCAN".into()),
                        on_jump: Rc::new(|_, _, _, _| {}),
                    },
                    title: "Popout Spec".into(),
                    fixtures: fx_c,
                    store: None,
                    team: None,
                    send: Arc::new(move |cmd| canvas_cmds_cb.lock().expect("lock").push(cmd)),
                    later_sync: None,
                    display_id: None,
                },
                window,
                cx,
            )
        });
        gpui_kit::component::Root::new(win, window, cx)
    });
    let mut vcx_c = gpui_kit::VisualTestContext::from_window(win_c.into(), cx);
    vcx_c.update(|window, cx| {
        let _ = window.draw(cx);
    });
    let cmt_pt = vcx_c
        .debug_bounds("canvas-comments-F0PCAN")
        .expect("Comments button inside Canvas popout")
        .center();
    vcx_c.simulate_click(cmt_pt, Modifiers::default());
    vcx_c.run_until_parked();
    assert!(
        canvas_cmds.lock().expect("lock").iter().any(|c| matches!(
            c,
            Command::Collab(CollabCommand::LoadCanvasComments { canvas_id }) if canvas_id == "F0PCAN"
        )),
        "clicking Comments in Canvas popout must emit LoadCanvasComments"
    );
    vcx_c.update(|_, cx| crate::canvas::clear_ui_store(cx));

    // 3. PopoutKind::Files renders workspace files cleanly and preserves file list.
    let fx_f = fixtures.clone();
    let slot_f: Rc<RefCell<Option<Entity<PopoutWindow>>>> = Rc::new(RefCell::new(None));
    let slot_f_in = slot_f.clone();
    let win_f = cx.add_window(move |window, cx| {
        let files_page = crate::files_page::FilesPage::new(fx_f.clone(), window, cx);
        let win = cx.new(|cx| {
            PopoutWindow::new(
                PopoutRequest {
                    kind: PopoutKind::Files {
                        source: files_page.downgrade(),
                        on_jump: Rc::new(|_, _, _, _| {}),
                    },
                    title: "Files".into(),
                    fixtures: fx_f,
                    store: None,
                    team: None,
                    send: Arc::new(|_| {}),
                    later_sync: None,
                    display_id: None,
                },
                window,
                cx,
            )
        });
        *slot_f_in.borrow_mut() = Some(win.clone());
        gpui_kit::component::Root::new(win, window, cx)
    });
    let pop_f = slot_f.borrow_mut().take().expect("mounted Files popout");
    let mut vcx_f = gpui_kit::VisualTestContext::from_window(win_f.into(), cx);
    vcx_f.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(matches!(pop_f.read(cx).kind, PopoutKind::Files { .. }));
    });

    // 4. PopoutKind::Huddle: click actions inside More, Camera, Reactions, Theme, Invite, Share
    //    popovers and draw a multi-point stroke on a live screen-share stage pane.
    let sent: Arc<std::sync::Mutex<Vec<Command>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
    let sent_cb = sent.clone();
    let peer_uid = fixtures
        .channels
        .iter()
        .find_map(|c| c.user.clone().filter(|u| *u != fixtures.self_user))
        .unwrap_or_else(|| slackless_core::types::UserId::from("U0PEER"));
    let snap = HuddleSessionSnapshot {
        phase: HuddlePhase::Connected,
        channel: ch.clone(),
        video: true,
        ..Default::default()
    };
    let dock = cx.update(|cx| {
        crate::huddle_state::HuddleState::new(
            fixtures.clone(),
            snap,
            vec![fixtures.self_user.clone(), peer_uid.clone()],
            cx,
        )
    });
    let dock_in = dock.clone();
    let fx_h = fixtures.clone();
    let slot_h: Rc<RefCell<Option<Entity<PopoutWindow>>>> = Rc::new(RefCell::new(None));
    let slot_h_in = slot_h.clone();
    let win_h = cx.open_window(
        gpui::size(gpui::px(1100.), gpui::px(820.)),
        move |window, cx| {
            let win = cx.new(|cx| {
                PopoutWindow::new(
                    PopoutRequest {
                        kind: PopoutKind::Huddle {
                            source: dock_in.downgrade(),
                            on_jump: Rc::new(|_, _, _, _| {}),
                            on_open_canvas: Rc::new(|_, _| {}),
                        },
                        title: "Huddle".into(),
                        fixtures: fx_h,
                        store: None,
                        team: None,
                        send: Arc::new(move |cmd| sent_cb.lock().expect("lock").push(cmd)),
                        later_sync: None,
                        display_id: None,
                    },
                    window,
                    cx,
                )
            });
            *slot_h_in.borrow_mut() = Some(win.clone());
            gpui_kit::component::Root::new(win, window, cx)
        },
    );
    let pop_h = slot_h.borrow_mut().take().expect("mounted Huddle popout");
    let mut vcx_h = gpui_kit::VisualTestContext::from_window(win_h.into(), cx);

    // Click through More popover actions: Notes drawer, Live Captions, Background Music, Copy Link.
    for selector in [
        "popout-huddle-canvas",
        "popout-huddle-cc",
        "popout-huddle-music",
        "popout-huddle-copy-link",
    ] {
        vcx_h.update(|window, cx| {
            pop_h.update(cx, |w, cx| {
                w.huddle_popover = Some(HuddlePopover::More);
                cx.notify();
            });
            let _ = window.draw(cx);
        });
        let pt = vcx_h.debug_bounds(selector).expect(selector).center();
        vcx_h.simulate_click(pt, Modifiers::default());
        vcx_h.run_until_parked();
    }

    // Click Camera blur, Reactions (emoji, effect, sticky), Theme, Invite, and Share modal confirm.
    let popover_clicks: [(&str, HuddlePopover, &'static str); 6] = [
        ("blur", HuddlePopover::Camera, "popout-huddle-cam-blur"),
        ("react", HuddlePopover::Reactions, "popout-huddle-react-0"),
        ("effect", HuddlePopover::Reactions, "popout-huddle-effect-0"),
        ("sticky", HuddlePopover::Reactions, "popout-huddle-sticky-0"),
        ("theme", HuddlePopover::Theme, "popout-huddle-theme-0"),
        ("invite", HuddlePopover::Invite, "popout-huddle-inv-0"),
    ];
    // The theme picker lists Slack's catalogue (`huddles.listBackgrounds`).
    vcx_h.update(|_, cx| {
        cx.set_global(crate::huddle_state::HuddleBackgrounds(
            vec![slackless_core::api::HuddleBackground {
                id: "GRADIENT_03".into(),
                name: "Midnight".into(),
                category_name: "Colors".into(),
                ..Default::default()
            }]
            .into(),
        ));
    });
    for (label, pop, sel) in popover_clicks {
        vcx_h.update(|window, cx| {
            pop_h.update(cx, |w, cx| {
                w.huddle_popover = Some(pop);
                cx.notify();
            });
            let _ = window.draw(cx);
        });
        let pt = vcx_h.debug_bounds(sel).expect(label).center();
        vcx_h.simulate_click(pt, Modifiers::default());
        vcx_h.run_until_parked();
    }

    // Share modal with populated screen + window sources: confirm selected screen share.
    vcx_h.update(|window, cx| {
        pop_h.update(cx, |w, cx| {
            w.huddle_screens = vec![
                ScreenSource {
                    id: "monitor:1".into(),
                    name: "Built-in Display".into(),
                    is_monitor: true,
                    width: 1920,
                    height: 1080,
                },
                ScreenSource {
                    id: "window:99".into(),
                    name: "Terminal".into(),
                    is_monitor: false,
                    width: 1280,
                    height: 720,
                },
            ];
            w.huddle_share_selected = Some("monitor:1".into());
            w.huddle_popover = Some(HuddlePopover::Share);
            cx.notify();
        });
        let _ = window.draw(cx);
    });
    let confirm_share = vcx_h
        .debug_bounds("popout-share-modal-confirm")
        .expect("share confirm button")
        .center();
    vcx_h.simulate_click(confirm_share, Modifiers::default());
    vcx_h.run_until_parked();

    // Feed a remote screen-share frame + remote cursor, enable draw mode, drag a multi-point stroke.
    let bgra = vec![128u8; 64 * 36 * 4];
    let frame = VideoFrame::from_bgra(64, 36, bgra);
    vcx_h.update(|_window, cx| {
        dock.update(cx, |d, cx| {
            d.update_video_frame(VideoTileKey::RemoteScreen(peer_uid.clone()), &frame, cx);
            d.apply_data_event(
                &HuddleDataEvent::Draw {
                    user: peer_uid.clone(),
                    message: HuddleDrawMessage::Position {
                        item_id: String::new(),
                        x: 0.4,
                        y: 0.4,
                    },
                    at_ms: 100,
                },
                cx,
            );
            d.set_draw_mode(true, cx);
        });
    });
    vcx_h.run_until_parked();
    vcx_h.update(|window, cx| {
        pop_h.update(cx, |_, cx| cx.notify());
        let _ = window.draw(cx);
    });
    let stage = vcx_h
        .debug_bounds("popout-huddle-stage-pane-0")
        .expect("remote screen-share stage pane");
    let p0 = gpui::point(stage.origin.x + px(40.), stage.origin.y + px(40.));
    let p1 = gpui::point(stage.origin.x + px(90.), stage.origin.y + px(60.));
    let p2 = gpui::point(stage.origin.x + px(140.), stage.origin.y + px(90.));
    vcx_h.simulate_mouse_down(p0, MouseButton::Left, Modifiers::default());
    vcx_h.simulate_mouse_move(p1, Some(MouseButton::Left), Modifiers::default());
    vcx_h.simulate_mouse_move(p2, Some(MouseButton::Left), Modifiers::default());
    vcx_h.simulate_mouse_up(p2, MouseButton::Left, Modifiers::default());
    vcx_h.run_until_parked();

    let cmds = sent.lock().expect("lock");
    assert!(
        cmds.iter()
            .any(|c| matches!(c, Command::Huddle(HuddleCommand::SetCaptions(true))))
    );
    assert!(cmds.iter().any(|c| matches!(
        c,
        Command::Huddle(HuddleCommand::Control(HuddleControlCommand::SetJukebox(
            Some(_)
        )))
    )));
    assert!(cmds.iter().any(|c| matches!(
        c,
        Command::Huddle(HuddleCommand::Control(
            HuddleControlCommand::SetBlurBackground(true)
        ))
    )));
    assert!(cmds.iter().any(|c| matches!(
        c,
        Command::Huddle(HuddleCommand::Control(
            HuddleControlCommand::SendReaction { .. }
        ))
    )));
    assert!(
        cmds.iter().any(|c| matches!(
            c,
            Command::Huddle(HuddleCommand::SetBackground(id)) if id == "GRADIENT_03"
        )),
        "a picked theme sends Slack's own background id"
    );
    assert!(
        cmds.iter()
            .any(|c| matches!(c, Command::Huddle(HuddleCommand::Invite { .. })))
    );
    assert!(cmds.iter().any(|c| matches!(
        c,
        Command::Huddle(HuddleCommand::Control(
            HuddleControlCommand::SetScreenShare {
                source_id: Some(_),
                ..
            }
        ))
    )));
    assert!(cmds.iter().any(|c| matches!(
        c,
        Command::Huddle(HuddleCommand::Control(HuddleControlCommand::SendDraw(
            HuddleDrawMessage::New { .. }
        )))
    )));
    assert!(cmds.iter().any(|c| matches!(
        c,
        Command::Huddle(HuddleCommand::Control(HuddleControlCommand::SendDraw(
            HuddleDrawMessage::End { .. }
        )))
    )));
}

#[gpui::test]
fn popout_channel_actions_broadcast_restore_and_huddle_drawers_prune_echoed_locals(
    cx: &mut TestAppContext,
) {
    use gpui_kit::component::WindowExt as _;
    use slackless_core::huddle::HuddleSessionSnapshot;

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });
    let mut fx = crate::fixtures::load();
    fx.sample = false;
    let ch = fx.channels[0].id.clone();
    let me = fx.self_user.clone();
    let msg_ts = Ts::from("1700005000.000100");
    let msg = slackless_core::types::Message {
        ts: msg_ts.clone(),
        user: Some(me.clone()),
        text: "Popout channel test message".into(),
        ..Default::default()
    };
    fx.messages.insert(ch.clone(), vec![msg.clone()]);
    let fx = Arc::new(fx);

    let sent: Arc<Mutex<Vec<Command>>> = Arc::new(Mutex::new(Vec::new()));
    let sent_cb = sent.clone();
    let send: CommandForward = Arc::new(move |cmd| {
        sent_cb.lock().expect("lock").push(cmd);
    });
    let on_jump: JumpHandler = Rc::new(|_, _, _, _| {});

    let pop_slot: std::rc::Rc<std::cell::RefCell<Option<Entity<PopoutWindow>>>> =
        std::rc::Rc::new(std::cell::RefCell::new(None));
    let slot_in = pop_slot.clone();
    let fx_in = fx.clone();
    let ch_in = ch.clone();
    let send_in = send.clone();
    let win = cx.open_window(
        gpui::size(gpui::px(820.), gpui::px(680.)),
        move |window, cx| {
            let pop = cx.new(|cx| {
                PopoutWindow::new(
                    PopoutRequest {
                        kind: PopoutKind::Conversation {
                            channel: ch_in,
                            on_jump,
                        },
                        title: "# general".to_owned(),
                        fixtures: fx_in,
                        store: None,
                        team: None,
                        send: send_in,
                        later_sync: None,
                        display_id: None,
                    },
                    window,
                    cx,
                )
            });
            *slot_in.borrow_mut() = Some(pop.clone());
            gpui_kit::component::Root::new(pop, window, cx)
        },
    );
    let pop = pop_slot.borrow_mut().take().expect("mounted PopoutWindow");
    let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);

    // 1. Channel popout message actions: CopyLink, CopyText, React, TogglePin, SaveForLater, Delete dialog.
    vcx.update(|window, cx| {
        pop.update(cx, |w, cx| {
            for action in [
                crate::actions::MessageAction::CopyLink,
                crate::actions::MessageAction::CopyText,
                crate::actions::MessageAction::React("thumbsup".into()),
                crate::actions::MessageAction::TogglePin,
                crate::actions::MessageAction::SaveForLater,
                crate::actions::MessageAction::RemindMe(crate::later::Remind::InTwentyMinutes),
            ] {
                w.handle_message_action(ch.clone(), msg.clone(), action, window, cx);
            }
        });
        assert!(
            cx.read_from_clipboard()
                .and_then(|c| c.text())
                .is_some_and(|t| t.contains("Popout channel test message")),
            "CopyText must copy message body to clipboard"
        );
        pop.update(cx, |w, cx| {
            w.handle_message_action(
                ch.clone(),
                msg.clone(),
                crate::actions::MessageAction::Delete,
                window,
                cx,
            );
        });
        let _ = window.draw(cx);
        assert!(
            window.has_active_dialog(cx),
            "MessageAction::Delete in popout must open confirmation dialog"
        );
        window.close_dialog(cx);

        // Submitting a secret-like draft triggers send_guarded -> confirm_secret_send_dialog;
        // pressing Escape cancels and invokes restore_outgoing_draft into the popout composer.
        pop.update(cx, |w, cx| {
            let comp = w.composer.as_ref().expect("composer").clone();
            comp.update(cx, |_, cx| {
                cx.emit(crate::composer::ComposerEvent::Submit(
                    slackless_core::api::MessageContent::plain(
                        "secret xoxb-1234567890-1234567890-abcdef123456",
                    ),
                ));
            });
        });
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(
            window.has_active_dialog(cx),
            "sending a Slack token in popout must open secret confirmation dialog"
        );
    });
    vcx.simulate_keystrokes("escape");
    vcx.run_until_parked();
    vcx.update(|_, cx| {
        assert!(
            pop.read(cx)
                .composer
                .as_ref()
                .expect("composer")
                .read(cx)
                .text()
                .contains("xoxb-1234567890"),
            "canceling secret dialog must restore draft into popout composer"
        );
    });
    {
        let cmds = sent.lock().expect("lock");
        assert!(cmds.iter().any(|c| matches!(
            c,
            Command::Messaging(MessagingCommand::AddReaction { name, .. }) if name == "thumbsup"
        )));
    }

    // 2. PopoutKind::Huddle drawer cache pruning: `prune_echoed_huddle_locals_from_cache` removes
    //    local optimistic messages once echoed by store_msgs, keeping un-echoed local drafts.
    let h_state = vcx.update(|_, cx| {
        crate::huddle_state::HuddleState::new(
            fx.clone(),
            HuddleSessionSnapshot::default(),
            vec![me.clone()],
            cx,
        )
    });
    let h_slot: std::rc::Rc<std::cell::RefCell<Option<Entity<PopoutWindow>>>> =
        std::rc::Rc::new(std::cell::RefCell::new(None));
    let h_in = h_slot.clone();
    let h_win = cx.open_window(
        gpui::size(gpui::px(900.), gpui::px(700.)),
        move |window, cx| {
            let pop_h = cx.new(|cx| {
                PopoutWindow::new(
                    PopoutRequest {
                        kind: PopoutKind::Huddle {
                            source: h_state.downgrade(),
                            on_jump: Rc::new(|_, _, _, _| {}),
                            on_open_canvas: Rc::new(|_, _| {}),
                        },
                        title: "Huddle".to_owned(),
                        fixtures: fx,
                        store: None,
                        team: None,
                        send,
                        later_sync: None,
                        display_id: None,
                    },
                    window,
                    cx,
                )
            });
            *h_in.borrow_mut() = Some(pop_h.clone());
            gpui_kit::component::Root::new(pop_h, window, cx)
        },
    );
    let pop_h = h_slot.borrow_mut().take().expect("mounted huddle popout");
    let mut vcx_h = gpui_kit::VisualTestContext::from_window(h_win.into(), cx);
    vcx_h.update(|window, cx| {
        pop_h.update(cx, |w, cx| {
            w.huddle_thread_local = vec![
                slackless_core::types::Message {
                    ts: Ts::from("1700006000.000100"),
                    user: Some(me.clone()),
                    text: "Already echoed".into(),
                    ..Default::default()
                },
                slackless_core::types::Message {
                    ts: Ts::from("1700006005.000100"),
                    user: Some(me.clone()),
                    text: "Still pending".into(),
                    ..Default::default()
                },
            ];
            w.huddle_thread_store_msgs = vec![slackless_core::types::Message {
                ts: Ts::from("1700006002.000100"),
                user: Some(me.clone()),
                text: "Already echoed".into(),
                ..Default::default()
            }];
            w.prune_echoed_huddle_locals_from_cache();
            assert_eq!(w.huddle_thread_local.len(), 1);
            assert_eq!(w.huddle_thread_local[0].text, "Still pending");
            w.huddle_drawer = Some(HuddleDrawer::Thread);
            cx.notify();
        });
        let _ = window.draw(cx);
    });
}

#[gpui::test]
fn popout_floating_panel_canvas_callbacks_huddle_devices_and_drawers_work_end_to_end(
    cx: &mut TestAppContext,
) {
    use crate::canvas::CanvasDoc;
    use crate::huddle_state::HuddleStateEvent;
    use crate::popout::floating_controls::HuddleFloatingPanel;
    use gpui::Modifiers;
    use slackless_core::huddle::{
        AudioDeviceInfo, AudioDevices, CameraDeviceInfo, HuddleSessionSnapshot,
    };
    use slackless_core::{CollabCommand, HuddleCommand, HuddleControlCommand};
    use std::cell::RefCell;

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });
    let mut fx = crate::fixtures::load();
    fx.sample = false;
    let me = fx.self_user.clone();
    let fx = Arc::new(fx);

    let sent: Arc<Mutex<Vec<Command>>> = Arc::new(Mutex::new(Vec::new()));
    let sent_cb = sent.clone();
    let send: CommandForward = Arc::new(move |cmd| {
        sent_cb.lock().expect("lock").push(cmd);
    });

    // 1. HuddleFloatingPanel: clicking mic, camera, share, pen (+ hue swatch), and close emits
    //    HuddleStateEvents and updates draw_mode / draw_hue cleanly.
    let dock_events: Rc<RefCell<Vec<&'static str>>> = Rc::new(RefCell::new(Vec::new()));
    let de_sub = dock_events.clone();
    let dock = cx.update(|cx| {
        let snap = HuddleSessionSnapshot {
            sharing: true,
            ..Default::default()
        };
        let d = crate::huddle_state::HuddleState::new(fx.clone(), snap, vec![me.clone()], cx);
        cx.subscribe(&d, move |_, ev: &HuddleStateEvent, _| {
            let tag = match ev {
                HuddleStateEvent::ToggleMute => "mute",
                HuddleStateEvent::ToggleCamera => "cam",
                HuddleStateEvent::ToggleScreenShare => "share",
                _ => "other",
            };
            de_sub.borrow_mut().push(tag);
        })
        .detach();
        d
    });
    let dock_weak = dock.downgrade();
    let fwin = cx.open_window(
        gpui::size(gpui::px(420.), gpui::px(60.)),
        move |window, cx| {
            let panel = cx.new(|cx| HuddleFloatingPanel::new(dock_weak, window, cx));
            gpui_kit::component::Root::new(panel, window, cx)
        },
    );
    let mut vcx_f = gpui_kit::VisualTestContext::from_window(fwin.into(), cx);
    vcx_f.update(|window, cx| {
        let _ = window.draw(cx);
    });
    for (sel, expected) in [
        ("floating-huddle-mic", "mute"),
        ("floating-huddle-camera", "cam"),
        ("floating-huddle-share", "share"),
    ] {
        let pt = vcx_f
            .debug_bounds(sel)
            .unwrap_or_else(|| panic!("floating control {sel:?} must render"))
            .center();
        vcx_f.simulate_click(pt, Modifiers::default());
        vcx_f.run_until_parked();
        assert!(
            dock_events.borrow().contains(&expected),
            "clicking {sel:?} must emit {expected}, got {:?}",
            dock_events.borrow()
        );
    }
    let pen_pt = vcx_f
        .debug_bounds("floating-huddle-pen")
        .expect("floating pen button")
        .center();
    vcx_f.simulate_click(pen_pt, Modifiers::default());
    vcx_f.run_until_parked();
    vcx_f.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(
            dock.read(cx).draw_mode(),
            "clicking pen must enable draw_mode"
        );
    });
    let hue_pt = vcx_f
        .debug_bounds("floating-pen-hue-3")
        .expect("pen hue swatch must appear when pen is active")
        .center();
    vcx_f.simulate_click(hue_pt, Modifiers::default());
    vcx_f.run_until_parked();
    assert_eq!(dock.read_with(&vcx_f, |d, _| d.draw_hue()), 135);
    let close_pt = vcx_f
        .debug_bounds("floating-huddle-close")
        .expect("floating close button")
        .center();
    vcx_f.simulate_click(close_pt, Modifiers::default());
    vcx_f.run_until_parked();
    assert!(
        !dock.read_with(&vcx_f, |d, _| d.draw_mode()),
        "closing floating panel while sharing must disable draw_mode"
    );

    // 2. PopoutKind::Canvas: live canvas callbacks (comments, edit + save) emit CollabCommands.
    let doc = CanvasDoc::from_html(
        "Popout Runbook".into(),
        "<html><body><h1>Popout Runbook</h1><p>Initial body</p></body></html>",
    );
    let fx_can = fx.clone();
    let send_can = send.clone();
    let ch0 = fx.channels[0].id.clone();
    let cwin = cx.open_window(
        gpui::size(gpui::px(900.), gpui::px(700.)),
        move |window, cx| {
            let pop = cx.new(|cx| {
                PopoutWindow::new(
                    PopoutRequest {
                        kind: PopoutKind::Canvas {
                            doc,
                            file_id: Some("F0POPCAN".into()),
                            channel: Some(ch0),
                            open_browser_url: Some("https://slack.test/canvas/F0POPCAN".into()),
                            on_jump: Rc::new(|_, _, _, _| {}),
                        },
                        title: "Popout Runbook".to_owned(),
                        fixtures: fx_can,
                        store: None,
                        team: None,
                        send: send_can,
                        later_sync: None,
                        display_id: None,
                    },
                    window,
                    cx,
                )
            });
            gpui_kit::component::Root::new(pop, window, cx)
        },
    );
    let mut vcx_c = gpui_kit::VisualTestContext::from_window(cwin.into(), cx);
    vcx_c.update(|window, cx| {
        let _ = window.draw(cx);
    });
    let cmt_pt = vcx_c
        .debug_bounds("canvas-comments-F0POPCAN")
        .expect("popout canvas comments button")
        .center();
    vcx_c.simulate_click(cmt_pt, Modifiers::default());
    let edit_pt = vcx_c
        .debug_bounds("canvas-edit-toggle-F0POPCAN")
        .expect("popout canvas edit button")
        .center();
    vcx_c.simulate_click(edit_pt, Modifiers::default());
    vcx_c.run_until_parked();
    vcx_c.update(|window, cx| {
        let _ = window.draw(cx);
    });
    let save_pt = vcx_c
        .debug_bounds("canvas-save-btn")
        .expect("popout canvas save button")
        .center();
    vcx_c.simulate_click(save_pt, Modifiers::default());
    vcx_c.run_until_parked();
    {
        let cmds = sent.lock().expect("lock");
        assert!(cmds.iter().any(|c| matches!(
            c,
            Command::Collab(CollabCommand::LoadCanvasComments { canvas_id }) if canvas_id == "F0POPCAN"
        )));
        assert!(cmds.iter().any(|c| matches!(
            c,
            Command::Collab(CollabCommand::EditCanvas { file_id, .. }) if file_id == "F0POPCAN"
        )));
    }

    // 3. PopoutKind::Huddle: Devices popover clicks emit SetAudioDevices, Camera popover renders
    //    camera list + blur toggle, Diagnostics drawer copy-trace writes to clipboard.
    let h_slot: Rc<RefCell<Option<Entity<PopoutWindow>>>> = Rc::new(RefCell::new(None));
    let h_in = h_slot.clone();
    let dock_h = dock.downgrade();
    let fx_h = fx.clone();
    let send_h = send.clone();
    let hwin = cx.open_window(
        gpui::size(gpui::px(920.), gpui::px(1400.)),
        move |window, cx| {
            let pop_h = cx.new(|cx| {
                PopoutWindow::new(
                    PopoutRequest {
                        kind: PopoutKind::Huddle {
                            source: dock_h,
                            on_jump: Rc::new(|_, _, _, _| {}),
                            on_open_canvas: Rc::new(|_, _| {}),
                        },
                        title: "Huddle".to_owned(),
                        fixtures: fx_h,
                        store: None,
                        team: None,
                        send: send_h,
                        later_sync: None,
                        display_id: None,
                    },
                    window,
                    cx,
                )
            });
            *h_in.borrow_mut() = Some(pop_h.clone());
            gpui_kit::component::Root::new(pop_h, window, cx)
        },
    );
    let pop_h = h_slot.borrow_mut().take().expect("mounted huddle popout");
    let mut vcx_h = gpui_kit::VisualTestContext::from_window(hwin.into(), cx);
    vcx_h.update(|window, cx| {
        pop_h.update(cx, |w, cx| {
            w.huddle_devices = AudioDevices {
                inputs: vec![AudioDeviceInfo {
                    name: "USB Mic".into(),
                    is_default: true,
                }],
                outputs: vec![AudioDeviceInfo {
                    name: "Studio Monitors".into(),
                    is_default: false,
                }],
            };
            w.huddle_cameras = vec![CameraDeviceInfo {
                index: 0,
                name: "FaceTime HD".into(),
            }];
            w.huddle_popover = Some(HuddlePopover::Devices);
            cx.notify();
        });
        let _ = window.draw(cx);
    });
    let in_pt = vcx_h
        .debug_bounds("popout-in-dev-0")
        .expect("input device chip")
        .center();
    vcx_h.simulate_click(in_pt, Modifiers::default());
    vcx_h.run_until_parked();
    vcx_h.update(|window, cx| {
        pop_h.update(cx, |w, cx| {
            w.huddle_popover = Some(HuddlePopover::Devices);
            cx.notify();
        });
        let _ = window.draw(cx);
    });
    let out_pt = vcx_h
        .debug_bounds("popout-out-dev-0")
        .expect("output device chip")
        .center();
    vcx_h.simulate_click(out_pt, Modifiers::default());
    vcx_h.run_until_parked();
    {
        let cmds = sent.lock().expect("lock");
        assert!(cmds.iter().any(|c| matches!(
            c,
            Command::Huddle(HuddleCommand::Control(HuddleControlCommand::SetAudioDevices {
                input: Some(name),
                ..
            })) if name == "USB Mic"
        )));
        assert!(cmds.iter().any(|c| matches!(
            c,
            Command::Huddle(HuddleCommand::Control(HuddleControlCommand::SetAudioDevices {
                output: Some(name),
                ..
            })) if name == "Studio Monitors"
        )));
    }

    // Render Camera popover first, verify blur button renders, then dismiss popover so
    // Diagnostics drawer is unoccluded and click Copy trace.
    vcx_h.update(|window, cx| {
        pop_h.update(cx, |w, cx| {
            w.huddle_popover = Some(HuddlePopover::Camera);
            cx.notify();
        });
        let _ = window.draw(cx);
    });
    assert!(vcx_h.debug_bounds("popout-huddle-cam-blur").is_some());
    vcx_h.update(|window, cx| {
        pop_h.update(cx, |w, cx| {
            w.huddle_popover = None;
            w.huddle_drawer = Some(HuddleDrawer::Diagnostics);
            cx.notify();
        });
        let _ = window.draw(cx);
    });
    assert!(vcx_h.debug_bounds("huddle-diag-copy-trace").is_some());
    let copy_tr = vcx_h
        .debug_bounds("huddle-diag-copy-trace")
        .unwrap()
        .center();
    vcx_h.simulate_click(copy_tr, Modifiers::default());
    vcx_h.run_until_parked();
    vcx_h.update(|_, cx| {
        assert!(
            pop_h.read(cx).huddle_trace_status.is_some(),
            "clicking Copy trace in Diagnostics drawer must update huddle_trace_status"
        );
    });
}

#[gpui::test]
fn popout_thread_message_actions_image_viewer_and_broadcast_work(cx: &mut TestAppContext) {
    use crate::actions::{AttachmentActionClick, MessageAction};
    use crate::later::Remind;
    use gpui_kit::component::WindowExt as _;
    use slackless_core::types::{BotId, BotProfile, File, FileId, UserId};
    use slackless_core::{CollabCommand, Command, MessagingCommand};
    use std::cell::RefCell;

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });
    let mut fx = crate::fixtures::load();
    fx.sample = false;
    let ch = fx.channels[0].id.clone();
    let root_ts = Ts::from("1700004000.000100");
    let reply_ts = Ts::from("1700004001.000100");
    let msg = Message {
        ts: reply_ts.clone(),
        thread_ts: Some(root_ts.clone()),
        user: Some(fx.self_user.clone()),
        bot_id: Some(BotId::from("B01")),
        bot_profile: Some(BotProfile {
            app_id: Some("A01".into()),
            ..Default::default()
        }),
        text: "Popout thread reply".into(),
        files: vec![File {
            id: FileId::from("F0POPIMG"),
            name: Some("diagram.png".into()),
            mimetype: Some("image/png".into()),
            filetype: Some("png".into()),
            url_private: Some("https://files.slack.com/pri/diagram.png".into()),
            thumb_480: Some("https://files.slack.com/tmb/diagram.png".into()),
            ..Default::default()
        }],
        ..Default::default()
    };
    let fixtures = Arc::new(fx);
    let sent: Arc<std::sync::Mutex<Vec<Command>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
    let sent_cb = sent.clone();
    type JumpLog = Rc<RefCell<Vec<(ChannelId, Option<Ts>, bool)>>>;
    let jumped: JumpLog = Rc::new(RefCell::new(Vec::new()));
    let jumped_cb = jumped.clone();
    let pop_slot = Rc::new(RefCell::new(None));
    let pop_slot_in = pop_slot.clone();
    let ch_in = ch.clone();
    let rts_in = root_ts.clone();
    let msg_in = msg.clone();
    let win = cx.add_window(move |window, cx| {
        let view = cx.new(|cx| {
            let mut w = PopoutWindow::new(
                PopoutRequest {
                    kind: PopoutKind::Thread {
                        channel: ch_in,
                        thread_ts: rts_in,
                        on_jump: Rc::new(move |c, t, b, _| {
                            jumped_cb.borrow_mut().push((c, t, b));
                        }),
                    },
                    title: "Thread".into(),
                    fixtures,
                    store: None,
                    team: None,
                    send: Arc::new(move |cmd| {
                        sent_cb.lock().expect("lock").push(cmd);
                    }),
                    later_sync: None,
                    display_id: None,
                },
                window,
                cx,
            );
            w.messages = vec![msg_in];
            w
        });
        *pop_slot_in.borrow_mut() = Some(view.clone());
        gpui_kit::component::Root::new(view, window, cx)
    });
    let pop = pop_slot.borrow_mut().take().expect("PopoutWindow");
    let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);

    vcx.update(|window, cx| {
        pop.update(cx, |w, cx| {
            // RemindMe, TogglePin, MarkUnread, ViewHistory, OpenProfile, BlockAction,
            // AttachmentAction, SendToChannel, OpenImage -> close_image_viewer, DismissEphemeral.
            w.handle_message_action(
                ch.clone(),
                msg.clone(),
                MessageAction::RemindMe(Remind::ALL[0]),
                window,
                cx,
            );
            w.handle_message_action(
                ch.clone(),
                msg.clone(),
                MessageAction::TogglePin,
                window,
                cx,
            );
            w.handle_message_action(
                ch.clone(),
                msg.clone(),
                MessageAction::MarkUnread,
                window,
                cx,
            );
            w.handle_message_action(
                ch.clone(),
                msg.clone(),
                MessageAction::ViewHistory,
                window,
                cx,
            );
            w.handle_message_action(
                ch.clone(),
                msg.clone(),
                MessageAction::OpenProfile(UserId::from("U01")),
                window,
                cx,
            );
            w.handle_message_action(
                ch.clone(),
                msg.clone(),
                MessageAction::BlockAction {
                    action: serde_json::json!({
                        "type": "button",
                        "action_id": "ok_btn",
                        "block_id": "b1",
                        "value": "ok"
                    }),
                    attachment: None,
                },
                window,
                cx,
            );
            w.handle_message_action(
                ch.clone(),
                msg.clone(),
                MessageAction::AttachmentAction(AttachmentActionClick {
                    callback_id: "cb1".into(),
                    attachment_id: "1".into(),
                    action: serde_json::json!({"name": "go", "type": "button", "value": "1"}),
                }),
                window,
                cx,
            );
            w.handle_message_action(
                ch.clone(),
                msg.clone(),
                MessageAction::SendToChannel,
                window,
                cx,
            );
            w.handle_message_action(
                ch.clone(),
                msg.clone(),
                MessageAction::OpenImage(crate::image_viewer::ImageOrigin::File(0)),
                window,
                cx,
            );
            assert!(
                w.image_viewer.is_some(),
                "OpenImage must mount ImageViewer inside PopoutWindow"
            );
            w.close_image_viewer(window, cx);
            assert!(w.image_viewer.is_none());
            w.handle_message_action(
                ch.clone(),
                msg.clone(),
                MessageAction::DismissEphemeral,
                window,
                cx,
            );
            assert!(
                !w.messages.iter().any(|m| m.ts == reply_ts),
                "DismissEphemeral must remove the dismissed message from PopoutWindow"
            );
        });
        // RemindCustom and Delete open dialogs.
        for action in [MessageAction::RemindCustom, MessageAction::Delete] {
            pop.update(cx, |w, cx| {
                w.handle_message_action(ch.clone(), msg.clone(), action, window, cx);
            });
            let _ = window.draw(cx);
            assert!(window.has_active_dialog(cx));
            window.close_dialog(cx);
            let _ = window.draw(cx);
        }
    });
    let cmds = sent.lock().expect("lock");
    assert!(cmds.iter().any(|c| matches!(
        c,
        Command::Messaging(MessagingCommand::SaveItem {
            date_due: Some(_),
            ..
        })
    )));
    assert!(
        cmds.iter()
            .any(|c| matches!(c, Command::Messaging(MessagingCommand::SetPinned { .. })))
    );
    assert!(cmds.iter().any(|c| matches!(
        c,
        Command::Messaging(MessagingCommand::MarkThreadRead { .. })
    )));
    assert!(
        cmds.iter()
            .any(|c| matches!(c, Command::Collab(CollabCommand::BlockAction { .. })))
    );
    assert!(
        cmds.iter()
            .any(|c| matches!(c, Command::Collab(CollabCommand::AttachmentAction { .. })))
    );
    assert!(cmds.iter().any(|c| matches!(
        c,
        Command::Messaging(MessagingCommand::SendMessage {
            broadcast: true,
            ..
        })
    )));
    assert_eq!(
        jumped.borrow().len(),
        2,
        "ViewHistory + OpenProfile must invoke on_jump twice"
    );
}

#[gpui::test]
fn popout_huddle_controls_topic_edit_drawers_and_leave_emit_commands(cx: &mut TestAppContext) {
    use gpui::Modifiers;
    use slackless_core::huddle::{HuddlePhase, HuddleSessionSnapshot};
    use slackless_core::{Command, HuddleCommand, HuddleControlCommand};
    use std::cell::RefCell;

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });
    let fixtures = Arc::new(crate::fixtures::load());
    let ch = fixtures.channels[0].id.clone();
    let huddle_state = cx.update(|cx| {
        crate::huddle_state::HuddleState::new(
            fixtures.clone(),
            HuddleSessionSnapshot {
                phase: HuddlePhase::Connected,
                channel: ch.clone(),
                call_id: "R0CTRL".into(),
                topic: Some("Old topic".into()),
                ..Default::default()
            },
            Vec::new(),
            cx,
        )
    });
    let sent: Arc<std::sync::Mutex<Vec<Command>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
    let sent_cb = sent.clone();
    let pop_slot = Rc::new(RefCell::new(None));
    let pop_slot_in = pop_slot.clone();
    let hs_in = huddle_state.clone();
    let win = cx.open_window(
        gpui::size(gpui::px(980.), gpui::px(760.)),
        move |window, cx| {
            let view = cx.new(|cx| {
                PopoutWindow::new(
                    PopoutRequest {
                        kind: PopoutKind::Huddle {
                            source: hs_in.downgrade(),
                            on_jump: Rc::new(|_, _, _, _| {}),
                            on_open_canvas: Rc::new(|_, _| {}),
                        },
                        title: "Huddle".into(),
                        fixtures,
                        store: None,
                        team: None,
                        send: Arc::new(move |cmd| sent_cb.lock().expect("lock").push(cmd)),
                        later_sync: None,
                        display_id: None,
                    },
                    window,
                    cx,
                )
            });
            *pop_slot_in.borrow_mut() = Some(view.clone());
            gpui_kit::component::Root::new(view, window, cx)
        },
    );
    let pop = pop_slot.borrow_mut().take().expect("PopoutWindow");
    let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });

    // 1. Topic bar: click edit -> cancel -> click edit -> type new topic -> click Save -> SetTopic!
    let edit_pt = vcx
        .debug_bounds("popout-huddle-topic-edit")
        .expect("topic edit")
        .center();
    vcx.simulate_click(edit_pt, Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(pop.read(cx).huddle_topic_editing.is_some());
    });
    let cancel_pt = vcx
        .debug_bounds("popout-huddle-topic-cancel")
        .expect("topic cancel")
        .center();
    vcx.simulate_click(cancel_pt, Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(pop.read(cx).huddle_topic_editing.is_none());
    });
    let edit_pt2 = vcx
        .debug_bounds("popout-huddle-topic-edit")
        .expect("topic edit 2")
        .center();
    vcx.simulate_click(edit_pt2, Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let inp = pop
            .read(cx)
            .huddle_topic_editing
            .as_ref()
            .map(|(inp, _)| inp.clone());
        if let Some(inp) = inp {
            inp.update(cx, |ta, cx| ta.set_value("Release retro", window, cx));
        }
        let _ = window.draw(cx);
    });
    let save_pt = vcx
        .debug_bounds("popout-huddle-topic-save")
        .expect("topic save")
        .center();
    vcx.simulate_click(save_pt, Modifiers::default());
    vcx.run_until_parked();
    assert!(
        sent.lock().expect("lock").iter().any(
            |c| matches!(c, Command::Huddle(HuddleCommand::SetTopic(t)) if t == "Release retro")
        ),
        "saving huddle topic must emit HuddleCommand::SetTopic"
    );

    // 2. Click bottom controls: diag, invite, mic, hand, react, theme, thread, captions, more.
    for sel in [
        "popout-huddle-diag",
        "popout-huddle-header-invite",
        "popout-huddle-mic",
        "popout-huddle-hand",
        "popout-huddle-react-btn",
        "popout-huddle-theme-btn",
        "popout-huddle-thread",
        "popout-huddle-captions",
        "popout-huddle-more-btn",
    ] {
        vcx.update(|window, cx| {
            // Each control is clicked with no popover open: an open one's click-away layer
            // takes the click.
            pop.update(cx, |w, _| w.huddle_popover = None);
            let _ = window.draw(cx);
        });
        let pt = vcx
            .debug_bounds(sel)
            .unwrap_or_else(|| panic!("huddle control {sel} must render"))
            .center();
        vcx.simulate_click(pt, Modifiers::default());
        vcx.run_until_parked();
    }
    vcx.update(|_, cx| {
        assert!(pop.read(cx).huddle_popover == Some(HuddlePopover::More));
        assert!(pop.read(cx).huddle_drawer == Some(HuddleDrawer::Captions));
    });
    {
        let cmds = sent.lock().expect("lock");
        assert!(cmds.iter().any(|c| matches!(
            c,
            Command::Huddle(HuddleCommand::Control(HuddleControlCommand::SetHandRaised(
                true
            )))
        )));
        assert!(
            cmds.iter()
                .any(|c| matches!(c, Command::Huddle(HuddleCommand::SetCaptions(true))))
        );
        assert!(
            cmds.iter().any(|c| matches!(
                c,
                Command::Workspace(slackless_core::WorkspaceCommand::LoadHuddleBackgrounds)
            )),
            "opening the theme picker asks Slack for its backgrounds"
        );
    }

    // 3. Click Leave button -> requests leave via HuddleState.
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    let leave_pt = vcx
        .debug_bounds("popout-huddle-leave")
        .expect("Leave button")
        .center();
    vcx.simulate_click(leave_pt, Modifiers::default());
    vcx.run_until_parked();
}

#[gpui::test]
fn popout_huddle_share_modal_stage_draw_and_canvas_body_work(cx: &mut TestAppContext) {
    use gpui::Modifiers;
    use slackless_core::huddle::{
        HuddlePhase, HuddleSessionSnapshot, ScreenSource, VideoFrame, VideoTileKey,
    };
    use slackless_core::types::UserId;
    use slackless_core::{CollabCommand, Command, HuddleCommand, HuddleControlCommand};
    use std::cell::RefCell;

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });
    let mut fx_raw = crate::fixtures::load();
    fx_raw.sample = false;
    let fixtures = Arc::new(fx_raw);
    let ch = fixtures.channels[0].id.clone();

    // 1. Huddle popout: Share modal (Screen + Window tabs + thumb render + select card + close)
    //    AND remote video/screen stage with local draw stroke finish!
    let hs = cx.update(|cx| {
        crate::huddle_state::HuddleState::new(
            fixtures.clone(),
            HuddleSessionSnapshot {
                phase: HuddlePhase::Connected,
                channel: ch.clone(),
                call_id: "R0SHR".into(),
                sharing: true,
                ..Default::default()
            },
            Vec::new(),
            cx,
        )
    });
    let sent: Arc<std::sync::Mutex<Vec<Command>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
    let sent_cb = sent.clone();
    let pop_slot = Rc::new(RefCell::new(None));
    let pop_slot_in = pop_slot.clone();
    let fx_h = fixtures.clone();
    let hs_in = hs.clone();
    let win_h = cx.open_window(
        gpui::size(gpui::px(1100.), gpui::px(820.)),
        move |window, cx| {
            let view = cx.new(|cx| {
                PopoutWindow::new(
                    PopoutRequest {
                        kind: PopoutKind::Huddle {
                            source: hs_in.downgrade(),
                            on_jump: Rc::new(|_, _, _, _| {}),
                            on_open_canvas: Rc::new(|_, _| {}),
                        },
                        title: "Huddle Share".into(),
                        fixtures: fx_h,
                        store: None,
                        team: None,
                        send: Arc::new(move |cmd| sent_cb.lock().expect("lock").push(cmd)),
                        later_sync: None,
                        display_id: None,
                    },
                    window,
                    cx,
                )
            });
            *pop_slot_in.borrow_mut() = Some(view.clone());
            gpui_kit::component::Root::new(view, window, cx)
        },
    );
    let pop_h = pop_slot.borrow_mut().take().expect("Huddle PopoutWindow");
    let mut vcx_h = gpui_kit::VisualTestContext::from_window(win_h.into(), cx);

    let thumb_img = Arc::new(gpui::RenderImage::new(vec![image::Frame::new(
        image::RgbaImage::from_pixel(4, 4, image::Rgba([20, 120, 220, 255])),
    )]));
    let frame = VideoFrame::from_bgra(4, 4, vec![200u8; 64]);
    vcx_h.update(|window, cx| {
        hs.update(cx, |s, cx| {
            s.update_video_frame(
                VideoTileKey::RemoteScreen(UserId::from("U0PEER")),
                &frame,
                cx,
            );
            s.update_video_frame(
                VideoTileKey::RemoteCamera(UserId::from("U0PEER")),
                &frame,
                cx,
            );
        });
        pop_h.update(cx, |w, cx| {
            w.huddle_screens = vec![
                ScreenSource {
                    id: "mon:1".into(),
                    name: "Built-in Retina".into(),
                    is_monitor: true,
                    width: 1920,
                    height: 1080,
                },
                ScreenSource {
                    id: "win:2".into(),
                    name: "Editor Window".into(),
                    is_monitor: false,
                    width: 1200,
                    height: 800,
                },
            ];
            w.huddle_screen_thumbs
                .insert("mon:1".into(), thumb_img.clone());
            w.huddle_popover = Some(HuddlePopover::Share);
            w.huddle_share_tab = HuddleShareTab::Screen;
            cx.notify();
        });
        let _ = window.draw(cx);
    });
    // Select screen card 0 on Screen tab, switch to Window tab and select window card 0, then close modal.
    let sc0 = vcx_h
        .debug_bounds("popout-share-screen-card-0")
        .expect("screen card 0")
        .center();
    vcx_h.simulate_click(sc0, Modifiers::default());
    vcx_h.run_until_parked();
    assert_eq!(
        vcx_h.read(|cx| pop_h.read(cx).huddle_share_selected.clone()),
        Some("mon:1".to_owned())
    );
    vcx_h.update(|window, cx| {
        pop_h.update(cx, |w, cx| {
            w.huddle_share_tab = HuddleShareTab::Window;
            w.huddle_share_selected = None;
            cx.notify();
        });
        let _ = window.draw(cx);
    });
    let wc0 = vcx_h
        .debug_bounds("popout-share-window-card-0")
        .expect("window card 0")
        .center();
    vcx_h.simulate_click(wc0, Modifiers::default());
    vcx_h.run_until_parked();
    assert_eq!(
        vcx_h.read(|cx| pop_h.read(cx).huddle_share_selected.clone()),
        Some("win:2".to_owned())
    );
    let close_sh = vcx_h
        .debug_bounds("popout-share-modal-close")
        .expect("share modal close")
        .center();
    vcx_h.simulate_click(close_sh, Modifiers::default());
    vcx_h.run_until_parked();
    assert!(vcx_h.read(|cx| pop_h.read(cx).huddle_popover.is_none()));

    // Finish a local draw dot stroke on the screen share stage and verify SendDraw emitted.
    vcx_h.update(|window, cx| {
        pop_h.update(cx, |w, cx| {
            w.huddle_drawing_active = true;
            w.huddle_draw_points = vec![(0.1, 0.1)];
            w.huddle_draw_local_segments = vec![slackless_core::huddle::HuddleDrawSegment {
                a: [0.1, 0.1],
                b: [0.1, 0.1],
                c: [0.1, 0.1],
                d: [0.1, 0.1],
            }];
            w.finish_local_draw_stroke("item-1", cx);
        });
        let _ = window.draw(cx);
    });
    assert!(
        sent.lock().expect("lock").iter().any(|c| matches!(
            c,
            Command::Huddle(HuddleCommand::Control(HuddleControlCommand::SendDraw(_)))
        )),
        "finish_local_draw_stroke must emit HuddleControlCommand::SendDraw"
    );

    // 2. PopoutKind::Canvas: render live canvas with file_id, open Share tab & submit -> SetCanvasAccess.
    let sent_c: Arc<std::sync::Mutex<Vec<Command>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
    let sent_c_cb = sent_c.clone();
    let doc = crate::canvas::CanvasDoc::from_markdown(
        "Popout Spec".into(),
        "Live".into(),
        "# Intro\n\n- [ ] Check rollout",
    );
    let win_c = cx.open_window(
        gpui::size(gpui::px(980.), gpui::px(820.)),
        move |window, cx| {
            let view = cx.new(|cx| {
                PopoutWindow::new(
                    PopoutRequest {
                        kind: PopoutKind::Canvas {
                            doc,
                            file_id: Some("F0POPCV".into()),
                            channel: Some(ch),
                            open_browser_url: Some("https://acme.slack.com/docs/T1/F0POPCV".into()),
                            on_jump: Rc::new(|_, _, _, _| {}),
                        },
                        title: "Popout Spec".into(),
                        fixtures,
                        store: None,
                        team: None,
                        send: Arc::new(move |cmd| sent_c_cb.lock().expect("lock").push(cmd)),
                        later_sync: None,
                        display_id: None,
                    },
                    window,
                    cx,
                )
            });
            gpui_kit::component::Root::new(view, window, cx)
        },
    );
    let mut vcx_c = gpui_kit::VisualTestContext::from_window(win_c.into(), cx);
    vcx_c.update(|window, cx| {
        crate::canvas::clear_ui_store(cx);
        let inp = cx.new(|cx| {
            let mut st = gpui_kit::component::input::TextareaState::new(window, cx);
            st.set_value("C0GEN", window, cx);
            st
        });
        crate::canvas::mutate_ui(
            "F0POPCV",
            |s| {
                s.share_open = true;
                s.share_target_input = Some(inp);
            },
            window,
            cx,
        );
        let _ = window.draw(cx);
    });
    let sh_pt = vcx_c
        .debug_bounds("canvas-share-submit-F0POPCV")
        .expect("canvas share submit in popout")
        .center();
    vcx_c.simulate_click(sh_pt, Modifiers::default());
    vcx_c.run_until_parked();
    assert!(
        sent_c
            .lock()
            .expect("lock")
            .iter()
            .any(|c| matches!(c, Command::Collab(CollabCommand::SetCanvasAccess { canvas_id, .. }) if canvas_id == "F0POPCV")),
        "submitting Share in Canvas popout must emit CollabCommand::SetCanvasAccess"
    );
    vcx_c.update(|_, cx| crate::canvas::clear_ui_store(cx));
}

#[gpui::test]
fn popout_huddle_drawers_captions_diagnostics_and_floating_controls_work(
    cx: &mut gpui::TestAppContext,
) {
    use crate::huddle_state::HuddleStateEvent;
    use gpui::Modifiers;
    use slackless_core::Command;
    use slackless_core::huddle::{HuddleDataEvent, HuddlePhase, HuddleSessionSnapshot};
    use slackless_core::types::UserId;
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::sync::{Arc, Mutex};

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });

    let fx = Arc::new(crate::fixtures::load());
    let ch = fx.channels[0].id.clone();
    let me = fx.self_user.clone();
    let peer = fx
        .people()
        .find(|u| u.id != me && !u.is_bot)
        .map(|u| u.id.clone())
        .unwrap_or_else(|| UserId::from("U0PEER"));

    let state = cx.update(|cx| {
        let s = crate::huddle_state::HuddleState::new(
            fx.clone(),
            HuddleSessionSnapshot {
                channel: ch.clone(),
                call_id: "R0POP_DRW".into(),
                phase: HuddlePhase::Connected,
                topic: Some("Architecture review".into()),
                canvas_file_id: Some("F0HUD_NOTES".into()),
                background_id: Some("aurora".into()),
                jukebox_song: Some("jazz".into()),
                captions_enabled: true,
                ..Default::default()
            },
            vec![me.clone(), peer.clone()],
            cx,
        );
        s.update(cx, |st, cx| {
            st.apply_data_event(
                &HuddleDataEvent::Caption {
                    user: me.clone(),
                    text: "Let us verify diagnostics and captions.".into(),
                    is_partial: false,
                    at_ms: 1_700_050_000_000,
                    lang: Some("en".into()),
                },
                cx,
            );
            st.apply_data_event(
                &HuddleDataEvent::Caption {
                    user: peer.clone(),
                    text: "Live partial caption arriving".into(),
                    is_partial: true,
                    at_ms: 1_700_050_005_000,
                    lang: Some("sv".into()),
                },
                cx,
            );
            st.apply_data_event(
                &HuddleDataEvent::HandRaise {
                    user: peer.clone(),
                    raised: true,
                },
                cx,
            );
        });
        s
    });

    let sent: Arc<Mutex<Vec<Command>>> = Arc::new(Mutex::new(Vec::new()));
    let sent_cb = sent.clone();
    let opened_canvases: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
    let oc_cb = opened_canvases.clone();
    let fx_h = fx.clone();
    let state_in = state.clone();
    let win_slot = Rc::new(RefCell::new(None));
    let win_in = win_slot.clone();

    let win = cx.open_window(
        gpui::size(gpui::px(1200.), gpui::px(820.)),
        move |window, cx| {
            let pop = cx.new(|cx| {
                PopoutWindow::new(
                    PopoutRequest {
                        kind: PopoutKind::Huddle {
                            source: state_in.downgrade(),
                            on_jump: Rc::new(|_, _, _, _| {}),
                            on_open_canvas: Rc::new(move |fid, _| oc_cb.borrow_mut().push(fid)),
                        },
                        title: "Huddle".into(),
                        fixtures: fx_h,
                        store: None,
                        team: None,
                        send: Arc::new(move |cmd| sent_cb.lock().expect("lock").push(cmd)),
                        later_sync: None,
                        display_id: None,
                    },
                    window,
                    cx,
                )
            });
            *win_in.borrow_mut() = Some(pop.clone());
            gpui_kit::component::Root::new(pop, window, cx)
        },
    );
    let popout = win_slot.borrow_mut().take().expect("PopoutWindow");
    let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);

    // 1. Table-driven check across all 4 companion drawers: each renders its own distinct surface and hides the others.
    let drawer_cases = [
        (
            HuddleDrawer::Thread,
            "huddle-drawer-thread-scroll",
            "huddle-diag-copy-trace",
        ),
        (
            HuddleDrawer::Notes,
            "huddle-drawer-open-canvas",
            "huddle-drawer-thread-scroll",
        ),
        (
            HuddleDrawer::Captions,
            "huddle-drawer-captions-scroll",
            "huddle-drawer-open-canvas",
        ),
        (
            HuddleDrawer::Diagnostics,
            "huddle-diag-copy-trace",
            "huddle-drawer-captions-scroll",
        ),
    ];
    for (drawer, shown_sel, hidden_sel) in drawer_cases {
        vcx.update(|window, cx| {
            popout.update(cx, |w, cx| {
                w.huddle_drawer = Some(drawer);
                cx.notify();
            });
            let _ = window.draw(cx);
        });
        assert!(
            vcx.debug_bounds(shown_sel).is_some(),
            "drawer must render {shown_sel}"
        );
        assert!(
            vcx.debug_bounds(hidden_sel).is_none(),
            "drawer must hide {hidden_sel}"
        );
        if drawer == HuddleDrawer::Notes {
            let pt = vcx
                .debug_bounds("huddle-drawer-open-canvas")
                .unwrap()
                .center();
            vcx.simulate_click(pt, Modifiers::default());
            vcx.run_until_parked();
            assert_eq!(
                opened_canvases.borrow().as_slice(),
                ["F0HUD_NOTES"],
                "clicking Open notes canvas must invoke on_open_canvas with F0HUD_NOTES"
            );
        }
    }
    vcx.update(|_, cx| {
        assert_eq!(
            state.read(cx).captions().len(),
            2,
            "both final and partial captions must be tracked"
        );
        assert!(state.read(cx).raised_hands().contains(&peer));
    });

    // 2. Open floating huddle controls panel asynchronously and click Mute control on popout huddle bar.
    let toggle_mutes = std::rc::Rc::new(std::cell::Cell::new(0usize));
    let tm_sub = toggle_mutes.clone();
    vcx.update(|_, cx| {
        cx.subscribe(&state, move |_, ev: &HuddleStateEvent, _| {
            if matches!(ev, HuddleStateEvent::ToggleMute) {
                tm_sub.set(tm_sub.get() + 1);
            }
        })
        .detach();
    });
    let _flt_task = cx.update(|cx| open_huddle_floating_panel(state.downgrade(), None, cx));
    vcx.run_until_parked();
    let mute_pt = vcx
        .debug_bounds("popout-huddle-mic")
        .expect("popout-huddle-mic button")
        .center();
    vcx.simulate_click(mute_pt, Modifiers::default());
    vcx.run_until_parked();
    assert_eq!(
        toggle_mutes.get(),
        1,
        "clicking popout-huddle-mic must request ToggleMute on HuddleState"
    );
}

#[gpui::test]
fn popout_edit_upload_broadcast_guard_huddle_screen_tabs_and_draw_controls_work(
    cx: &mut TestAppContext,
) {
    use crate::composer::PendingAttachment;
    use gpui_kit::Modifiers;
    use gpui_kit::component::WindowExt as _;
    use slackless_core::CollabCommand;
    use slackless_core::api::MessageContent;
    use slackless_core::huddle::{
        HuddlePhase, HuddleSessionSnapshot, VideoFrame, VideoFrameData, VideoTileKey,
    };
    use slackless_core::types::Message;
    use std::cell::RefCell;
    use std::rc::Rc;

    cx.update(gpui_kit::init);
    let mut base_fx = crate::fixtures::load();
    let ch = base_fx.channels[0].id.clone();
    base_fx.channels[0].num_members = Some(150);
    let me = base_fx.self_user.clone();
    let peer = base_fx
        .people()
        .find(|u| u.id != me)
        .expect("peer")
        .id
        .clone();
    let edit_ts = Ts::from("1700000100.000100");
    let own_msg = Message {
        ts: edit_ts.clone(),
        user: Some(me.clone()),
        text: "Original popout text".into(),
        ..Default::default()
    };
    base_fx.messages.insert(ch.clone(), vec![own_msg.clone()]);
    let fx = Arc::new(base_fx);

    let sent: Arc<Mutex<Vec<Command>>> = Arc::new(Mutex::new(Vec::new()));
    let sent_conv = sent.clone();
    let win_slot: Rc<RefCell<Option<Entity<PopoutWindow>>>> = Rc::new(RefCell::new(None));
    let win_in = win_slot.clone();
    let fx_c = fx.clone();
    let ch_c = ch.clone();
    let conv_win = cx.open_window(
        gpui::size(gpui::px(900.), gpui::px(700.)),
        move |window, cx| {
            let pop = cx.new(|cx| {
                PopoutWindow::new(
                    PopoutRequest {
                        kind: PopoutKind::Conversation {
                            channel: ch_c,
                            on_jump: Rc::new(|_, _, _, _| {}),
                        },
                        title: "#general".into(),
                        fixtures: fx_c,
                        store: None,
                        team: None,
                        send: Arc::new(move |cmd| sent_conv.lock().expect("lock").push(cmd)),
                        later_sync: None,
                        display_id: None,
                    },
                    window,
                    cx,
                )
            });
            *win_in.borrow_mut() = Some(pop.clone());
            gpui_kit::component::Root::new(pop, window, cx)
        },
    );
    let conv_pop = win_slot.borrow_mut().take().expect("conv popout");
    let mut vcx = gpui_kit::VisualTestContext::from_window(conv_win.into(), cx);

    // 1. Inline message edit row: open via MessageAction::Edit -> Cancel clears; Save emits EditMessage.
    vcx.update(|window, cx| {
        let msg = conv_pop.read(cx).messages[0].clone();
        conv_pop.update(cx, |w, cx| {
            w.handle_message_action(ch.clone(), msg, MessageAction::Edit, window, cx);
        });
        let _ = window.draw(cx);
    });
    assert!(
        vcx.debug_bounds("popout-edit-cancel").is_some()
            && vcx.debug_bounds("popout-edit-save").is_some(),
        "inline edit row must render Cancel and Save buttons"
    );
    let cancel_pt = vcx.debug_bounds("popout-edit-cancel").unwrap().center();
    vcx.simulate_click(cancel_pt, Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    assert!(
        vcx.debug_bounds("popout-edit-save").is_none(),
        "Cancel must close inline edit row"
    );

    vcx.update(|window, cx| {
        let msg = conv_pop.read(cx).messages[0].clone();
        conv_pop.update(cx, |w, cx| {
            w.handle_message_action(ch.clone(), msg, MessageAction::Edit, window, cx);
            if let Some((_, _, input, _)) = &w.editing {
                input.update(cx, |s, cx| s.set_value("Edited popout text", window, cx));
            }
        });
        let _ = window.draw(cx);
    });
    let save_pt = vcx.debug_bounds("popout-edit-save").unwrap().center();
    vcx.simulate_click(save_pt, Modifiers::default());
    vcx.run_until_parked();
    assert!(
        sent.lock().expect("lock").iter().any(|c| matches!(
            c,
            Command::Messaging(MessagingCommand::EditMessage { ts, content, .. })
                if ts == &edit_ts && content.text == "Edited popout text"
        )),
        "Save Changes must emit EditMessage with updated text; sent={:?}",
        sent.lock().expect("lock")
    );

    // 2. send_files: empty is a no-op; staged attachment + caption emits CollabCommand::UploadFiles.
    sent.lock().expect("lock").clear();
    vcx.update(|window, cx| {
        conv_pop.update(cx, |w, cx| {
            w.send_files(None, Vec::new(), Some(window), cx);
            w.send_files(
                Some(MessageContent::plain("build log")),
                vec![PendingAttachment::new(
                    "trace.log".into(),
                    b"ok".to_vec(),
                    None,
                )],
                Some(window),
                cx,
            );
        });
    });
    assert!(
        sent.lock().expect("lock").iter().any(|c| matches!(
            c,
            Command::Collab(CollabCommand::UploadFiles { files, content, .. })
                if files.len() == 1
                    && files[0].filename == "trace.log"
                    && content.as_ref().is_some_and(|m| m.text == "build log")
        )),
        "send_files must emit CollabCommand::UploadFiles; sent={:?}",
        sent.lock().expect("lock")
    );

    // 3. Broadcast guard dialog on `@channel`: Cancel restores draft without sending; Send dispatches SendMessage.
    sent.lock().expect("lock").clear();
    vcx.update(|window, cx| {
        conv_pop.update(cx, |w, cx| {
            w.send_files(
                Some(crate::composer::content_of(
                    "<!channel> deployment starting",
                    &fx,
                )),
                Vec::new(),
                Some(window),
                cx,
            );
        });
        let _ = window.draw(cx);
        assert!(
            window.has_active_dialog(cx),
            "broadcast @channel in 150-member channel must open confirm_broadcast dialog"
        );
    });
    let b_cancel = vcx
        .debug_bounds("broadcast-cancel")
        .expect("broadcast-cancel button")
        .center();
    vcx.simulate_click(b_cancel, Modifiers::default());
    vcx.run_until_parked();
    assert!(
        sent.lock().expect("lock").is_empty(),
        "canceling broadcast dialog must not send"
    );
    vcx.update(|window, cx| {
        conv_pop.update(cx, |w, cx| {
            w.send_files(
                Some(crate::composer::content_of(
                    "<!channel> deployment confirmed",
                    &fx,
                )),
                Vec::new(),
                Some(window),
                cx,
            );
        });
        let _ = window.draw(cx);
    });
    let b_send = vcx
        .debug_bounds("broadcast-send")
        .expect("broadcast-send button")
        .center();
    vcx.simulate_click(b_send, Modifiers::default());
    vcx.run_until_parked();
    assert!(
        sent.lock().expect("lock").iter().any(|c| matches!(
            c,
            Command::Messaging(MessagingCommand::SendMessage { content, .. })
                if content.text.contains("deployment confirmed")
        )),
        "confirming broadcast dialog must emit SendMessage; sent={:?}",
        sent.lock().expect("lock")
    );

    // 4. Huddle stage: 2 shared screens -> Split/tab switcher, Draw toggle + hue swatch, and huddle thread reply.
    let snap = HuddleSessionSnapshot {
        channel: ch.clone(),
        call_id: "R0STAGE".into(),
        phase: HuddlePhase::Connected,
        thread_root_ts: Some(Ts::from("1700000500.000100")),
        sharing: true,
        ..Default::default()
    };
    let h_state = cx.update(|cx| {
        let s = HuddleState::new(fx.clone(), snap, vec![me.clone(), peer.clone()], cx);
        let frame = VideoFrame {
            width: 4,
            height: 4,
            data: VideoFrameData::Bgra(Arc::new(vec![200u8; 4 * 4 * 4])),
        };
        s.update(cx, |st, cx| {
            st.update_video_frame(VideoTileKey::LocalScreen, &frame, cx);
            st.update_video_frame(VideoTileKey::RemoteScreen(peer.clone()), &frame, cx);
        });
        s
    });
    sent.lock().expect("lock").clear();
    let sent_h = sent.clone();
    let h_slot: Rc<RefCell<Option<Entity<PopoutWindow>>>> = Rc::new(RefCell::new(None));
    let h_in = h_slot.clone();
    let h_state_in = h_state.clone();
    let fx_h = fx.clone();
    let hud_win = cx.open_window(
        gpui::size(gpui::px(1200.), gpui::px(820.)),
        move |window, cx| {
            let pop = cx.new(|cx| {
                PopoutWindow::new(
                    PopoutRequest {
                        kind: PopoutKind::Huddle {
                            source: h_state_in.downgrade(),
                            on_jump: Rc::new(|_, _, _, _| {}),
                            on_open_canvas: Rc::new(|_, _| {}),
                        },
                        title: "Huddle Stage".into(),
                        fixtures: fx_h,
                        store: None,
                        team: None,
                        send: Arc::new(move |cmd| sent_h.lock().expect("lock").push(cmd)),
                        later_sync: None,
                        display_id: None,
                    },
                    window,
                    cx,
                )
            });
            *h_in.borrow_mut() = Some(pop.clone());
            gpui_kit::component::Root::new(pop, window, cx)
        },
    );
    let hud_pop = h_slot.borrow_mut().take().expect("huddle popout");
    let mut hvcx = gpui_kit::VisualTestContext::from_window(hud_win.into(), cx);
    hvcx.run_until_parked();
    hvcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    assert!(
        hvcx.debug_bounds("popout-huddle-split-all").is_some()
            && hvcx.debug_bounds("popout-huddle-screen-tab-1").is_some()
            && hvcx.debug_bounds("popout-huddle-stage-draw").is_some(),
        "2 shared screens must render Split pill, screen tabs, and Draw toggle"
    );
    let tab1 = hvcx
        .debug_bounds("popout-huddle-screen-tab-1")
        .unwrap()
        .center();
    hvcx.simulate_click(tab1, Modifiers::default());
    hvcx.run_until_parked();
    assert_eq!(
        hud_pop.read_with(&hvcx, |w, _| w.huddle_focused_screen),
        Some(1)
    );
    let split = hvcx
        .debug_bounds("popout-huddle-split-all")
        .unwrap()
        .center();
    hvcx.simulate_click(split, Modifiers::default());
    hvcx.run_until_parked();
    assert_eq!(
        hud_pop.read_with(&hvcx, |w, _| w.huddle_focused_screen),
        None
    );

    // Enable Draw -> hue swatches appear -> pick hue index 2 (Yellow=55) -> disable Draw.
    let draw_pt = hvcx
        .debug_bounds("popout-huddle-stage-draw")
        .unwrap()
        .center();
    hvcx.simulate_click(draw_pt, Modifiers::default());
    hvcx.run_until_parked();
    hvcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    assert!(h_state.read_with(&hvcx, |s, _| s.draw_mode()));
    let hue2 = hvcx
        .debug_bounds("popout-draw-hue-2")
        .expect("draw hue swatch 2 must render when draw_mode is on")
        .center();
    hvcx.simulate_click(hue2, Modifiers::default());
    hvcx.run_until_parked();
    assert_eq!(h_state.read_with(&hvcx, |s, _| s.draw_hue()), 55);
    let draw_pt2 = hvcx
        .debug_bounds("popout-huddle-stage-draw")
        .unwrap()
        .center();
    hvcx.simulate_click(draw_pt2, Modifiers::default());
    hvcx.run_until_parked();
    hvcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    assert!(!h_state.read_with(&hvcx, |s, _| s.draw_mode()));
    assert!(hvcx.debug_bounds("popout-draw-hue-2").is_none());

    // Huddle thread reply via send_content routes into huddle_thread_local and emits threaded SendMessage.
    hvcx.update(|_, cx| {
        hud_pop.update(cx, |w, cx| {
            w.send_content(MessageContent::plain("huddle action item"), cx);
        });
    });
    assert_eq!(
        hud_pop.read_with(&hvcx, |w, _| w.huddle_thread_local.len()),
        1
    );
    assert!(
        sent.lock().expect("lock").iter().any(|c| matches!(
            c,
            Command::Messaging(MessagingCommand::SendMessage {
                thread_ts: Some(t),
                content,
                ..
            }) if t.as_str() == "1700000500.000100" && content.text == "huddle action item"
        )),
        "send_content in PopoutKind::Huddle must emit threaded SendMessage"
    );
}

#[gpui::test]
fn popout_canvas_upload_audio_only_error_banners_and_perf_diagnostics_work(
    cx: &mut TestAppContext,
) {
    use gpui_kit::Modifiers;
    use gpui_kit::component::WindowExt as _;
    use slackless_core::CollabCommand;
    use slackless_core::huddle::{HuddlePhase, HuddleSessionSnapshot};
    use std::cell::RefCell;
    use std::rc::Rc;

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });

    let fx = Arc::new(crate::fixtures::load());
    let ch = fx.channels[0].id.clone();
    let me = fx.self_user.clone();

    // 1. Live PopoutKind::Canvas upload: valid temp file emits CollabCommand::UploadFiles; missing file shows toast.
    let tmp = std::env::temp_dir().join(format!("slackless-popout-up-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).expect("mkdir");
    let up_file = tmp.join("diagram.txt");
    std::fs::write(&up_file, b"architecture notes").expect("write");

    let sent: Arc<Mutex<Vec<Command>>> = Arc::new(Mutex::new(Vec::new()));
    let sent_c = sent.clone();
    let fx_c = fx.clone();
    let ch_c = ch.clone();
    let doc = slackless_core::domain::canvas_doc::CanvasDoc::from_markdown(
        "Popout Spec".into(),
        "Live".into(),
        "# Popout Spec\n\nBody",
    );
    let can_win = cx.open_window(
        gpui::size(gpui::px(1100.), gpui::px(760.)),
        move |window, cx| {
            let pop = cx.new(|cx| {
                PopoutWindow::new(
                    PopoutRequest {
                        kind: PopoutKind::Canvas {
                            channel: Some(ch_c),
                            file_id: Some("F0POP_UP".into()),
                            doc,
                            open_browser_url: None,
                            on_jump: Rc::new(|_, _, _, _| {}),
                        },
                        title: "Popout Spec".into(),
                        fixtures: fx_c,
                        store: None,
                        team: None,
                        send: Arc::new(move |cmd| sent_c.lock().expect("lock").push(cmd)),
                        later_sync: None,
                        display_id: None,
                    },
                    window,
                    cx,
                )
            });
            gpui_kit::component::Root::new(pop, window, cx)
        },
    );
    let mut cvcx = gpui_kit::VisualTestContext::from_window(can_win.into(), cx);
    cvcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    let up_pt = cvcx
        .debug_bounds("canvas-header-upload-F0POP_UP")
        .expect("canvas-header-upload-F0POP_UP")
        .center();
    cvcx.simulate_click(up_pt, Modifiers::default());
    let up_cb = up_file.clone();
    cvcx.simulate_path_prompt_response(move |_| Some(vec![up_cb.clone()]));
    cvcx.run_until_parked();
    assert!(
        sent.lock().expect("lock").iter().any(|c| matches!(
            c,
            Command::Collab(CollabCommand::UploadFiles { files, .. })
                if files.len() == 1 && files[0].filename == "diagram.txt" && files[0].bytes.as_ref() == b"architecture notes"
        )),
        "popout canvas upload must emit CollabCommand::UploadFiles; got {:?}",
        sent.lock().expect("lock")
    );

    // Missing file triggers error toast without emitting UploadFiles.
    sent.lock().expect("lock").clear();
    let before_notifs = cvcx.update(|w, cx| w.notifications(cx).len());
    let up_pt2 = cvcx
        .debug_bounds("canvas-header-upload-F0POP_UP")
        .expect("canvas-header-upload-F0POP_UP")
        .center();
    cvcx.simulate_click(up_pt2, Modifiers::default());
    let missing = tmp.join("does-not-exist.bin");
    cvcx.simulate_path_prompt_response(move |_| Some(vec![missing.clone()]));
    cvcx.run_until_parked();
    assert!(sent.lock().expect("lock").is_empty());
    assert!(
        cvcx.update(|w, cx| w.notifications(cx).len()) > before_notifs,
        "missing file upload must surface error toast"
    );
    let _ = std::fs::remove_dir_all(&tmp);

    // 2. PopoutKind::Huddle audio_only + error banner + TX/RX perf diagnostics + empty captions state.
    let mut snap = HuddleSessionSnapshot {
        channel: ch,
        call_id: "R0POP_PERF".into(),
        phase: HuddlePhase::Connected,
        audio_only: true,
        error: Some("ICE connection degraded".into()),
        captions_enabled: false,
        ..Default::default()
    };
    snap.perf.cpu_tenths_pct = 42;
    snap.perf.rss_mb = 256;
    snap.perf.tx_backend = Some("VideoToolbox (HW)".into());
    snap.perf.tx_resolution = Some("1280x720".into());
    snap.perf.tx_fps_tenths = 300;
    snap.perf.tx_encode_us = 4500;
    snap.perf.tx_kbps = 1450;
    snap.perf.rx_backend = Some("OpenH264".into());
    snap.perf.rx_resolution = Some("1920x1080".into());
    snap.perf.rx_fps_tenths = 295;
    snap.perf.rx_decode_us = 3200;
    snap.perf.rx_kbps = 2100;
    let h_state = cx.update(|cx| HuddleState::new(fx.clone(), snap, vec![me], cx));
    let h_slot: Rc<RefCell<Option<Entity<PopoutWindow>>>> = Rc::new(RefCell::new(None));
    let h_in = h_slot.clone();
    let h_st = h_state.clone();
    let fx_h = fx.clone();
    let hud_win = cx.open_window(
        gpui::size(gpui::px(1200.), gpui::px(820.)),
        move |window, cx| {
            let pop = cx.new(|cx| {
                PopoutWindow::new(
                    PopoutRequest {
                        kind: PopoutKind::Huddle {
                            source: h_st.downgrade(),
                            on_jump: Rc::new(|_, _, _, _| {}),
                            on_open_canvas: Rc::new(|_, _| {}),
                        },
                        title: "Huddle Diagnostics".into(),
                        fixtures: fx_h,
                        store: None,
                        team: None,
                        send: Arc::new(|_| {}),
                        later_sync: None,
                        display_id: None,
                    },
                    window,
                    cx,
                )
            });
            *h_in.borrow_mut() = Some(pop.clone());
            gpui_kit::component::Root::new(pop, window, cx)
        },
    );
    let hud_pop = h_slot.borrow_mut().take().expect("huddle popout");
    let mut hvcx = gpui_kit::VisualTestContext::from_window(hud_win.into(), cx);
    for (drawer, expected_sel, hidden_sel) in [
        (
            HuddleDrawer::Diagnostics,
            "huddle-diag-copy-trace",
            "huddle-drawer-captions-scroll",
        ),
        (
            HuddleDrawer::Captions,
            "popout-huddle-mic",
            "huddle-diag-copy-trace",
        ),
    ] {
        hvcx.update(|window, cx| {
            hud_pop.update(cx, |w, cx| {
                w.huddle_drawer = Some(drawer);
                cx.notify();
            });
            let _ = window.draw(cx);
        });
        assert!(hvcx.debug_bounds(expected_sel).is_some());
        assert!(hvcx.debug_bounds(hidden_sel).is_none());
    }
    hvcx.update(|_, cx| {
        let s = h_state.read(cx).session();
        assert!(s.audio_only);
        assert_eq!(s.error.as_deref(), Some("ICE connection degraded"));
        assert_eq!(s.perf.tx_backend.as_deref(), Some("VideoToolbox (HW)"));
        assert_eq!(s.perf.rx_backend.as_deref(), Some("OpenH264"));
    });
}

#[gpui_kit::gpui::test]
fn popout_message_actions_delete_remind_image_viewer_and_secret_guard_work(
    cx: &mut gpui_kit::TestAppContext,
) {
    use gpui_kit::component::WindowExt as _;
    use slackless_core::types::{File, FileId, UserId};
    use std::cell::RefCell;

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });

    let mut fx = crate::fixtures::load();
    fx.sample = false;
    let ch = fx.channels[0].id.clone();
    let me = fx.self_user.clone();
    let ts_img = Ts::from("1700088001.000100");
    let ts_del = Ts::from("1700088002.000100");
    let mut img_msg = Message {
        ts: ts_img.clone(),
        user: Some(me.clone()),
        text: "screenshot".into(),
        ..Default::default()
    };
    img_msg.files.push(File {
        id: FileId::from("F0POP_IMG"),
        name: Some("snap.png".into()),
        mimetype: Some("image/png".into()),
        url_private: Some("https://files.slack.com/pri/snap.png".into()),
        ..Default::default()
    });
    let del_msg = Message {
        ts: ts_del.clone(),
        user: Some(me),
        text: "delete me".into(),
        ..Default::default()
    };
    fx.messages
        .insert(ch.clone(), vec![img_msg.clone(), del_msg.clone()]);
    let fx = Arc::new(fx);

    let sent: Arc<Mutex<Vec<Command>>> = Arc::new(Mutex::new(Vec::new()));
    let sent_cb = sent.clone();
    type JumpLog = Rc<RefCell<Vec<(ChannelId, Option<Ts>)>>>;
    let jumps: JumpLog = Rc::new(RefCell::new(Vec::new()));
    let jumps_cb = jumps.clone();
    let slot: Rc<RefCell<Option<Entity<PopoutWindow>>>> = Rc::new(RefCell::new(None));
    let slot_in = slot.clone();
    let ch_in = ch.clone();
    let win = cx.open_window(
        gpui::size(gpui::px(900.), gpui::px(700.)),
        move |window, cx| {
            let pop = cx.new(|cx| {
                PopoutWindow::new(
                    PopoutRequest {
                        kind: PopoutKind::Conversation {
                            channel: ch_in,
                            on_jump: Rc::new(move |c, t, _, _| {
                                jumps_cb.borrow_mut().push((c, t));
                            }),
                        },
                        title: "#eng".into(),
                        fixtures: fx,
                        store: None,
                        team: None,
                        send: Arc::new(move |cmd| sent_cb.lock().unwrap().push(cmd)),
                        later_sync: None,
                        display_id: None,
                    },
                    window,
                    cx,
                )
            });
            *slot_in.borrow_mut() = Some(pop.clone());
            gpui_kit::component::Root::new(pop, window, cx)
        },
    );
    let pop = slot.borrow_mut().take().expect("PopoutWindow");
    let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);

    vcx.update(|window, cx| {
        pop.update(cx, |w, cx| {
            w.messages = vec![img_msg.clone(), del_msg.clone()];
            w.handle_message_action(
                ch.clone(),
                img_msg.clone(),
                MessageAction::TogglePin,
                window,
                cx,
            );
            w.handle_message_action(
                ch.clone(),
                del_msg.clone(),
                MessageAction::MarkUnread,
                window,
                cx,
            );
            w.handle_message_action(
                ch.clone(),
                img_msg.clone(),
                MessageAction::ViewHistory,
                window,
                cx,
            );
            w.handle_message_action(
                ch.clone(),
                img_msg.clone(),
                MessageAction::OpenProfile(UserId::from("U1")),
                window,
                cx,
            );
            w.handle_message_action(
                ch.clone(),
                img_msg.clone(),
                MessageAction::OpenImage(crate::image_viewer::ImageOrigin::File(0)),
                window,
                cx,
            );
        });
        let _ = window.draw(cx);
        assert!(pop.read(cx).image_viewer.is_some());
    });
    let viewer = vcx.update(|_, cx| pop.read(cx).image_viewer.clone().expect("viewer"));
    vcx.update(|_, cx| {
        viewer.update(cx, |_, cx| cx.emit(crate::image_viewer::ViewerEvent::Close));
    });
    vcx.run_until_parked();
    assert!(vcx.update(|_, cx| pop.read(cx).image_viewer.is_none()));
    assert_eq!(jumps.borrow().len(), 2);

    vcx.update(|window, cx| {
        pop.update(cx, |w, cx| {
            w.handle_message_action(
                ch.clone(),
                del_msg.clone(),
                MessageAction::Delete,
                window,
                cx,
            );
        });
        let _ = window.draw(cx);
        assert!(window.has_active_dialog(cx));
    });
    vcx.simulate_keystrokes("enter");
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(!window.has_active_dialog(cx));
        assert!(!pop.read(cx).messages.iter().any(|m| m.ts == ts_del));
    });

    vcx.update(|window, cx| {
        pop.update(cx, |w, cx| {
            w.handle_message_action(
                ch.clone(),
                img_msg.clone(),
                MessageAction::RemindCustom,
                window,
                cx,
            );
        });
        let _ = window.draw(cx);
        assert!(window.has_active_dialog(cx));
    });
    vcx.simulate_keystrokes("enter");
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        if window.has_active_dialog(cx) {
            window.close_dialog(cx);
        }
    });

    let secret_text = "token ghp_1234567890abcdef1234567890abcdef1234";
    vcx.update(|window, cx| {
        pop.update(cx, |w, cx| {
            w.send_content_guarded(
                slackless_core::api::MessageContent::plain(secret_text),
                Some(window),
                cx,
            );
        });
        let _ = window.draw(cx);
        assert!(window.has_active_dialog(cx));
    });
    vcx.simulate_keystrokes("escape");
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(!window.has_active_dialog(cx));
        let restored = pop
            .read(cx)
            .composer
            .as_ref()
            .expect("composer")
            .read(cx)
            .text()
            .to_owned();
        assert_eq!(restored, secret_text);
        pop.update(cx, |w, cx| {
            w.send_content_guarded(
                slackless_core::api::MessageContent::plain(secret_text),
                Some(window),
                cx,
            );
        });
        let _ = window.draw(cx);
        assert!(window.has_active_dialog(cx));
    });
    vcx.simulate_keystrokes("enter");
    vcx.run_until_parked();

    let cmds = sent.lock().unwrap();
    assert!(cmds.iter().any(|c| matches!(
        c,
        Command::Messaging(MessagingCommand::SetPinned { ts, pinned: true, .. }) if ts == &ts_img
    )));
    assert!(
        cmds.iter()
            .any(|c| matches!(c, Command::Messaging(MessagingCommand::MarkUnread { .. })))
    );
    assert!(cmds.iter().any(|c| matches!(
        c,
        Command::Messaging(MessagingCommand::DeleteMessage { ts, .. }) if ts == &ts_del
    )));
    assert!(cmds.iter().any(|c| matches!(
        c,
        Command::Messaging(MessagingCommand::SendMessage { content, .. }) if content.text == secret_text
    )));
}

#[gpui::test]
fn popout_canvas_window_forwards_edit_comments_share_upload_delete_and_files_commands(
    cx: &mut TestAppContext,
) {
    use crate::canvas::{CanvasBlock, CanvasDoc, CanvasEmbedKind, MediaKind};
    use gpui_kit::{AppContext as _, Modifiers, px, size};
    use slackless_core::CollabCommand;

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
        crate::canvas::clear_ui_store(cx);
    });

    let mut fx = crate::fixtures::load();
    fx.sample = false;
    let ch = fx.channels[0].id.clone();
    let fx = Arc::new(fx);

    let sent: Arc<Mutex<Vec<Command>>> = Arc::new(Mutex::new(Vec::new()));
    let sent_cb = sent.clone();
    let send: CommandForward = Arc::new(move |cmd| sent_cb.lock().unwrap().push(cmd));
    let on_jump: JumpHandler = Rc::new(|_, _, _, _| {});

    let doc = CanvasDoc {
        title: "Popout Runbook".into(),
        meta: "Live canvas".into(),
        section_ids: Vec::new(),
        blocks: vec![
            CanvasBlock::Heading {
                level: 1,
                text: "Overview".into(),
            },
            CanvasBlock::Paragraph("Ping <@U01ALICE|Alice> in <#C0GENERAL|general>".into()),
            CanvasBlock::ProfileCard {
                user_id: "U01ALICE".into(),
                display_name: Some("Alice".into()),
                title: Some("Staff".into()),
                handle: Some("alice".into()),
            },
            CanvasBlock::DocEmbed {
                kind: CanvasEmbedKind::Canvas,
                file_id: "F0EMBED1".into(),
                title: "Sub-doc".into(),
                url: "https://acme.slack.com/docs/T1/F0EMBED1".into(),
            },
            CanvasBlock::MediaEmbed {
                kind: MediaKind::Audio,
                title: "Clip".into(),
                url: "https://files.slack.com/clip.m4a".into(),
                file_id: Some("F0CLIP1".into()),
                duration: Some("0:30".into()),
                mime: Some("audio/mp4".into()),
            },
        ],
    };

    let mut pop_slot: Option<Entity<PopoutWindow>> = None;
    let win = cx.open_window(size(px(1200.), px(900.)), |window, cx| {
        let w = cx.new(|cx| {
            PopoutWindow::new(
                PopoutRequest {
                    kind: PopoutKind::Canvas {
                        doc,
                        file_id: Some("F0POPCNV".into()),
                        channel: Some(ch.clone()),
                        open_browser_url: Some("https://acme.slack.com/docs/T1/F0POPCNV".into()),
                        on_jump,
                    },
                    title: "Popout Runbook".into(),
                    fixtures: fx.clone(),
                    store: None,
                    team: None,
                    send,
                    later_sync: None,
                    display_id: None,
                },
                window,
                cx,
            )
        });
        pop_slot = Some(w.clone());
        gpui_kit::component::Root::new(w, window, cx)
    });
    let _pop = pop_slot.expect("PopoutWindow");
    let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });

    let edit_btn = vcx
        .debug_bounds("canvas-edit-toggle-F0POPCNV")
        .expect("canvas-edit-toggle")
        .center();
    vcx.simulate_click(edit_btn, Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    let save_btn = vcx
        .debug_bounds("canvas-save-btn")
        .expect("canvas-save-btn")
        .center();
    vcx.simulate_click(save_btn, Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });

    let cmt_btn = vcx
        .debug_bounds("canvas-comments-F0POPCNV")
        .expect("canvas-comments")
        .center();
    vcx.simulate_click(cmt_btn, Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    let post_bounds = vcx
        .debug_bounds("canvas-comment-post-F0POPCNV")
        .expect("canvas-comment-post");
    vcx.simulate_click(
        gpui_kit::point(post_bounds.center().x, post_bounds.origin.y - px(24.)),
        Modifiers::default(),
    );
    vcx.simulate_input("Looks solid");
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    let post_btn = vcx
        .debug_bounds("canvas-comment-post-F0POPCNV")
        .expect("canvas-comment-post")
        .center();
    vcx.simulate_click(post_btn, Modifiers::default());
    vcx.run_until_parked();

    let share_btn = vcx
        .debug_bounds("canvas-share-btn-F0POPCNV")
        .expect("canvas-share-btn")
        .center();
    vcx.simulate_click(share_btn, Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    let share_sub_bounds = vcx
        .debug_bounds("canvas-share-submit-F0POPCNV")
        .expect("canvas-share-submit");
    vcx.simulate_click(
        gpui_kit::point(share_sub_bounds.origin.x - px(80.), px(130.)),
        Modifiers::default(),
    );
    vcx.simulate_input("#C0GENERAL");
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    let share_sub = vcx
        .debug_bounds("canvas-share-submit-F0POPCNV")
        .expect("canvas-share-submit")
        .center();
    vcx.simulate_click(share_sub, Modifiers::default());
    vcx.run_until_parked();
    let share_btn2 = vcx
        .debug_bounds("canvas-share-btn-F0POPCNV")
        .expect("canvas-share-btn close")
        .center();
    vcx.simulate_click(share_btn2, Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });

    let tmp_file =
        std::env::temp_dir().join(format!("slackless-popout-cnv-{}.txt", std::process::id()));
    std::fs::write(&tmp_file, b"diagram bytes").expect("write temp upload");
    let up_ok = tmp_file.clone();
    let upload_btn = vcx
        .debug_bounds("canvas-header-upload-F0POPCNV")
        .expect("canvas-header-upload")
        .center();
    vcx.simulate_click(upload_btn, Modifiers::default());
    vcx.simulate_path_prompt_response(move |_| Some(vec![up_ok.clone()]));
    vcx.run_until_parked();
    let _ = std::fs::remove_file(&tmp_file);

    let missing_file = std::env::temp_dir().join("slackless-popout-cnv-missing-never.txt");
    let upload_btn2 = vcx
        .debug_bounds("canvas-header-upload-F0POPCNV")
        .expect("canvas-header-upload missing")
        .center();
    vcx.simulate_click(upload_btn2, Modifiers::default());
    vcx.simulate_path_prompt_response(move |_| Some(vec![missing_file.clone()]));
    vcx.run_until_parked();

    let more_btn = vcx
        .debug_bounds("canvas-more-menu-F0POPCNV")
        .expect("canvas-more-menu")
        .center();
    vcx.simulate_click(more_btn, Modifiers::default());
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    vcx.simulate_keystrokes("down down down enter");
    vcx.run_until_parked();
    let clip = vcx.update(|_, cx| cx.read_from_clipboard().and_then(|c| c.text()));
    assert!(
        clip.as_deref().is_some_and(|s| s.contains("Overview")),
        "Export Markdown must copy canvas markdown to clipboard, got {clip:?}"
    );

    let more_btn2 = vcx
        .debug_bounds("canvas-more-menu-F0POPCNV")
        .expect("canvas-more-menu delete")
        .center();
    vcx.simulate_click(more_btn2, Modifiers::default());
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    vcx.simulate_keystrokes("down down down down enter");
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    let del_confirm = vcx
        .debug_bounds("canvas-del-confirm-F0POPCNV")
        .expect("canvas-del-confirm")
        .center();
    vcx.simulate_click(del_confirm, Modifiers::default());
    vcx.run_until_parked();

    let cmds = sent.lock().unwrap();
    assert!(cmds.iter().any(|c| matches!(
        c,
        Command::Collab(CollabCommand::EditCanvas { file_id, .. }) if file_id == "F0POPCNV"
    )));
    assert!(cmds.iter().any(|c| matches!(
        c,
        Command::Collab(CollabCommand::LoadCanvasComments { canvas_id }) if canvas_id == "F0POPCNV"
    )));
    assert!(cmds.iter().any(|c| matches!(
        c,
        Command::Collab(CollabCommand::PostCanvasComment { canvas_id, text, .. })
            if canvas_id == "F0POPCNV" && text == "Looks solid"
    )));
    assert!(cmds.iter().any(|c| matches!(
        c,
        Command::Collab(CollabCommand::SetCanvasAccess { canvas_id, channel_ids, .. })
            if canvas_id == "F0POPCNV" && channel_ids.iter().any(|c| c.as_str() == "C0GENERAL")
    )));
    assert!(cmds.iter().any(|c| matches!(
        c,
        Command::Collab(CollabCommand::UploadFiles { channel, files, .. })
            if channel == &ch && files.len() == 1
    )));
    assert!(cmds.iter().any(|c| matches!(
        c,
        Command::Collab(CollabCommand::DeleteCanvas { canvas_id }) if canvas_id == "F0POPCNV"
    )));
    vcx.update(|_, cx| crate::canvas::clear_ui_store(cx));
}

#[gpui::test]
fn popout_files_window_syncs_empty_and_populated_items_from_files_page(cx: &mut TestAppContext) {
    use gpui_kit::{AppContext as _, px, size};
    use std::cell::RefCell;

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });

    let mut empty_fx = crate::fixtures::load();
    empty_fx.sample = false;
    empty_fx.messages.clear();
    let empty_fx = Arc::new(empty_fx);
    let full_fx = Arc::new(crate::fixtures::load());

    type PageSlot = Rc<RefCell<Option<Entity<crate::files_page::FilesPage>>>>;
    let page_slot: PageSlot = Rc::new(RefCell::new(None));
    let pop_slot: Rc<RefCell<Option<Entity<PopoutWindow>>>> = Rc::new(RefCell::new(None));
    let page_in = page_slot.clone();
    let pop_in = pop_slot.clone();
    let fx_in = empty_fx.clone();

    let win = cx.open_window(size(px(800.), px(600.)), move |window, cx| {
        let page = crate::files_page::FilesPage::new(fx_in.clone(), window, cx);
        *page_in.borrow_mut() = Some(page.clone());
        let pop = cx.new(|cx| {
            PopoutWindow::new(
                PopoutRequest {
                    kind: PopoutKind::Files {
                        source: page.downgrade(),
                        on_jump: Rc::new(|_, _, _, _| {}),
                    },
                    title: "Files".into(),
                    fixtures: fx_in,
                    store: None,
                    team: None,
                    send: Arc::new(|_| {}),
                    later_sync: None,
                    display_id: None,
                },
                window,
                cx,
            )
        });
        *pop_in.borrow_mut() = Some(pop.clone());
        gpui_kit::component::Root::new(pop, window, cx)
    });
    let page = page_slot.borrow_mut().take().expect("FilesPage");
    let pop = pop_slot.borrow_mut().take().expect("PopoutWindow");
    let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);

    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(pop.read(cx).files_items.is_empty());
    });

    vcx.update(|_, cx| {
        page.update(cx, |p, cx| p.set_fixtures(full_fx, cx));
    });
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(
            !pop.read(cx).files_items.is_empty(),
            "popout Files window must sync updated items from observed FilesPage"
        );
    });
}

#[gpui::test]
fn popout_thread_and_huddle_drawer_use_thread_image_caps(cx: &mut TestAppContext) {
    use std::cell::RefCell;

    use slackless_core::huddle::{HuddlePhase, HuddleSessionSnapshot};
    use slackless_core::types::{File, FileId};

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });
    let mut fx = crate::fixtures::load();
    let ch = fx.channels[0].id.clone();
    let root_ts = Ts::from("1700000900.000100");
    let reply_ts = Ts::from("1700000901.000100");
    let make_img_msg = |ts: Ts, file_id: &str, thread_ts: Option<Ts>| Message {
        ts,
        user: Some(fx.self_user.clone()),
        text: "screenshot".into(),
        thread_ts,
        files: vec![File {
            id: FileId::from(file_id),
            name: Some("shot.png".into()),
            mimetype: Some("image/png".into()),
            original_w: Some(1920),
            original_h: Some(1080),
            thumb_480: Some("https://files.slack.com/t/480.png".into()),
            thumb_720: Some("https://files.slack.com/t/720.png".into()),
            ..Default::default()
        }],
        ..Default::default()
    };
    let conv_msg = make_img_msg(root_ts.clone(), "F_POP_CONV", None);
    let thread_msg = make_img_msg(reply_ts.clone(), "F_POP_THREAD", Some(root_ts.clone()));
    fx.messages.insert(ch.clone(), vec![conv_msg]);
    fx.threads
        .insert((ch.clone(), root_ts.clone()), vec![thread_msg.clone()]);
    let fixtures = Arc::new(fx);

    // 1. Popout Conversation -> Channel cap (235pt); Popout Thread -> Thread cap (154pt).
    for (case, kind, selector, expected_h) in [
        (
            "popout conversation uses Channel cap",
            PopoutKind::Conversation {
                channel: ch.clone(),
                on_jump: Rc::new(|_, _, _, _| {}),
            },
            "file-open-F_POP_CONV",
            235.0_f32,
        ),
        (
            "popout thread uses Thread cap",
            PopoutKind::Thread {
                channel: ch.clone(),
                thread_ts: root_ts.clone(),
                on_jump: Rc::new(|_, _, _, _| {}),
            },
            "file-open-F_POP_THREAD",
            154.0_f32,
        ),
    ] {
        let fx_in = fixtures.clone();
        let win = cx.open_window(gpui::size(px(900.), px(700.)), move |window, cx| {
            let pop = cx.new(|cx| {
                PopoutWindow::new(
                    PopoutRequest {
                        kind,
                        title: case.into(),
                        fixtures: fx_in,
                        store: None,
                        team: None,
                        send: Arc::new(|_| {}),
                        later_sync: None,
                        display_id: None,
                    },
                    window,
                    cx,
                )
            });
            gpui_kit::component::Root::new(pop, window, cx)
        });
        let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        let bounds = vcx
            .debug_bounds(selector)
            .unwrap_or_else(|| panic!("{case}: {selector} must render"));
        let h = f32::from(bounds.size.height);
        assert!(
            (h - expected_h).abs() <= 1.0,
            "{case}: expected height ~{expected_h}pt, got {h}pt"
        );
    }

    // 2. Huddle thread drawer uses Thread cap (154pt).
    let state = cx.update(|cx| {
        HuddleState::new(
            fixtures.clone(),
            HuddleSessionSnapshot {
                phase: HuddlePhase::Connected,
                channel: ch.clone(),
                call_id: "R_IMG_CAP".into(),
                thread_root_ts: Some(root_ts.clone()),
                ..Default::default()
            },
            vec![fixtures.self_user.clone()],
            cx,
        )
    });
    let pop_slot = Rc::new(RefCell::new(None));
    let pop_in = pop_slot.clone();
    let fx_h = fixtures.clone();
    let state_weak = state.downgrade();
    let win_h = cx.open_window(gpui::size(px(1100.), px(760.)), move |window, cx| {
        let pop = cx.new(|cx| {
            PopoutWindow::new(
                PopoutRequest {
                    kind: PopoutKind::Huddle {
                        source: state_weak,
                        on_jump: Rc::new(|_, _, _, _| {}),
                        on_open_canvas: Rc::new(|_, _| {}),
                    },
                    title: "Huddle".into(),
                    fixtures: fx_h,
                    store: None,
                    team: None,
                    send: Arc::new(|_| {}),
                    later_sync: None,
                    display_id: None,
                },
                window,
                cx,
            )
        });
        *pop_in.borrow_mut() = Some(pop.clone());
        gpui_kit::component::Root::new(pop, window, cx)
    });
    let pop_h = pop_slot.borrow_mut().take().expect("huddle popout");
    let mut vcx_h = gpui_kit::VisualTestContext::from_window(win_h.into(), cx);
    vcx_h.update(|window, cx| {
        pop_h.update(cx, |win, cx| {
            win.huddle_drawer = Some(HuddleDrawer::Thread);
            win.huddle_thread_local = vec![thread_msg];
            cx.notify();
        });
        let _ = window.draw(cx);
    });
    let drawer_bounds = vcx_h
        .debug_bounds("file-open-F_POP_THREAD")
        .expect("huddle drawer image must render");
    let drawer_h = f32::from(drawer_bounds.size.height);
    assert!(
        (drawer_h - 154.0).abs() <= 1.0,
        "huddle thread drawer must use Thread cap (~154pt), got {drawer_h}pt"
    );
}

#[gpui::test]
fn popout_composer_events_schedule_gif_typing_slash_and_huddle_edit_last(cx: &mut TestAppContext) {
    use std::cell::RefCell;

    use gpui_kit::component::WindowExt as _;
    use slackless_core::CollabCommand;
    use slackless_core::api::GifItem;
    use slackless_core::huddle::{HuddlePhase, HuddleSessionSnapshot};
    use slackless_core::types::UserId;

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });

    // 1. Live Conversation popout: Typing, Schedule, ScheduleCustom, OpenGifPicker + PickGif,
    //    /shrug, live remote /command, and main-window-only /status (draft restored).
    let mut live_fx = crate::fixtures::load();
    live_fx.sample = false;
    let channel = live_fx.channels[0].id.clone();
    let live_fx = Arc::new(live_fx);

    let sent: Arc<Mutex<Vec<Command>>> = Arc::new(Mutex::new(Vec::new()));
    let sent_cb = sent.clone();
    let send: CommandForward = Arc::new(move |cmd| sent_cb.lock().unwrap().push(cmd));

    let pop_slot: Rc<RefCell<Option<Entity<PopoutWindow>>>> = Rc::new(RefCell::new(None));
    let pop_in = pop_slot.clone();
    let ch_in = channel.clone();
    let fx_in = live_fx.clone();
    let send_in = send.clone();
    let win = cx.open_window(gpui::size(px(820.), px(640.)), move |window, cx| {
        let pop = cx.new(|cx| {
            PopoutWindow::new(
                PopoutRequest {
                    kind: PopoutKind::Conversation {
                        channel: ch_in,
                        on_jump: Rc::new(|_, _, _, _| {}),
                    },
                    title: "# general".into(),
                    fixtures: fx_in,
                    store: None,
                    team: None,
                    send: send_in,
                    later_sync: None,
                    display_id: None,
                },
                window,
                cx,
            )
        });
        *pop_in.borrow_mut() = Some(pop.clone());
        gpui_kit::component::Root::new(pop, window, cx)
    });
    let pop = pop_slot.borrow_mut().take().expect("live popout");
    let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);

    let sample_gif = GifItem {
        id: "gif-1".into(),
        title: "Party parrot".into(),
        still_url: "https://media.giphy.com/media/1/200_s.gif".into(),
        preview_url: "https://media.giphy.com/media/1/200.gif".into(),
        url: "https://giphy.com/gifs/1".into(),
    };

    vcx.update(|_, cx| {
        let comp = pop.read(cx).composer.clone().expect("composer");
        comp.update(cx, |_, cx| {
            cx.emit(ComposerEvent::Typing);
            cx.emit(ComposerEvent::Schedule {
                text: "Ship release".into(),
                when: crate::drafts::SendLater::InOneHour,
            });
            cx.emit(ComposerEvent::ScheduleCustom("Custom follow-up".into()));
        });
    });
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(
            window.has_active_dialog(cx),
            "ScheduleCustom in live popout must open the custom schedule dialog"
        );
        window.close_dialog(cx);
        let comp = pop.read(cx).composer.clone().expect("composer");
        comp.update(cx, |_, cx| {
            cx.emit(ComposerEvent::OpenGifPicker(point(px(200.), px(240.))));
        });
    });
    vcx.run_until_parked();
    vcx.update(|_, cx| {
        assert!(
            pop.read(cx).picker.is_some(),
            "OpenGifPicker must open the picker overlay"
        );
        let picker = pop.read(cx).emoji_picker.clone().expect("emoji_picker");
        let gif = sample_gif.clone();
        picker.update(cx, |_, cx| cx.emit(EmojiPickerEvent::PickGif(gif)));
    });
    vcx.run_until_parked();
    vcx.update(|_, cx| {
        let comp = pop.read(cx).composer.clone().expect("composer");
        assert!(
            pop.read(cx).picker.is_none(),
            "PickGif must close the picker overlay"
        );
        assert_eq!(
            comp.read(cx).pending_gif.as_ref(),
            Some(&sample_gif),
            "PickGif must stage the GIF in the popout composer"
        );
        let shrug = crate::slash::parse("/shrug hello").expect("parse /shrug");
        let jira = crate::slash::parse("/jira PROJ-42").expect("parse /jira");
        let status = crate::slash::parse("/status in a meeting").expect("parse /status");
        comp.update(cx, |_, cx| {
            cx.emit(ComposerEvent::SlashCommand(shrug));
            cx.emit(ComposerEvent::SlashCommand(jira));
            cx.emit(ComposerEvent::SlashCommand(status));
        });
    });
    vcx.run_until_parked();
    vcx.read(|cx| {
        let comp = pop.read(cx).composer.as_ref().expect("composer");
        assert_eq!(
            comp.read(cx).text(),
            "/status in a meeting",
            "unsupported slash command in popout must restore the draft"
        );
    });
    drop(vcx);

    {
        let cmds = sent.lock().unwrap();
        assert!(
            cmds.iter().any(|c| matches!(
                c,
                Command::Messaging(MessagingCommand::Typing {
                    channel: ch,
                    thread_ts: None,
                }) if ch == &channel
            )),
            "live popout must forward MessagingCommand::Typing; got {cmds:?}"
        );
        assert!(
            cmds.iter().any(|c| matches!(
                c,
                Command::Messaging(MessagingCommand::ScheduleMessage {
                    channel: ch,
                    post_at,
                    content,
                    thread_ts: None,
                }) if ch == &channel && *post_at > 0 && content.text == "Ship release"
            )),
            "live popout must forward MessagingCommand::ScheduleMessage; got {cmds:?}"
        );
        assert!(
            cmds.iter().any(|c| matches!(
                c,
                Command::Collab(CollabCommand::SearchGifs { query }) if query.is_empty()
            )),
            "OpenGifPicker must open PickerTab::Gifs and trigger featured GIF fetch; got {cmds:?}"
        );
        assert!(
            cmds.iter().any(|c| matches!(
                c,
                Command::Messaging(MessagingCommand::SendMessage { content, .. })
                    if content.text == format!("hello {}", crate::slash::SHRUG)
            )),
            "/shrug in popout must send formatted shrug text; got {cmds:?}"
        );
        assert!(
            cmds.iter().any(|c| matches!(
                c,
                Command::Messaging(MessagingCommand::RunCommand {
                    channel: ch,
                    command,
                    args,
                    thread_ts: None,
                    ..
                }) if ch == &channel && command == "/jira" && args == "PROJ-42"
            )),
            "live remote slash command in popout must forward RunCommand; got {cmds:?}"
        );
    }

    // 2. Sample/fixture Conversation popout: Schedule & SlashCommand never silently lose text.
    let sample_fx = Arc::new(crate::fixtures::load());
    let sample_sent: Arc<Mutex<Vec<Command>>> = Arc::new(Mutex::new(Vec::new()));
    let sample_cb = sample_sent.clone();
    let sample_send: CommandForward = Arc::new(move |cmd| sample_cb.lock().unwrap().push(cmd));
    let sample_slot: Rc<RefCell<Option<Entity<PopoutWindow>>>> = Rc::new(RefCell::new(None));
    let sample_in = sample_slot.clone();
    let ch_s = channel.clone();
    let fx_s = sample_fx.clone();
    let win_s = cx.open_window(gpui::size(px(720.), px(600.)), move |window, cx| {
        let pop = cx.new(|cx| {
            PopoutWindow::new(
                PopoutRequest {
                    kind: PopoutKind::Conversation {
                        channel: ch_s,
                        on_jump: Rc::new(|_, _, _, _| {}),
                    },
                    title: "# general".into(),
                    fixtures: fx_s,
                    store: None,
                    team: None,
                    send: sample_send,
                    later_sync: None,
                    display_id: None,
                },
                window,
                cx,
            )
        });
        *sample_in.borrow_mut() = Some(pop.clone());
        gpui_kit::component::Root::new(pop, window, cx)
    });
    let sample_pop = sample_slot.borrow_mut().take().expect("sample popout");
    let mut vcx_s = gpui_kit::VisualTestContext::from_window(win_s.into(), cx);
    vcx_s.update(|_, cx| {
        let comp = sample_pop.read(cx).composer.clone().expect("composer");
        comp.update(cx, |_, cx| {
            cx.emit(ComposerEvent::Typing);
            cx.emit(ComposerEvent::Schedule {
                text: "Keep my scheduled draft".into(),
                when: crate::drafts::SendLater::TomorrowMorning,
            });
        });
    });
    vcx_s.run_until_parked();
    vcx_s.update(|_, cx| {
        let comp = sample_pop.read(cx).composer.clone().expect("composer");
        assert_eq!(
            comp.read(cx).text(),
            "Keep my scheduled draft",
            "Schedule in sample popout must restore the draft instead of dropping it"
        );
        let remind = crate::slash::parse("/remind me tomorrow").expect("parse /remind");
        comp.update(cx, |_, cx| cx.emit(ComposerEvent::SlashCommand(remind)));
    });
    vcx_s.run_until_parked();
    vcx_s.read(|cx| {
        let comp = sample_pop.read(cx).composer.as_ref().expect("composer");
        assert_eq!(
            comp.read(cx).text(),
            "/remind me tomorrow",
            "unsupported slash command in sample popout must restore the draft"
        );
    });
    drop(vcx_s);
    assert!(
        sample_sent.lock().unwrap().is_empty(),
        "sample popout must not emit live Typing/Schedule/RunCommand commands"
    );

    // 3. Huddle popout: EditLast finds self user's latest editable message in
    //    huddle_thread_store_msgs and huddle_thread_local; Schedule restores draft.
    let huddle_sent: Arc<Mutex<Vec<Command>>> = Arc::new(Mutex::new(Vec::new()));
    let huddle_cb = huddle_sent.clone();
    let huddle_send: CommandForward = Arc::new(move |cmd| huddle_cb.lock().unwrap().push(cmd));
    let huddle_state = cx.update(|cx| {
        HuddleState::new(
            live_fx.clone(),
            HuddleSessionSnapshot {
                phase: HuddlePhase::Connected,
                channel: channel.clone(),
                thread_root_ts: Some(Ts::from("1700000001.000100")),
                ..Default::default()
            },
            vec![live_fx.self_user.clone()],
            cx,
        )
    });
    let huddle_slot: Rc<RefCell<Option<Entity<PopoutWindow>>>> = Rc::new(RefCell::new(None));
    let huddle_in = huddle_slot.clone();
    let fx_h = live_fx.clone();
    let state_weak = huddle_state.downgrade();
    let win_h = cx.open_window(gpui::size(px(960.), px(640.)), move |window, cx| {
        let pop = cx.new(|cx| {
            PopoutWindow::new(
                PopoutRequest {
                    kind: PopoutKind::Huddle {
                        source: state_weak,
                        on_jump: Rc::new(|_, _, _, _| {}),
                        on_open_canvas: Rc::new(|_, _| {}),
                    },
                    title: "Huddle".into(),
                    fixtures: fx_h,
                    store: None,
                    team: None,
                    send: huddle_send,
                    later_sync: None,
                    display_id: None,
                },
                window,
                cx,
            )
        });
        *huddle_in.borrow_mut() = Some(pop.clone());
        gpui_kit::component::Root::new(pop, window, cx)
    });
    let huddle_pop = huddle_slot.borrow_mut().take().expect("huddle popout");
    let mut vcx_h = gpui_kit::VisualTestContext::from_window(win_h.into(), cx);
    let self_user = live_fx.self_user.clone();
    let store_own_ts = Ts::from("1700000010.000100");
    let peer_ts = Ts::from("1700000011.000100");
    let local_own_ts = Ts::from("1700000012.000100");
    vcx_h.update(|_, cx| {
        huddle_pop.update(cx, |win, _| {
            win.huddle_thread_store_msgs = vec![
                Message {
                    ts: store_own_ts.clone(),
                    user: Some(self_user.clone()),
                    text: "stored huddle reply".into(),
                    ..Default::default()
                },
                Message {
                    ts: peer_ts,
                    user: Some(UserId::from("U0OTHER")),
                    text: "peer huddle reply".into(),
                    ..Default::default()
                },
            ];
        });
        let comp = huddle_pop
            .read(cx)
            .composer
            .clone()
            .expect("huddle composer");
        comp.update(cx, |_, cx| cx.emit(ComposerEvent::EditLast));
    });
    vcx_h.run_until_parked();
    vcx_h.update(|_, cx| {
        {
            let win = huddle_pop.read(cx);
            let (_, edit_ts, input, _) = win
                .editing
                .as_ref()
                .expect("EditLast in Huddle must open inline edit on latest own store message");
            assert_eq!(*edit_ts, store_own_ts);
            assert_eq!(input.read(cx).value().as_ref(), "stored huddle reply");
        }
        // Newer optimistic local message takes precedence over older store message.
        huddle_pop.update(cx, |win, _| {
            win.editing = None;
            win.huddle_thread_local.push(Message {
                ts: local_own_ts.clone(),
                user: Some(self_user),
                text: "local huddle reply".into(),
                ..Default::default()
            });
        });
        let comp = huddle_pop
            .read(cx)
            .composer
            .clone()
            .expect("huddle composer");
        comp.update(cx, |_, cx| cx.emit(ComposerEvent::EditLast));
    });
    vcx_h.run_until_parked();
    vcx_h.update(|_, cx| {
        {
            let win = huddle_pop.read(cx);
            let (_, edit_ts, input, _) = win
                .editing
                .as_ref()
                .expect("EditLast in Huddle must prefer latest own huddle_thread_local message");
            assert_eq!(*edit_ts, local_own_ts);
            assert_eq!(input.read(cx).value().as_ref(), "local huddle reply");
        }
        // Scheduling is unsupported in Huddle and must restore the draft rather than drop it.
        let comp = huddle_pop
            .read(cx)
            .composer
            .clone()
            .expect("huddle composer");
        comp.update(cx, |_, cx| {
            cx.emit(ComposerEvent::Schedule {
                text: "Huddle note".into(),
                when: crate::drafts::SendLater::InThirtyMinutes,
            });
        });
    });
    vcx_h.run_until_parked();
    vcx_h.read(|cx| {
        let comp = huddle_pop
            .read(cx)
            .composer
            .as_ref()
            .expect("huddle composer");
        assert_eq!(
            comp.read(cx).text(),
            "Huddle note",
            "Schedule on Huddle popout must restore the draft"
        );
    });
    drop(vcx_h);
    assert!(
        !huddle_sent.lock().unwrap().iter().any(|c| matches!(
            c,
            Command::Messaging(MessagingCommand::ScheduleMessage { .. })
        )),
        "Huddle popout must not emit ScheduleMessage"
    );
}

#[gpui::test]
fn popout_thread_and_huddle_copy_link_and_forward_preserve_thread_params(cx: &mut TestAppContext) {
    use std::cell::RefCell;

    use slackless_core::huddle::{HuddlePhase, HuddleSessionSnapshot};

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });

    let fixtures = Arc::new(crate::fixtures::load());
    let channel = fixtures.channels[0].id.clone();
    let root_ts = Ts::from("1760000100.000100");
    let reply_ts = Ts::from("1760000100.000200");
    let root_msg = Message {
        ts: root_ts.clone(),
        text: "Thread root".into(),
        ..Default::default()
    };
    let reply_msg = Message {
        ts: reply_ts.clone(),
        // Intentionally omit `message.thread_ts` to prove the popout resolves the thread root
        // from PopoutKind::Thread and PopoutKind::Huddle as well as message.thread_ts.
        thread_ts: None,
        text: "Thread reply".into(),
        ..Default::default()
    };
    let expected_suffix = format!(
        "/archives/{channel}/p{}?thread_ts={root_ts}&cid={channel}",
        reply_ts.as_str().replace('.', "")
    );

    // 1. PopoutKind::Thread
    let thread_slot: Rc<RefCell<Option<Entity<PopoutWindow>>>> = Rc::new(RefCell::new(None));
    let thread_in = thread_slot.clone();
    let ch_t = channel.clone();
    let root_t = root_ts.clone();
    let fx_t = fixtures.clone();
    let win_t = cx.open_window(gpui::size(px(720.), px(640.)), move |window, cx| {
        let pop = cx.new(|cx| {
            PopoutWindow::new(
                PopoutRequest {
                    kind: PopoutKind::Thread {
                        channel: ch_t,
                        thread_ts: root_t,
                        on_jump: Rc::new(|_, _, _, _| {}),
                    },
                    title: "Thread".into(),
                    fixtures: fx_t,
                    store: None,
                    team: None,
                    send: Arc::new(|_| {}),
                    later_sync: None,
                    display_id: None,
                },
                window,
                cx,
            )
        });
        *thread_in.borrow_mut() = Some(pop.clone());
        gpui_kit::component::Root::new(pop, window, cx)
    });
    let thread_pop = thread_slot.borrow_mut().take().expect("thread popout");
    let mut vcx_t = gpui_kit::VisualTestContext::from_window(win_t.into(), cx);
    vcx_t.update(|window, cx| {
        thread_pop.update(cx, |win, cx| {
            win.handle_message_action(
                channel.clone(),
                reply_msg.clone(),
                MessageAction::CopyLink,
                window,
                cx,
            );
        });
        let copy_link = cx
            .read_from_clipboard()
            .and_then(|item| item.text())
            .expect("CopyLink clipboard");
        assert!(
            copy_link.ends_with(&expected_suffix),
            "PopoutKind::Thread CopyLink on reply must keep ?thread_ts=&cid=; got {copy_link}"
        );

        thread_pop.update(cx, |win, cx| {
            win.handle_message_action(
                channel.clone(),
                reply_msg.clone(),
                MessageAction::Forward,
                window,
                cx,
            );
        });
        let fwd_link = cx
            .read_from_clipboard()
            .and_then(|item| item.text())
            .expect("Forward clipboard");
        assert!(
            fwd_link.ends_with(&expected_suffix),
            "PopoutKind::Thread Forward on reply must keep ?thread_ts=&cid=; got {fwd_link}"
        );

        // Root message itself has ts == thread_ts and must not get a redundant ?thread_ts query.
        thread_pop.update(cx, |win, cx| {
            win.handle_message_action(
                channel.clone(),
                root_msg.clone(),
                MessageAction::CopyLink,
                window,
                cx,
            );
        });
        let root_link = cx
            .read_from_clipboard()
            .and_then(|item| item.text())
            .expect("Root CopyLink clipboard");
        assert!(
            !root_link.contains("?thread_ts="),
            "Thread root CopyLink must not append ?thread_ts=; got {root_link}"
        );
    });
    drop(vcx_t);

    // 2. PopoutKind::Huddle thread reply
    let state = cx.update(|cx| {
        HuddleState::new(
            fixtures.clone(),
            HuddleSessionSnapshot {
                phase: HuddlePhase::Connected,
                channel: channel.clone(),
                thread_root_ts: Some(root_ts.clone()),
                ..Default::default()
            },
            vec![fixtures.self_user.clone()],
            cx,
        )
    });
    let huddle_slot: Rc<RefCell<Option<Entity<PopoutWindow>>>> = Rc::new(RefCell::new(None));
    let huddle_in = huddle_slot.clone();
    let state_weak = state.downgrade();
    let fx_h = fixtures.clone();
    let win_h = cx.open_window(gpui::size(px(900.), px(620.)), move |window, cx| {
        let pop = cx.new(|cx| {
            PopoutWindow::new(
                PopoutRequest {
                    kind: PopoutKind::Huddle {
                        source: state_weak,
                        on_jump: Rc::new(|_, _, _, _| {}),
                        on_open_canvas: Rc::new(|_, _| {}),
                    },
                    title: "Huddle".into(),
                    fixtures: fx_h,
                    store: None,
                    team: None,
                    send: Arc::new(|_| {}),
                    later_sync: None,
                    display_id: None,
                },
                window,
                cx,
            )
        });
        *huddle_in.borrow_mut() = Some(pop.clone());
        gpui_kit::component::Root::new(pop, window, cx)
    });
    let huddle_pop = huddle_slot.borrow_mut().take().expect("huddle popout");
    let mut vcx_h = gpui_kit::VisualTestContext::from_window(win_h.into(), cx);
    vcx_h.update(|window, cx| {
        huddle_pop.update(cx, |win, cx| {
            win.handle_message_action(
                channel.clone(),
                reply_msg.clone(),
                MessageAction::CopyLink,
                window,
                cx,
            );
        });
        let huddle_copy = cx
            .read_from_clipboard()
            .and_then(|item| item.text())
            .expect("Huddle CopyLink clipboard");
        assert!(
            huddle_copy.ends_with(&expected_suffix),
            "PopoutKind::Huddle CopyLink on reply must keep ?thread_ts=&cid=; got {huddle_copy}"
        );

        huddle_pop.update(cx, |win, cx| {
            win.handle_message_action(
                channel.clone(),
                reply_msg,
                MessageAction::Forward,
                window,
                cx,
            );
        });
        let huddle_fwd = cx
            .read_from_clipboard()
            .and_then(|item| item.text())
            .expect("Huddle Forward clipboard");
        assert!(
            huddle_fwd.ends_with(&expected_suffix),
            "PopoutKind::Huddle Forward on reply must keep ?thread_ts=&cid=; got {huddle_fwd}"
        );
    });
}

#[gpui::test]
fn popout_focus_handle_dispatches_close_window_escape_and_huddle_mute_without_composer(
    cx: &mut TestAppContext,
) {
    use std::cell::RefCell;

    use crate::huddle_state::HuddleStateEvent;
    use slackless_core::huddle::{HuddlePhase, HuddleSessionSnapshot};

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });

    let fixtures = Arc::new(crate::fixtures::load());
    let feed = cx.update(|cx| ActivityFeed::new(fixtures.clone(), cx));

    // 1. PopoutKind::Activity (no composer): focuses its own FocusHandle and handles CloseWindow.
    let act_slot: Rc<RefCell<Option<Entity<PopoutWindow>>>> = Rc::new(RefCell::new(None));
    let act_in = act_slot.clone();
    let feed_weak = feed.downgrade();
    let fx_a = fixtures.clone();
    let act_win = cx.open_window(gpui::size(px(720.), px(640.)), move |window, cx| {
        let pop = cx.new(|cx| {
            PopoutWindow::new(
                PopoutRequest {
                    kind: PopoutKind::Activity {
                        source: feed_weak,
                        on_jump: Rc::new(|_, _, _, _| {}),
                    },
                    title: "Activity".into(),
                    fixtures: fx_a,
                    store: None,
                    team: None,
                    send: Arc::new(|_| {}),
                    later_sync: None,
                    display_id: None,
                },
                window,
                cx,
            )
        });
        *act_in.borrow_mut() = Some(pop.clone());
        gpui_kit::component::Root::new(pop, window, cx)
    });
    let act_pop = act_slot.borrow_mut().take().expect("activity popout");
    let act_handle: gpui::AnyWindowHandle = act_win.into();
    let mut vcx_a = gpui_kit::VisualTestContext::from_window(act_handle, cx);
    vcx_a.update(|window, cx| {
        assert!(act_pop.read(cx).composer.is_none());
        assert_eq!(
            window.focused(cx),
            Some(act_pop.read(cx).focus_handle(cx)),
            "Activity popout must focus its root FocusHandle on open"
        );
        let _ = window.draw(cx);
    });
    vcx_a.dispatch_action(crate::menu_bar::CloseWindow);
    vcx_a.run_until_parked();
    drop(vcx_a);
    assert!(
        !cx.update(|cx| cx.windows()).contains(&act_handle),
        "CloseWindow dispatched via Activity popout FocusHandle must close the window"
    );

    // 2. PopoutKind::Huddle with Thread drawer closed (no mounted composer):
    //    Escape dismisses popover, ToggleHuddleMute fires, and CloseWindow closes the window.
    let channel = fixtures.channels[0].id.clone();
    let state = cx.update(|cx| {
        HuddleState::new(
            fixtures.clone(),
            HuddleSessionSnapshot {
                phase: HuddlePhase::Connected,
                channel: channel.clone(),
                ..Default::default()
            },
            vec![fixtures.self_user.clone()],
            cx,
        )
    });
    let mute_toggles = Arc::new(Mutex::new(0usize));
    let mute_cb = mute_toggles.clone();
    let _mute_sub = cx.update(|cx| {
        cx.subscribe(&state, move |_, ev: &HuddleStateEvent, _| {
            if matches!(ev, HuddleStateEvent::ToggleMute) {
                *mute_cb.lock().unwrap() += 1;
            }
        })
    });

    let huddle_slot: Rc<RefCell<Option<Entity<PopoutWindow>>>> = Rc::new(RefCell::new(None));
    let huddle_in = huddle_slot.clone();
    let state_weak = state.downgrade();
    let fx_h = fixtures.clone();
    let huddle_win = cx.open_window(gpui::size(px(900.), px(620.)), move |window, cx| {
        let pop = cx.new(|cx| {
            PopoutWindow::new(
                PopoutRequest {
                    kind: PopoutKind::Huddle {
                        source: state_weak,
                        on_jump: Rc::new(|_, _, _, _| {}),
                        on_open_canvas: Rc::new(|_, _| {}),
                    },
                    title: "Huddle".into(),
                    fixtures: fx_h,
                    store: None,
                    team: None,
                    send: Arc::new(|_| {}),
                    later_sync: None,
                    display_id: None,
                },
                window,
                cx,
            )
        });
        *huddle_in.borrow_mut() = Some(pop.clone());
        gpui_kit::component::Root::new(pop, window, cx)
    });
    let huddle_pop = huddle_slot.borrow_mut().take().expect("huddle popout");
    let huddle_handle: gpui::AnyWindowHandle = huddle_win.into();
    let mut vcx_h = gpui_kit::VisualTestContext::from_window(huddle_handle, cx);
    vcx_h.update(|window, cx| {
        assert_eq!(
            window.focused(cx),
            Some(huddle_pop.read(cx).focus_handle(cx)),
            "Huddle popout must focus its root FocusHandle on open"
        );
        huddle_pop.update(cx, |win, cx| {
            assert!(win.huddle_drawer.is_none());
            win.huddle_popover = Some(HuddlePopover::More);
            cx.notify();
        });
        let _ = window.draw(cx);
    });
    vcx_h.simulate_keystrokes("escape");
    vcx_h.run_until_parked();
    vcx_h.update(|window, cx| {
        assert!(
            huddle_pop.read(cx).huddle_popover.is_none(),
            "Escape dispatched through Huddle FocusHandle must dismiss popover even with drawer closed"
        );
        let _ = window.draw(cx);
    });
    vcx_h.dispatch_action(crate::app::ToggleHuddleMute);
    vcx_h.run_until_parked();
    assert_eq!(
        *mute_toggles.lock().unwrap(),
        1,
        "ToggleHuddleMute dispatched via Huddle FocusHandle must toggle mute"
    );
    vcx_h.dispatch_action(crate::menu_bar::CloseWindow);
    vcx_h.run_until_parked();
    drop(vcx_h);
    assert!(
        !cx.update(|cx| cx.windows()).contains(&huddle_handle),
        "CloseWindow dispatched via Huddle popout FocusHandle must close the window"
    );
}

#[gpui::test]
fn popout_restore_outgoing_draft_preserves_staged_gif_on_secret_and_broadcast_cancel(
    cx: &mut TestAppContext,
) {
    use std::cell::RefCell;

    use gpui_kit::component::WindowExt as _;
    use slackless_core::api::GifItem;

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
        crate::composer::set_outgoing_guard_prefs(true, true, cx);
    });

    let mut fx = crate::fixtures::load();
    let channel = fx.channels[0].id.clone();
    // Ensure @channel triggers the broadcast confirmation dialog (>= 6 members).
    fx.channels[0].num_members = Some(12);
    let fixtures = Arc::new(fx);

    let pop_slot: Rc<RefCell<Option<Entity<PopoutWindow>>>> = Rc::new(RefCell::new(None));
    let pop_in = pop_slot.clone();
    let ch_in = channel.clone();
    let fx_in = fixtures.clone();
    let win = cx.open_window(gpui::size(px(800.), px(640.)), move |window, cx| {
        let pop = cx.new(|cx| {
            PopoutWindow::new(
                PopoutRequest {
                    kind: PopoutKind::Conversation {
                        channel: ch_in,
                        on_jump: Rc::new(|_, _, _, _| {}),
                    },
                    title: "# general".into(),
                    fixtures: fx_in,
                    store: None,
                    team: None,
                    send: Arc::new(|_| {}),
                    later_sync: None,
                    display_id: None,
                },
                window,
                cx,
            )
        });
        *pop_in.borrow_mut() = Some(pop.clone());
        gpui_kit::component::Root::new(pop, window, cx)
    });
    let pop = pop_slot.borrow_mut().take().expect("popout");
    let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);

    let gif = GifItem {
        id: "gif-restore-1".into(),
        title: "Celebration".into(),
        still_url: "https://media.giphy.com/media/restore/200_s.gif".into(),
        preview_url: "https://media.giphy.com/media/restore/200.gif".into(),
        url: "https://giphy.com/gifs/restore".into(),
    };

    // 1. Secret warning dialog cancel preserves both draft text and staged GIF.
    let secret_text = "token ghp_1234567890abcdef1234567890abcdef1234";
    vcx.update(|_, cx| {
        let comp = pop.read(cx).composer.clone().expect("composer");
        comp.update(cx, |_, cx| {
            cx.emit(ComposerEvent::OpenGifPicker(point(px(180.), px(200.))));
        });
    });
    vcx.run_until_parked();
    vcx.update(|_, cx| {
        let picker = pop.read(cx).emoji_picker.clone().expect("emoji_picker");
        let g = gif.clone();
        picker.update(cx, |_, cx| cx.emit(EmojiPickerEvent::PickGif(g)));
    });
    vcx.run_until_parked();
    vcx.update(|_, cx| {
        let comp = pop.read(cx).composer.clone().expect("composer");
        assert_eq!(comp.read(cx).pending_gif.as_ref(), Some(&gif));
        let mut payload = crate::composer::content_of(secret_text, &fixtures);
        payload.attachments.push(gif.to_attachment());
        comp.update(cx, |c, cx| c.load_draft("", cx));
        comp.update(cx, |_, cx| cx.emit(ComposerEvent::Submit(payload)));
    });
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(
            window.has_active_dialog(cx),
            "secret payload must open secret confirmation dialog"
        );
    });
    vcx.simulate_keystrokes("escape");
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(!window.has_active_dialog(cx));
        let comp = pop.read(cx).composer.as_ref().expect("composer");
        assert_eq!(comp.read(cx).text(), secret_text);
        assert_eq!(
            comp.read(cx).pending_gif.as_ref(),
            Some(&gif),
            "canceling secret dialog in popout must restore the staged GIF"
        );
    });

    // 2. @channel broadcast confirmation dialog cancel also preserves staged GIF.
    let broadcast_text = "<!channel> heads up";
    vcx.update(|_, cx| {
        let comp = pop.read(cx).composer.clone().expect("composer");
        let mut payload = crate::composer::content_of(broadcast_text, &fixtures);
        payload.attachments.push(gif.to_attachment());
        comp.update(cx, |c, cx| c.load_draft("", cx));
        comp.update(cx, |_, cx| cx.emit(ComposerEvent::Submit(payload)));
    });
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(
            window.has_active_dialog(cx),
            "@channel payload in 12-member channel must open broadcast confirmation dialog"
        );
    });
    let b_cancel = vcx
        .debug_bounds("broadcast-cancel")
        .expect("broadcast-cancel button must render")
        .center();
    vcx.simulate_click(b_cancel, gpui::Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(!window.has_active_dialog(cx));
        let comp = pop.read(cx).composer.as_ref().expect("composer");
        assert!(
            comp.read(cx).text().contains("<!channel>"),
            "canceling broadcast dialog must restore @channel draft; got {:?}",
            comp.read(cx).text()
        );
        assert_eq!(
            comp.read(cx).pending_gif.as_ref(),
            Some(&gif),
            "canceling broadcast dialog in popout must restore the staged GIF"
        );
    });
}

#[gpui::test]
fn popout_thread_also_send_checkbox_broadcasts_reply_and_resets(cx: &mut TestAppContext) {
    use slackless_core::api::MessageContent;
    use std::cell::RefCell;

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });

    let fixtures = Arc::new(crate::fixtures::load());
    let channel = ChannelId::from("C0GENERAL");
    let root_ts = Ts::from("1700010000.000100");
    let sent: Arc<Mutex<Vec<Command>>> = Arc::new(Mutex::new(Vec::new()));
    let sent_cb = sent.clone();
    let slot: Rc<RefCell<Option<Entity<PopoutWindow>>>> = Rc::new(RefCell::new(None));
    let slot_in = slot.clone();
    let ch_in = channel.clone();
    let root_in = root_ts.clone();
    let fx_in = fixtures.clone();
    let win = cx.open_window(gpui::size(px(760.), px(640.)), move |window, cx| {
        let pop = cx.new(|cx| {
            PopoutWindow::new(
                PopoutRequest {
                    kind: PopoutKind::Thread {
                        channel: ch_in,
                        thread_ts: root_in,
                        on_jump: Rc::new(|_, _, _, _| {}),
                    },
                    title: "Thread in #general".into(),
                    fixtures: fx_in,
                    store: None,
                    team: None,
                    send: Arc::new(move |cmd| sent_cb.lock().expect("lock").push(cmd)),
                    later_sync: None,
                    display_id: None,
                },
                window,
                cx,
            )
        });
        *slot_in.borrow_mut() = Some(pop.clone());
        gpui_kit::component::Root::new(pop, window, cx)
    });
    let pop = slot.borrow_mut().take().expect("thread popout");
    let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);

    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    let also_send_pt = vcx
        .debug_bounds("also-send")
        .expect("Thread popout must render Also send to #channel checkbox")
        .center();
    vcx.simulate_click(also_send_pt, gpui::Modifiers::default());
    vcx.run_until_parked();

    vcx.update(|_, cx| {
        let comp = pop.read(cx).composer.clone().expect("thread composer");
        comp.update(cx, |_, cx| {
            cx.emit(ComposerEvent::Submit(MessageContent::plain(
                "Broadcast reply",
            )));
        });
    });
    vcx.run_until_parked();

    vcx.update(|_, cx| {
        let comp = pop.read(cx).composer.clone().expect("thread composer");
        comp.update(cx, |_, cx| {
            cx.emit(ComposerEvent::Submit(MessageContent::plain(
                "Thread-only reply",
            )));
        });
    });
    vcx.run_until_parked();

    let recorded: Vec<(ChannelId, Option<Ts>, String, bool)> = sent
        .lock()
        .expect("lock")
        .iter()
        .filter_map(|c| match c {
            Command::Messaging(MessagingCommand::SendMessage {
                channel,
                content,
                thread_ts,
                broadcast,
            }) => Some((
                channel.clone(),
                thread_ts.clone(),
                content.text.clone(),
                *broadcast,
            )),
            _ => None,
        })
        .collect();
    assert_eq!(recorded.len(), 2);
    assert_eq!(
        recorded[0],
        (
            channel.clone(),
            Some(root_ts.clone()),
            "Broadcast reply".into(),
            true
        )
    );
    assert_eq!(
        recorded[1],
        (channel, Some(root_ts), "Thread-only reply".into(), false)
    );
}

#[gpui::test]
fn popout_inline_edit_and_huddle_topic_edit_save_on_enter_respecting_enter_sends(
    cx: &mut TestAppContext,
) {
    use gpui_kit::component::input::InputEvent;
    use slackless_core::HuddleCommand;
    use slackless_core::huddle::{HuddlePhase, HuddleSessionSnapshot};
    use std::cell::RefCell;

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
        crate::preferences::set_enter_sends_pref(true, cx);
    });

    let mut fx = crate::fixtures::load();
    let ch = fx.channels[0].id.clone();
    let me = fx.self_user.clone();
    let own_ts = Ts::from("1700099001.000100");
    let own_msg = Message {
        ts: own_ts.clone(),
        user: Some(me.clone()),
        text: "Original text".into(),
        ..Default::default()
    };
    fx.messages.insert(ch.clone(), vec![own_msg.clone()]);
    let fixtures = Arc::new(fx);

    let sent: Arc<Mutex<Vec<Command>>> = Arc::new(Mutex::new(Vec::new()));
    let sent_cb = sent.clone();
    let slot: Rc<RefCell<Option<Entity<PopoutWindow>>>> = Rc::new(RefCell::new(None));
    let slot_in = slot.clone();
    let ch_in = ch.clone();
    let fx_in = fixtures.clone();
    let win = cx.open_window(gpui::size(px(800.), px(640.)), move |window, cx| {
        let pop = cx.new(|cx| {
            PopoutWindow::new(
                PopoutRequest {
                    kind: PopoutKind::Conversation {
                        channel: ch_in,
                        on_jump: Rc::new(|_, _, _, _| {}),
                    },
                    title: "# general".into(),
                    fixtures: fx_in,
                    store: None,
                    team: None,
                    send: Arc::new(move |cmd| sent_cb.lock().expect("lock").push(cmd)),
                    later_sync: None,
                    display_id: None,
                },
                window,
                cx,
            )
        });
        *slot_in.borrow_mut() = Some(pop.clone());
        gpui_kit::component::Root::new(pop, window, cx)
    });
    let pop = slot.borrow_mut().take().expect("conv popout");
    let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);

    // 1. enter_sends == true: Shift+Enter keeps editing open; plain Enter saves immediately.
    vcx.update(|window, cx| {
        pop.update(cx, |w, cx| {
            w.start_edit(ch.clone(), &own_msg, window, cx);
            if let Some((_, _, input, _)) = &w.editing {
                input.update(cx, |st, cx| st.set_value("Saved on Enter", window, cx));
            }
        });
        let _ = window.draw(cx);
    });
    vcx.simulate_keystrokes("shift-enter");
    vcx.run_until_parked();
    assert!(
        vcx.read(|cx| pop.read(cx).editing.is_some()),
        "Shift+Enter must not submit inline message edit"
    );
    vcx.update(|window, cx| {
        let inp = pop
            .read(cx)
            .editing
            .as_ref()
            .map(|(_, _, inp, _)| inp.clone())
            .expect("edit input");
        inp.update(cx, |st, cx| st.set_value("Saved on Enter", window, cx));
        let _ = window.draw(cx);
    });
    vcx.simulate_keystrokes("enter");
    vcx.run_until_parked();
    assert!(
        vcx.read(|cx| pop.read(cx).editing.is_none()),
        "Enter must save inline message edit when enter_sends is true"
    );
    assert!(
        sent.lock().expect("lock").iter().any(|c| matches!(
            c,
            Command::Messaging(MessagingCommand::EditMessage { ts, content, .. })
                if ts == &own_ts && content.text == "Saved on Enter"
        )),
        "Enter must emit EditMessage with updated text"
    );

    // 2. enter_sends == false: plain Enter does NOT save; Cmd/Ctrl+Enter (secondary) saves.
    sent.lock().expect("lock").clear();
    vcx.update(|window, cx| {
        crate::preferences::set_enter_sends_pref(false, cx);
        pop.update(cx, |w, cx| {
            let msg = w.messages[0].clone();
            w.start_edit(ch.clone(), &msg, window, cx);
            if let Some((_, _, input, _)) = &w.editing {
                input.update(cx, |st, cx| st.set_value("Saved on Secondary", window, cx));
            }
        });
        let _ = window.draw(cx);
    });
    vcx.simulate_keystrokes("enter");
    vcx.run_until_parked();
    assert!(
        vcx.read(|cx| pop.read(cx).editing.is_some()),
        "plain Enter must not save inline edit when enter_sends is false"
    );
    vcx.update(|window, cx| {
        let inp = pop
            .read(cx)
            .editing
            .as_ref()
            .map(|(_, _, inp, _)| inp.clone())
            .expect("edit input");
        inp.update(cx, |st, cx| {
            st.set_value("Saved on Secondary", window, cx);
            cx.emit(InputEvent::PressEnter {
                secondary: true,
                shift: false,
            });
        });
    });
    vcx.run_until_parked();
    assert!(
        vcx.read(|cx| pop.read(cx).editing.is_none()),
        "secondary Enter must save inline edit when enter_sends is false"
    );
    assert!(
        sent.lock().expect("lock").iter().any(|c| matches!(
            c,
            Command::Messaging(MessagingCommand::EditMessage { ts, content, .. })
                if ts == &own_ts && content.text == "Saved on Secondary"
        )),
        "secondary Enter must emit EditMessage"
    );
    vcx.update(|_, cx| crate::preferences::set_enter_sends_pref(true, cx));

    // 3. Huddle topic edit saves on Enter and emits HuddleCommand::SetTopic.
    let huddle_sent: Arc<Mutex<Vec<Command>>> = Arc::new(Mutex::new(Vec::new()));
    let huddle_sent_cb = huddle_sent.clone();
    let snap = HuddleSessionSnapshot {
        phase: HuddlePhase::Connected,
        channel: ch,
        ..Default::default()
    };
    let dock = vcx.update(|_, cx| {
        crate::huddle_state::HuddleState::new(fixtures.clone(), snap, vec![me], cx)
    });
    let dock_weak = dock.downgrade();
    let h_slot: Rc<RefCell<Option<Entity<PopoutWindow>>>> = Rc::new(RefCell::new(None));
    let h_in = h_slot.clone();
    let h_win = cx.open_window(gpui::size(px(960.), px(700.)), move |window, cx| {
        let pop_h = cx.new(|cx| {
            PopoutWindow::new(
                PopoutRequest {
                    kind: PopoutKind::Huddle {
                        source: dock_weak,
                        on_jump: Rc::new(|_, _, _, _| {}),
                        on_open_canvas: Rc::new(|_, _| {}),
                    },
                    title: "Huddle".into(),
                    fixtures,
                    store: None,
                    team: None,
                    send: Arc::new(move |cmd| huddle_sent_cb.lock().expect("lock").push(cmd)),
                    later_sync: None,
                    display_id: None,
                },
                window,
                cx,
            )
        });
        *h_in.borrow_mut() = Some(pop_h.clone());
        gpui_kit::component::Root::new(pop_h, window, cx)
    });
    let pop_h = h_slot.borrow_mut().take().expect("huddle popout");
    let mut vcx_h = gpui_kit::VisualTestContext::from_window(h_win.into(), cx);
    vcx_h.update(|window, cx| {
        let _ = window.draw(cx);
    });
    let topic_edit_pt = vcx_h
        .debug_bounds("popout-huddle-topic-edit")
        .expect("topic edit button")
        .center();
    vcx_h.simulate_click(topic_edit_pt, gpui::Modifiers::default());
    vcx_h.run_until_parked();
    vcx_h.update(|window, cx| {
        let inp = pop_h
            .read(cx)
            .huddle_topic_editing
            .as_ref()
            .map(|(inp, _)| inp.clone())
            .expect("huddle topic input");
        inp.update(cx, |st, cx| st.set_value("Architecture review", window, cx));
        let _ = window.draw(cx);
    });
    vcx_h.simulate_keystrokes("enter");
    vcx_h.run_until_parked();
    assert!(
        vcx_h.read(|cx| pop_h.read(cx).huddle_topic_editing.is_none()),
        "Enter must save and close huddle topic editor"
    );
    assert!(
        huddle_sent.lock().expect("lock").iter().any(
            |c| matches!(c, Command::Huddle(HuddleCommand::SetTopic(t)) if t == "Architecture review")
        ),
        "Enter on huddle topic must emit HuddleCommand::SetTopic"
    );
    drop(dock);
}

#[gpui::test]
fn popout_picker_backdrop_click_and_escape_release_gifs_and_restore_focus(cx: &mut TestAppContext) {
    use ::gpui::Focusable as _;
    use slackless_core::CollabCommand;
    use slackless_core::api::GifItem;
    use std::cell::RefCell;

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });

    let mut fx = crate::fixtures::load();
    fx.sample = false;
    let channel = fx.channels[0].id.clone();
    let fixtures = Arc::new(fx);

    let gif_searches = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let gif_searches_cb = gif_searches.clone();
    let slot: Rc<RefCell<Option<Entity<PopoutWindow>>>> = Rc::new(RefCell::new(None));
    let slot_in = slot.clone();
    let ch_in = channel.clone();
    let fx_in = fixtures.clone();
    let win = cx.open_window(gpui::size(px(800.), px(640.)), move |window, cx| {
        let pop = cx.new(|cx| {
            PopoutWindow::new(
                PopoutRequest {
                    kind: PopoutKind::Conversation {
                        channel: ch_in,
                        on_jump: Rc::new(|_, _, _, _| {}),
                    },
                    title: "# general".into(),
                    fixtures: fx_in,
                    store: None,
                    team: None,
                    send: Arc::new(move |cmd| {
                        if matches!(cmd, Command::Collab(CollabCommand::SearchGifs { .. })) {
                            gif_searches_cb.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        }
                    }),
                    later_sync: None,
                    display_id: None,
                },
                window,
                cx,
            )
        });
        *slot_in.borrow_mut() = Some(pop.clone());
        gpui_kit::component::Root::new(pop, window, cx)
    });
    let pop = slot.borrow_mut().take().expect("popout");
    let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);

    let gif = GifItem {
        id: "gif-leak-check".into(),
        title: "Party".into(),
        still_url: "https://media.giphy.com/media/party/200_s.gif".into(),
        preview_url: "https://media.giphy.com/media/party/200.gif".into(),
        url: "https://giphy.com/gifs/party".into(),
    };

    // 1. Open GIF picker -> loads GIFs -> click outside on backdrop -> must release_gifs + refocus.
    vcx.update(|window, cx| {
        pop.update(cx, |w, cx| {
            w.open_picker_tab(
                PopoutPickerTarget::Composer,
                point(px(620.), px(520.)),
                PickerTab::Gifs,
                window,
                cx,
            );
        });
        notify_gif_results(String::new(), vec![gif.clone()], cx);
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
    assert_eq!(gif_searches.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert!(vcx.debug_bounds("popout-picker-backdrop").is_some());

    // Click top-left corner of the backdrop (far from the bottom-right anchored picker overlay).
    vcx.simulate_click(point(px(20.), px(60.)), gpui::Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        assert!(
            pop.read(cx).picker.is_none(),
            "backdrop click must close popout picker"
        );
        assert_eq!(
            window.focused(cx),
            Some(pop.read(cx).focus_handle(cx)),
            "backdrop click must return focus to PopoutWindow"
        );
    });

    // Reopening GIFs tab only re-emits SearchGifs if release_gifs cleared gif_loaded_query/gif_results.
    vcx.update(|window, cx| {
        pop.update(cx, |w, cx| {
            w.open_picker_tab(
                PopoutPickerTarget::Composer,
                point(px(620.), px(520.)),
                PickerTab::Gifs,
                window,
                cx,
            );
        });
        notify_gif_results(String::new(), vec![gif], cx);
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
    assert_eq!(
        gif_searches.load(std::sync::atomic::Ordering::SeqCst),
        2,
        "clicking outside popout GIF picker must call release_gifs"
    );

    // 2. Escape uses the same close_picker helper and releases GIFs too.
    vcx.simulate_keystrokes("escape");
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        assert!(pop.read(cx).picker.is_none());
        pop.update(cx, |w, cx| {
            w.open_picker_tab(
                PopoutPickerTarget::Composer,
                point(px(620.), px(520.)),
                PickerTab::Gifs,
                window,
                cx,
            );
        });
    });
    vcx.run_until_parked();
    assert_eq!(
        gif_searches.load(std::sync::atomic::Ordering::SeqCst),
        3,
        "Escape must also call release_gifs via close_picker"
    );
}

#[gpui::test]
fn huddle_popout_open_image_viewer_works_in_fixture_mode(cx: &mut TestAppContext) {
    use slackless_core::huddle::{HuddlePhase, HuddleSessionSnapshot};
    use slackless_core::types::{File, FileId, MessageSubtype};
    use std::cell::RefCell;

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });

    let mut fx = crate::fixtures::load();
    let ch = fx.channels[0].id.clone();
    let me = fx.self_user.clone();
    let root_ts = Ts::from("1795600000.000100");
    let reply_ts = Ts::from("1795600001.000200");
    let mut img_reply = Message {
        ts: reply_ts,
        thread_ts: Some(root_ts.clone()),
        user: Some(me.clone()),
        text: "whiteboard snap".into(),
        ..Default::default()
    };
    img_reply.files.push(File {
        id: FileId::from("F0HUDDLE_IMG"),
        name: Some("whiteboard.png".into()),
        mimetype: Some("image/png".into()),
        url_private: Some("https://files.slack.com/pri/whiteboard.png".into()),
        ..Default::default()
    });
    fx.threads.insert(
        (ch.clone(), root_ts.clone()),
        vec![
            Message {
                ts: root_ts.clone(),
                subtype: Some(MessageSubtype::HuddleThread),
                text: "A huddle started".into(),
                ..Default::default()
            },
            img_reply.clone(),
        ],
    );
    let fixtures = Arc::new(fx);

    let snap = HuddleSessionSnapshot {
        phase: HuddlePhase::Connected,
        channel: ch.clone(),
        thread_root_ts: Some(root_ts),
        ..Default::default()
    };
    let dock =
        cx.update(|cx| crate::huddle_state::HuddleState::new(fixtures.clone(), snap, vec![me], cx));
    let dock_weak = dock.downgrade();
    let slot: Rc<RefCell<Option<Entity<PopoutWindow>>>> = Rc::new(RefCell::new(None));
    let slot_in = slot.clone();
    let win = cx.open_window(gpui::size(px(960.), px(700.)), move |window, cx| {
        let pop = cx.new(|cx| {
            PopoutWindow::new(
                PopoutRequest {
                    kind: PopoutKind::Huddle {
                        source: dock_weak,
                        on_jump: Rc::new(|_, _, _, _| {}),
                        on_open_canvas: Rc::new(|_, _| {}),
                    },
                    title: "Huddle".into(),
                    fixtures,
                    store: None,
                    team: None,
                    send: Arc::new(|_| {}),
                    later_sync: None,
                    display_id: None,
                },
                window,
                cx,
            )
        });
        *slot_in.borrow_mut() = Some(pop.clone());
        gpui_kit::component::Root::new(pop, window, cx)
    });
    let pop = slot.borrow_mut().take().expect("huddle popout");
    let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);

    vcx.update(|window, cx| {
        pop.update(cx, |w, cx| {
            w.handle_message_action(
                ch.clone(),
                img_reply.clone(),
                MessageAction::OpenImage(crate::image_viewer::ImageOrigin::File(0)),
                window,
                cx,
            );
        });
        let _ = window.draw(cx);
        assert!(
            pop.read(cx).image_viewer.is_some(),
            "open_image_viewer must open ImageViewer for fixture huddle thread messages"
        );
    });
    drop(dock);
}

#[gpui::test]
fn popout_conversation_and_thread_respect_show_deleted_messages_preference(
    cx: &mut TestAppContext,
) {
    use crate::preferences::{Settings, set_display_prefs};
    use std::cell::RefCell;

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
        set_display_prefs(&Settings::default(), cx);
    });

    let fixtures = Arc::new(crate::fixtures::load());
    let team = TeamId::from("T1");
    let ch = ChannelId::from("C0GENERAL");
    let me = fixtures.self_user.clone();
    let keep_ts = Ts::from("1700050001.000100");
    let del_ts = Ts::from("1700050002.000100");
    let thread_root_ts = Ts::from("1700050010.000100");
    let thread_del_ts = Ts::from("1700050011.000100");

    let store: SharedStore = Arc::new(Mutex::new(
        slackless_core::store::Store::open_in_memory().expect("in-memory store"),
    ));
    {
        let mut s = store.lock().expect("lock store");
        s.upsert_message(
            &team,
            &ch,
            &Message {
                ts: keep_ts.clone(),
                user: Some(me.clone()),
                text: "Kept message".into(),
                ..Default::default()
            },
        )
        .expect("upsert kept");
        s.upsert_message(
            &team,
            &ch,
            &Message {
                ts: del_ts.clone(),
                user: Some(me.clone()),
                text: "Deleted channel message".into(),
                ..Default::default()
            },
        )
        .expect("upsert deleted");
        s.record_deletion(&team, &ch, &del_ts, None, None)
            .expect("delete channel msg");

        s.upsert_message(
            &team,
            &ch,
            &Message {
                ts: thread_root_ts.clone(),
                user: Some(me.clone()),
                text: "Thread root".into(),
                reply_count: Some(1),
                ..Default::default()
            },
        )
        .expect("upsert thread root");
        s.upsert_message(
            &team,
            &ch,
            &Message {
                ts: thread_del_ts.clone(),
                thread_ts: Some(thread_root_ts.clone()),
                user: Some(me),
                text: "Deleted thread reply".into(),
                ..Default::default()
            },
        )
        .expect("upsert thread reply");
        s.record_deletion(&team, &ch, &thread_del_ts, None, None)
            .expect("delete thread reply");
    }

    // 1. Conversation popout hides deleted rows when show_deleted_messages == false,
    //    and shows them styled as deleted ghosts when toggled true.
    let conv_slot: Rc<RefCell<Option<Entity<PopoutWindow>>>> = Rc::new(RefCell::new(None));
    let conv_in = conv_slot.clone();
    let ch_in = ch.clone();
    let fx_in = fixtures.clone();
    let store_in = store.clone();
    let team_in = team.clone();
    let conv_win = cx.open_window(gpui::size(px(800.), px(640.)), move |window, cx| {
        let pop = cx.new(|cx| {
            PopoutWindow::new(
                PopoutRequest {
                    kind: PopoutKind::Conversation {
                        channel: ch_in,
                        on_jump: Rc::new(|_, _, _, _| {}),
                    },
                    title: "# general".into(),
                    fixtures: fx_in,
                    store: Some(store_in),
                    team: Some(team_in),
                    send: Arc::new(|_| {}),
                    later_sync: None,
                    display_id: None,
                },
                window,
                cx,
            )
        });
        *conv_in.borrow_mut() = Some(pop.clone());
        gpui_kit::component::Root::new(pop, window, cx)
    });
    let conv_pop = conv_slot.borrow_mut().take().expect("conv popout");
    let mut vcx = gpui_kit::VisualTestContext::from_window(conv_win.into(), cx);
    vcx.run_until_parked();

    let del_selector = "popout-deleted-1700050002.000100";
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        let msgs = &conv_pop.read(cx).messages;
        assert!(
            !msgs.iter().any(|m| m.ts == del_ts),
            "deleted message must be hidden when show_deleted_messages is false"
        );
    });
    assert!(vcx.debug_bounds(del_selector).is_none());

    vcx.update(|_, cx| {
        set_display_prefs(
            &Settings {
                show_deleted_messages: true,
                ..Default::default()
            },
            cx,
        );
    });
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        let msgs = &conv_pop.read(cx).messages;
        let ghost = msgs
            .iter()
            .find(|m| m.ts == del_ts)
            .expect("deleted message must be loaded when show_deleted_messages is true");
        assert!(crate::messages::is_deleted_ghost(ghost));
    });
    assert!(
        vcx.debug_bounds(del_selector).is_some(),
        "deleted ghost message must render in Conversation popout when show_deleted_messages is true"
    );

    // 2. Thread popout respects show_deleted_messages too.
    let th_slot: Rc<RefCell<Option<Entity<PopoutWindow>>>> = Rc::new(RefCell::new(None));
    let th_in = th_slot.clone();
    let ch_t = ch.clone();
    let root_t = thread_root_ts.clone();
    let th_win = cx.open_window(gpui::size(px(800.), px(640.)), move |window, cx| {
        let pop = cx.new(|cx| {
            PopoutWindow::new(
                PopoutRequest {
                    kind: PopoutKind::Thread {
                        channel: ch_t,
                        thread_ts: root_t,
                        on_jump: Rc::new(|_, _, _, _| {}),
                    },
                    title: "Thread".into(),
                    fixtures,
                    store: Some(store),
                    team: Some(team),
                    send: Arc::new(|_| {}),
                    later_sync: None,
                    display_id: None,
                },
                window,
                cx,
            )
        });
        *th_in.borrow_mut() = Some(pop.clone());
        gpui_kit::component::Root::new(pop, window, cx)
    });
    let th_pop = th_slot.borrow_mut().take().expect("thread popout");
    let mut vcx_t = gpui_kit::VisualTestContext::from_window(th_win.into(), cx);
    vcx_t.run_until_parked();

    let th_del_selector = "popout-deleted-1700050011.000100";
    vcx_t.update(|window, cx| {
        let _ = window.draw(cx);
        let ghost = th_pop
            .read(cx)
            .messages
            .iter()
            .find(|m| m.ts == thread_del_ts)
            .expect("deleted thread reply must appear when show_deleted_messages is true");
        assert!(crate::messages::is_deleted_ghost(ghost));
    });
    assert!(vcx_t.debug_bounds(th_del_selector).is_some());

    // Turning show_deleted_messages back off removes deleted rows from both popouts.
    vcx_t.update(|_, cx| {
        set_display_prefs(&Settings::default(), cx);
    });
    vcx_t.run_until_parked();
    vcx_t.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(
            !th_pop
                .read(cx)
                .messages
                .iter()
                .any(|m| m.ts == thread_del_ts),
            "deleted thread reply must disappear when show_deleted_messages is turned off"
        );
    });
    assert!(vcx_t.debug_bounds(th_del_selector).is_none());
}

#[gpui::test]
fn popout_composer_updates_enter_sends_when_pref_toggles_live(cx: &mut TestAppContext) {
    use std::cell::RefCell;

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
        crate::preferences::set_enter_sends_pref(true, cx);
    });
    let fixtures = Arc::new(crate::fixtures::load());
    let channel = ChannelId::from("C0GENERAL");
    let slot: Rc<RefCell<Option<Entity<PopoutWindow>>>> = Rc::new(RefCell::new(None));
    let slot_in = slot.clone();
    let win = cx.open_window(gpui::size(px(720.), px(640.)), move |window, cx| {
        let pop = cx.new(|cx| {
            PopoutWindow::new(
                PopoutRequest {
                    kind: PopoutKind::Conversation {
                        channel,
                        on_jump: Rc::new(|_, _, _, _| {}),
                    },
                    title: "# general".into(),
                    fixtures,
                    store: None,
                    team: None,
                    send: Arc::new(|_| {}),
                    later_sync: None,
                    display_id: None,
                },
                window,
                cx,
            )
        });
        *slot_in.borrow_mut() = Some(pop.clone());
        gpui_kit::component::Root::new(pop, window, cx)
    });
    let pop = slot.borrow_mut().take().expect("popout initialized");
    let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);
    vcx.run_until_parked();

    let composer = vcx.read(|cx| {
        pop.read(cx)
            .composer
            .clone()
            .expect("conversation popout has composer")
    });
    assert!(vcx.read(|cx| composer.read(cx).enter_sends_for_test()));

    vcx.update(|_, cx| {
        crate::preferences::set_enter_sends_pref(false, cx);
    });
    vcx.run_until_parked();
    assert!(
        !vcx.read(|cx| composer.read(cx).enter_sends_for_test()),
        "toggling EnterSendsPref off must update an already-open popout's composer"
    );

    vcx.update(|_, cx| {
        crate::preferences::set_enter_sends_pref(true, cx);
    });
    vcx.run_until_parked();
    assert!(
        vcx.read(|cx| composer.read(cx).enter_sends_for_test()),
        "toggling EnterSendsPref back on must update an already-open popout's composer"
    );
}

#[gpui::test]
fn huddle_thread_blocks_send_and_mark_unread_until_thread_root_ts_arrives(cx: &mut TestAppContext) {
    use std::cell::RefCell;

    use slackless_core::huddle::{HuddlePhase, HuddleSessionSnapshot};

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });

    let fixtures = Arc::new(crate::fixtures::load());
    let channel = ChannelId::from("C0GENERAL");
    let root_ts = Ts::from("1795600000.000100");
    let store: SharedStore = Arc::new(Mutex::new(
        slackless_core::store::Store::open_in_memory().expect("in-memory store"),
    ));
    let sent: Arc<Mutex<Vec<Command>>> = Arc::new(Mutex::new(Vec::new()));
    let sent_cb = sent.clone();
    let send: CommandForward = Arc::new(move |cmd| {
        sent_cb.lock().expect("lock").push(cmd);
    });

    let state = cx.update(|cx| {
        HuddleState::new(
            fixtures.clone(),
            HuddleSessionSnapshot {
                phase: HuddlePhase::Connected,
                channel: channel.clone(),
                thread_root_ts: None,
                ..Default::default()
            },
            vec![fixtures.self_user.clone()],
            cx,
        )
    });

    let slot: Rc<RefCell<Option<Entity<PopoutWindow>>>> = Rc::new(RefCell::new(None));
    let slot_in = slot.clone();
    let state_in = state.clone();
    let fixtures_in = fixtures.clone();
    let win = cx.open_window(gpui::size(px(900.), px(620.)), move |window, cx| {
        let pop = cx.new(|cx| {
            PopoutWindow::new(
                PopoutRequest {
                    kind: PopoutKind::Huddle {
                        source: state_in.downgrade(),
                        on_jump: Rc::new(|_, _, _, _| {}),
                        on_open_canvas: Rc::new(|_, _| {}),
                    },
                    title: "Huddle".into(),
                    fixtures: fixtures_in,
                    store: Some(store),
                    team: Some(TeamId::from("T1")),
                    send,
                    later_sync: None,
                    display_id: None,
                },
                window,
                cx,
            )
        });
        *slot_in.borrow_mut() = Some(pop.clone());
        gpui_kit::component::Root::new(pop, window, cx)
    });
    let popout = slot.borrow_mut().take().expect("huddle popout");
    let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);
    vcx.run_until_parked();

    let dummy_msg = Message {
        ts: Ts::from("1795600001.000100"),
        text: "Earlier reply".into(),
        ..Default::default()
    };

    // 1. With thread_root_ts == None: sending restores the draft, triggers refresh_huddle_thread_async,
    //    and MUST NOT emit SendMessage { thread_ts: None, .. }; MarkUnread MUST NOT emit MarkRead.
    let gen_before = vcx.read(|cx| popout.read(cx).reload_gen);
    vcx.update(|window, cx| {
        popout.update(cx, |win, cx| {
            win.huddle_drawer = Some(HuddleDrawer::Thread);
            let content = crate::composer::content_of("wait for root", &win.fixtures);
            win.send_content_guarded(content, Some(window), cx);
            win.handle_message_action(
                channel.clone(),
                dummy_msg.clone(),
                MessageAction::MarkUnread,
                window,
                cx,
            );
        });
    });
    vcx.run_until_parked();

    {
        let cmds = sent.lock().expect("lock");
        assert!(
            cmds.is_empty(),
            "neither SendMessage nor MarkRead may be emitted before thread_root_ts arrives: {cmds:?}"
        );
    }
    vcx.read(|cx| {
        let win = popout.read(cx);
        assert!(
            win.huddle_thread_local.is_empty(),
            "unsent message must not be pushed to huddle_thread_local"
        );
        assert!(
            win.reload_gen > gen_before,
            "deferred send must trigger refresh_huddle_thread_async"
        );
        let restored = win
            .composer
            .as_ref()
            .expect("huddle popout has composer")
            .read(cx)
            .text();
        assert_eq!(
            restored, "wait for root",
            "deferred huddle send must restore the draft in the composer"
        );
    });

    // 2. Once thread_root_ts arrives: sending posts to the thread and MarkUnread emits MarkThreadRead.
    vcx.update(|_, cx| {
        state.update(cx, |s, cx| {
            s.apply_room_meta(None, None, Some(root_ts.clone()), cx);
        });
    });
    vcx.run_until_parked();
    sent.lock().expect("lock").clear();

    vcx.update(|window, cx| {
        popout.update(cx, |win, cx| {
            let content = crate::composer::content_of("now threaded", &win.fixtures);
            win.send_content_guarded(content, Some(window), cx);
            win.handle_message_action(
                channel.clone(),
                dummy_msg.clone(),
                MessageAction::MarkUnread,
                window,
                cx,
            );
        });
    });
    vcx.run_until_parked();

    let cmds = sent.lock().expect("lock");
    assert!(
        cmds.iter().any(|c| matches!(
            c,
            Command::Messaging(MessagingCommand::SendMessage {
                channel: ch,
                thread_ts: Some(ts),
                content,
                ..
            }) if ch == &channel && ts == &root_ts && content.text == "now threaded"
        )),
        "sending with thread_root_ts must emit SendMessage with thread_ts: Some(root): {cmds:?}"
    );
    assert!(
        cmds.iter().any(|c| matches!(
            c,
            Command::Messaging(MessagingCommand::MarkThreadRead {
                channel: ch,
                thread_ts,
                ..
            }) if ch == &channel && thread_ts == &root_ts
        )),
        "MarkUnread with thread_root_ts must emit MarkThreadRead: {cmds:?}"
    );
    assert!(
        !cmds.iter().any(|c| matches!(
            c,
            Command::Messaging(
                MessagingCommand::MarkRead { .. } | MessagingCommand::MarkUnread { .. }
            )
        )),
        "PopoutKind::Huddle MarkUnread must never emit channel-level MarkRead/MarkUnread: {cmds:?}"
    );
}

#[gpui::test]
fn toggle_huddle_mute_action_works_from_non_huddle_popout_window(cx: &mut TestAppContext) {
    use std::cell::RefCell;

    use crate::huddle_state::HuddleStateEvent;
    use slackless_core::huddle::{HuddlePhase, HuddleSessionSnapshot};

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });

    let fixtures = Arc::new(crate::fixtures::load());
    let channel = ChannelId::from("C0GENERAL");
    let state = cx.update(|cx| {
        let entity = HuddleState::new(
            fixtures.clone(),
            HuddleSessionSnapshot {
                phase: HuddlePhase::Connected,
                channel: channel.clone(),
                muted: false,
                ..Default::default()
            },
            vec![fixtures.self_user.clone()],
            cx,
        );
        cx.subscribe(&entity, |state, ev: &HuddleStateEvent, cx| {
            if matches!(ev, HuddleStateEvent::ToggleMute) {
                let next = !state.read(cx).session().muted;
                state.update(cx, |s, cx| s.set_muted_local(next, cx));
            }
        })
        .detach();
        entity
    });

    let slot: Rc<RefCell<Option<Entity<PopoutWindow>>>> = Rc::new(RefCell::new(None));
    let slot_in = slot.clone();
    let win = cx.open_window(gpui::size(px(720.), px(640.)), move |window, cx| {
        let pop = cx.new(|cx| {
            PopoutWindow::new(
                PopoutRequest {
                    kind: PopoutKind::Conversation {
                        channel,
                        on_jump: Rc::new(|_, _, _, _| {}),
                    },
                    title: "# general".into(),
                    fixtures,
                    store: None,
                    team: None,
                    send: Arc::new(|_| {}),
                    later_sync: None,
                    display_id: None,
                },
                window,
                cx,
            )
        });
        *slot_in.borrow_mut() = Some(pop.clone());
        gpui_kit::component::Root::new(pop, window, cx)
    });
    let popout = slot.borrow_mut().take().expect("conversation popout");
    let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);
    vcx.update(|window, cx| {
        let focus = popout.read(cx).focus.clone();
        focus.focus(window, cx);
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();

    assert!(!vcx.read(|cx| state.read(cx).session().muted));
    vcx.dispatch_action(crate::app::ToggleHuddleMute);
    vcx.run_until_parked();
    assert!(
        vcx.read(|cx| state.read(cx).session().muted),
        "ToggleHuddleMute dispatched while PopoutKind::Conversation has focus must toggle HuddleState mute"
    );

    vcx.dispatch_action(crate::app::ToggleHuddleMute);
    vcx.run_until_parked();
    assert!(
        !vcx.read(|cx| state.read(cx).session().muted),
        "second ToggleHuddleMute must unmute HuddleState"
    );
}

#[gpui::test]
fn huddle_popout_later_sync_theme_none_tile_and_invite_scroll(cx: &mut TestAppContext) {
    use std::cell::RefCell;

    use gpui::Modifiers;
    use slackless_core::HuddleCommand;
    use slackless_core::huddle::{HuddlePhase, HuddleSessionSnapshot};
    use slackless_core::types::{User, UserId};

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
        cx.set_global(crate::huddle_state::HuddleBackgrounds(
            vec![slackless_core::api::HuddleBackground {
                id: "GRADIENT_03".into(),
                name: "Midnight".into(),
                category_name: "Colors".into(),
                ..Default::default()
            }]
            .into(),
        ));
    });

    let mut fx = crate::fixtures::load();
    let channel = ChannelId::from("C0GENERAL");
    let root_ts = Ts::from("1795700000.000100");
    let reply_ts = Ts::from("1795700001.000100");
    // Seed 15 eligible non-bot users so invite panel exceeds the old `.take(12)` cap.
    let mut users: Vec<User> = (0..15)
        .map(|i| User {
            id: UserId::from(format!("U0INV{i:02}")),
            name: format!("inv{i:02}"),
            real_name: Some(format!("Invitee {i:02}")),
            ..Default::default()
        })
        .collect();
    users.push(User {
        id: fx.self_user.clone(),
        name: "me".into(),
        real_name: Some("Me".into()),
        ..Default::default()
    });
    fx.replace_users(users);
    let fixtures = Arc::new(fx);

    let sent: Arc<Mutex<Vec<Command>>> = Arc::new(Mutex::new(Vec::new()));
    let sent_cb = sent.clone();
    let send: CommandForward = Arc::new(move |cmd| {
        sent_cb.lock().expect("lock").push(cmd);
    });

    let later = cx.update(LaterView::new);
    let state = cx.update(|cx| {
        HuddleState::new(
            fixtures.clone(),
            HuddleSessionSnapshot {
                phase: HuddlePhase::Connected,
                channel: channel.clone(),
                call_id: "R0PARITY".into(),
                background_id: Some("GRADIENT_03".into()),
                thread_root_ts: Some(root_ts.clone()),
                ..Default::default()
            },
            vec![fixtures.self_user.clone()],
            cx,
        )
    });

    let slot: Rc<RefCell<Option<Entity<PopoutWindow>>>> = Rc::new(RefCell::new(None));
    let slot_in = slot.clone();
    let state_in = state.clone();
    let fixtures_in = fixtures.clone();
    let later_weak = later.downgrade();
    let win = cx.open_window(gpui::size(px(960.), px(680.)), move |window, cx| {
        let pop = cx.new(|cx| {
            PopoutWindow::new(
                PopoutRequest {
                    kind: PopoutKind::Huddle {
                        source: state_in.downgrade(),
                        on_jump: Rc::new(|_, _, _, _| {}),
                        on_open_canvas: Rc::new(|_, _| {}),
                    },
                    title: "Huddle — # general".into(),
                    fixtures: fixtures_in,
                    store: None,
                    team: None,
                    send,
                    later_sync: Some((later_weak, 0)),
                    display_id: None,
                },
                window,
                cx,
            )
        });
        *slot_in.borrow_mut() = Some(pop.clone());
        gpui_kit::component::Root::new(pop, window, cx)
    });
    let popout = slot.borrow_mut().take().expect("huddle popout");
    let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);
    vcx.run_until_parked();

    // 1. Saving a message in PopoutKind::Huddle's thread drawer populates LaterView.
    let reply = Message {
        ts: reply_ts.clone(),
        thread_ts: Some(root_ts),
        user: Some(UserId::from("U0INV00")),
        text: "Action item from huddle".into(),
        ..Default::default()
    };
    vcx.update(|window, cx| {
        popout.update(cx, |win, cx| {
            win.huddle_drawer = Some(HuddleDrawer::Thread);
            win.huddle_thread_local.push(reply.clone());
            win.handle_message_action(
                channel.clone(),
                reply.clone(),
                MessageAction::SaveForLater,
                window,
                cx,
            );
        });
    });
    vcx.run_until_parked();

    vcx.read(|cx| {
        assert!(
            later
                .read(cx)
                .items_for_popout()
                .iter()
                .any(|item| item.channel == channel && item.ts == reply_ts),
            "saving a huddle thread message must populate LaterView"
        );
        assert!(
            popout.read(cx).saved.contains(&reply_ts),
            "PopoutKind::Huddle saved set must stay synced with LaterView"
        );
    });

    // 2. Clicking "None" in the scrollable theme panel emits SetBackground("") and clears background_id.
    vcx.update(|window, cx| {
        popout.update(cx, |win, cx| {
            win.huddle_popover = Some(HuddlePopover::Theme);
            cx.notify();
        });
        let _ = window.draw(cx);
    });
    assert!(
        vcx.debug_bounds("popout-huddle-theme-scroll").is_some(),
        "theme panel must have scrollable container popout-huddle-theme-scroll"
    );
    let none_pt = vcx
        .debug_bounds("popout-huddle-theme-none")
        .expect("theme panel must expose None tile")
        .center();
    vcx.simulate_click(none_pt, Modifiers::default());
    vcx.run_until_parked();

    {
        let cmds = sent.lock().expect("lock");
        assert!(
            cmds.iter().any(|c| matches!(
                c,
                Command::Huddle(HuddleCommand::SetBackground(id)) if id.is_empty()
            )),
            "clicking None in theme panel must emit HuddleCommand::SetBackground(String::new()): {cmds:?}"
        );
    }
    assert_eq!(
        vcx.read(|cx| state.read(cx).session().background_id.clone()),
        None,
        "clicking None must clear session.background_id"
    );

    // 3. Invite panel scrolls across all eligible users beyond the old 12-user cap.
    vcx.update(|window, cx| {
        popout.update(cx, |win, cx| {
            win.huddle_popover = Some(HuddlePopover::Invite);
            cx.notify();
        });
        let _ = window.draw(cx);
    });
    assert!(
        vcx.debug_bounds("popout-huddle-invite-scroll").is_some(),
        "invite panel must have scrollable container popout-huddle-invite-scroll"
    );
    assert!(
        vcx.debug_bounds("popout-huddle-inv-14").is_some(),
        "invite panel must render all 15 eligible users without a .take(12) cap"
    );
}

#[gpui::test]
fn popout_save_edit_guards_secrets_on_cancel_and_commits_on_confirm(cx: &mut TestAppContext) {
    use gpui_kit::component::WindowExt as _;

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
        composer::set_outgoing_guard_prefs(true, true, cx);
    });

    let fixtures = Arc::new(crate::fixtures::load());
    let channel = ChannelId::from("C0GENERAL");
    let sent: Arc<Mutex<Vec<Command>>> = Arc::new(Mutex::new(Vec::new()));
    let sent_cb = Arc::clone(&sent);
    let slot: Rc<RefCell<Option<Entity<PopoutWindow>>>> = Rc::new(RefCell::new(None));
    let slot_in = Rc::clone(&slot);
    let ch_in = channel.clone();
    let fx_in = Arc::clone(&fixtures);
    let win = cx.open_window(gpui::size(px(760.), px(640.)), move |window, cx| {
        let pop = cx.new(|cx| {
            PopoutWindow::new(
                PopoutRequest {
                    kind: PopoutKind::Conversation {
                        channel: ch_in,
                        on_jump: Rc::new(|_, _, _, _| {}),
                    },
                    title: "# general".to_owned(),
                    fixtures: fx_in,
                    store: None,
                    team: None,
                    send: Arc::new(move |cmd| sent_cb.lock().expect("lock").push(cmd)),
                    later_sync: None,
                    display_id: None,
                },
                window,
                cx,
            )
        });
        *slot_in.borrow_mut() = Some(pop.clone());
        gpui_kit::component::Root::new(pop, window, cx)
    });
    let popout = slot.borrow_mut().take().expect("conversation popout");
    let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);
    vcx.run_until_parked();

    let first = vcx.read(|cx| popout.read(cx).messages[0].clone());
    let original_text = first.text.clone();
    let secret_edit = "rotate xoxb-1234567890-1234567890-abcdef123456";

    // 1. Saving an inline edit containing a secret opens the secret dialog BEFORE mutating
    //    local state or emitting MessagingCommand::EditMessage.
    vcx.update(|window, cx| {
        popout.update(cx, |win, cx| {
            win.start_edit(channel.clone(), &first, window, cx);
            let input = win.editing.as_ref().expect("editing active").2.clone();
            input.update(cx, |ta, cx| {
                ta.set_value(secret_edit.to_owned(), window, cx)
            });
            win.save_edit(Some(window), cx);
        });
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(
            window.has_active_dialog(cx),
            "save_edit with a secret must open secret confirmation dialog"
        );
        let win = popout.read(cx);
        assert!(
            win.editing.is_some(),
            "inline edit must remain open while secret dialog awaits confirmation"
        );
        assert_eq!(
            win.messages[0].text, original_text,
            "message must NOT mutate before secret dialog is confirmed"
        );
    });
    assert!(
        sent.lock().expect("lock").is_empty(),
        "EditMessage must NOT emit before secret dialog is confirmed"
    );

    // 2. Canceling the secret dialog (Escape) preserves the inline edit text with zero data loss
    //    and emits no EditMessage.
    vcx.simulate_keystrokes("escape");
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        assert!(
            !window.has_active_dialog(cx),
            "Escape must dismiss the secret confirmation dialog"
        );
        let win = popout.read(cx);
        let (_, _, input, _) = win
            .editing
            .as_ref()
            .expect("canceling secret dialog must keep inline edit open");
        assert_eq!(
            input.read(cx).value().as_str(),
            secret_edit,
            "canceling secret dialog must preserve the user's edited text"
        );
        assert_eq!(
            win.messages[0].text, original_text,
            "canceling secret dialog must leave message text untouched"
        );
    });
    assert!(
        sent.lock().expect("lock").is_empty(),
        "canceling secret dialog must NOT emit EditMessage"
    );

    // 3. Re-saving and confirming (Enter) applies the edit locally and emits EditMessage.
    vcx.update(|window, cx| {
        popout.update(cx, |win, cx| {
            win.save_edit(Some(window), cx);
        });
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(window.has_active_dialog(cx));
    });
    vcx.simulate_keystrokes("enter");
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        assert!(
            !window.has_active_dialog(cx),
            "Enter must confirm and close the secret dialog"
        );
        let win = popout.read(cx);
        assert!(
            win.editing.is_none(),
            "confirming secret dialog must close the inline editor"
        );
        assert_eq!(
            win.messages[0].text, secret_edit,
            "confirming secret dialog must apply the edit locally"
        );
    });
    {
        let cmds = sent.lock().expect("lock");
        let edits: Vec<&str> = cmds
            .iter()
            .filter_map(|cmd| match cmd {
                Command::Messaging(MessagingCommand::EditMessage { ts, content, .. })
                    if *ts == first.ts =>
                {
                    Some(content.text.as_str())
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            edits,
            vec![secret_edit],
            "confirming secret dialog must emit exactly one EditMessage"
        );
    }

    // 4. With warn_before_sending_secrets disabled, save_edit commits immediately without dialog.
    let updated_first = vcx.read(|cx| popout.read(cx).messages[0].clone());
    vcx.update(|window, cx| {
        composer::set_outgoing_guard_prefs(true, false, cx);
        popout.update(cx, |win, cx| {
            win.start_edit(channel.clone(), &updated_first, window, cx);
            let input = win.editing.as_ref().expect("editing active").2.clone();
            input.update(cx, |ta, cx| {
                ta.set_value(
                    "second xoxb-9999999999-9999999999-zyxwvu654321".to_owned(),
                    window,
                    cx,
                );
            });
            win.save_edit(Some(window), cx);
        });
        let _ = window.draw(cx);
        assert!(
            !window.has_active_dialog(cx),
            "save_edit must not open dialog when warn_before_sending_secrets is false"
        );
        assert!(popout.read(cx).editing.is_none());
        assert_eq!(
            popout.read(cx).messages[0].text,
            "second xoxb-9999999999-9999999999-zyxwvu654321"
        );
    });
}

#[gpui::test]
fn popout_reload_from_store_for_workspace_rolls_back_optimistic_edit(cx: &mut TestAppContext) {
    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
        composer::set_outgoing_guard_prefs(true, false, cx);
    });

    let fixtures = Arc::new(crate::fixtures::load());
    let me = fixtures.self_user.clone();
    let team1 = TeamId::from("T0ROLL1");
    let team2 = TeamId::from("T0ROLL2");
    let ch = ChannelId::from("C0GENERAL");
    let ch_ts = Ts::from("1700001000.000100");
    let root_ts = Ts::from("1700001001.000100");
    let reply_ts = Ts::from("1700001002.000100");

    let store: SharedStore = Arc::new(Mutex::new(
        slackless_core::store::Store::open_in_memory().expect("in-memory store"),
    ));
    {
        let mut s = store.lock().expect("lock store");
        s.upsert_message(
            &team1,
            &ch,
            &Message {
                ts: ch_ts.clone(),
                user: Some(me.clone()),
                text: "Authoritative channel text".to_owned(),
                ..Default::default()
            },
        )
        .expect("upsert team1 channel msg");
        s.upsert_message(
            &team1,
            &ch,
            &Message {
                ts: root_ts.clone(),
                user: Some(me.clone()),
                text: "Thread root".to_owned(),
                reply_count: Some(1),
                ..Default::default()
            },
        )
        .expect("upsert team1 thread root");
        s.upsert_message(
            &team1,
            &ch,
            &Message {
                ts: reply_ts.clone(),
                thread_ts: Some(root_ts.clone()),
                user: Some(me.clone()),
                text: "Authoritative thread reply".to_owned(),
                ..Default::default()
            },
        )
        .expect("upsert team1 thread reply");
        s.upsert_message(
            &team2,
            &ch,
            &Message {
                ts: ch_ts.clone(),
                user: Some(me),
                text: "Team two text".to_owned(),
                ..Default::default()
            },
        )
        .expect("upsert team2 channel msg");
    }

    let send: CommandForward = Arc::new(|_| {});

    let conv1_slot: Rc<RefCell<Option<Entity<PopoutWindow>>>> = Rc::new(RefCell::new(None));
    let conv1_slot_in = Rc::clone(&conv1_slot);
    let conv1_win = cx.add_window({
        let ch = ch.clone();
        let fx = Arc::clone(&fixtures);
        let store = Arc::clone(&store);
        let team = team1.clone();
        let send = Arc::clone(&send);
        move |window, cx| {
            let pop = cx.new(|cx| {
                PopoutWindow::new(
                    PopoutRequest {
                        kind: PopoutKind::Conversation {
                            channel: ch,
                            on_jump: Rc::new(|_, _, _, _| {}),
                        },
                        title: "# general".to_owned(),
                        fixtures: fx,
                        store: Some(store),
                        team: Some(team),
                        send,
                        later_sync: None,
                        display_id: None,
                    },
                    window,
                    cx,
                )
            });
            *conv1_slot_in.borrow_mut() = Some(pop.clone());
            gpui_kit::component::Root::new(pop, window, cx)
        }
    });
    let conv1 = conv1_slot.borrow_mut().take().expect("conv1 popout");

    let thread1_slot: Rc<RefCell<Option<Entity<PopoutWindow>>>> = Rc::new(RefCell::new(None));
    let thread1_slot_in = Rc::clone(&thread1_slot);
    let thread1_win = cx.add_window({
        let ch = ch.clone();
        let root_ts = root_ts.clone();
        let fx = Arc::clone(&fixtures);
        let store = Arc::clone(&store);
        let team = team1.clone();
        let send = Arc::clone(&send);
        move |window, cx| {
            let pop = cx.new(|cx| {
                PopoutWindow::new(
                    PopoutRequest {
                        kind: PopoutKind::Thread {
                            channel: ch,
                            thread_ts: root_ts,
                            on_jump: Rc::new(|_, _, _, _| {}),
                        },
                        title: "Thread".to_owned(),
                        fixtures: fx,
                        store: Some(store),
                        team: Some(team),
                        send,
                        later_sync: None,
                        display_id: None,
                    },
                    window,
                    cx,
                )
            });
            *thread1_slot_in.borrow_mut() = Some(pop.clone());
            gpui_kit::component::Root::new(pop, window, cx)
        }
    });
    let thread1 = thread1_slot.borrow_mut().take().expect("thread1 popout");

    let conv2_slot: Rc<RefCell<Option<Entity<PopoutWindow>>>> = Rc::new(RefCell::new(None));
    let conv2_slot_in = Rc::clone(&conv2_slot);
    let conv2_win = cx.add_window({
        let ch = ch.clone();
        let fx = Arc::clone(&fixtures);
        let store = Arc::clone(&store);
        let team = team2.clone();
        let send = Arc::clone(&send);
        move |window, cx| {
            let pop = cx.new(|cx| {
                PopoutWindow::new(
                    PopoutRequest {
                        kind: PopoutKind::Conversation {
                            channel: ch,
                            on_jump: Rc::new(|_, _, _, _| {}),
                        },
                        title: "# general (T2)".to_owned(),
                        fixtures: fx,
                        store: Some(store),
                        team: Some(team),
                        send,
                        later_sync: None,
                        display_id: None,
                    },
                    window,
                    cx,
                )
            });
            *conv2_slot_in.borrow_mut() = Some(pop.clone());
            gpui_kit::component::Root::new(pop, window, cx)
        }
    });
    let conv2 = conv2_slot.borrow_mut().take().expect("conv2 popout");

    cx.run_until_parked();

    // Perform optimistic edits in all three popouts without writing to SQLite.
    let edit_in = |win_handle: gpui::AnyWindowHandle,
                   pop: &Entity<PopoutWindow>,
                   target_ts: &Ts,
                   new_text: &str,
                   cx: &mut TestAppContext| {
        let ch = ch.clone();
        let target_ts = target_ts.clone();
        let new_text = new_text.to_owned();
        cx.update_window(win_handle, |_, window, cx| {
            pop.update(cx, |win, cx| {
                let msg = win
                    .messages
                    .iter()
                    .find(|m| m.ts == target_ts)
                    .cloned()
                    .expect("message present from SQLite");
                win.start_edit(ch, &msg, window, cx);
                let input = win.editing.as_ref().expect("editing active").2.clone();
                input.update(cx, |ta, cx| ta.set_value(new_text, window, cx));
                win.save_edit(Some(window), cx);
            });
        })
        .expect("update window");
    };

    edit_in(
        conv1_win.into(),
        &conv1,
        &ch_ts,
        "Failed optimistic channel edit",
        cx,
    );
    edit_in(
        thread1_win.into(),
        &thread1,
        &reply_ts,
        "Failed optimistic thread edit",
        cx,
    );
    edit_in(
        conv2_win.into(),
        &conv2,
        &ch_ts,
        "Team two optimistic edit",
        cx,
    );

    cx.read(|cx| {
        assert_eq!(
            conv1
                .read(cx)
                .messages
                .iter()
                .find(|m| m.ts == ch_ts)
                .expect("conv1 msg")
                .text,
            "Failed optimistic channel edit"
        );
        assert_eq!(
            thread1
                .read(cx)
                .messages
                .iter()
                .find(|m| m.ts == reply_ts)
                .expect("thread1 reply")
                .text,
            "Failed optimistic thread edit"
        );
        assert_eq!(
            conv2
                .read(cx)
                .messages
                .iter()
                .find(|m| m.ts == ch_ts)
                .expect("conv2 msg")
                .text,
            "Team two optimistic edit"
        );
    });

    // Trigger workspace rollback for team1: conv1 + thread1 reload from SQLite while team2 stays intact.
    cx.update(|cx| {
        reload_from_store_for_workspace(0, Some(&team1), cx);
    });
    cx.run_until_parked();

    cx.read(|cx| {
        assert_eq!(
            conv1
                .read(cx)
                .messages
                .iter()
                .find(|m| m.ts == ch_ts)
                .expect("conv1 msg")
                .text,
            "Authoritative channel text",
            "conversation popout for team1 must roll back optimistic edit from SQLite"
        );
        assert_eq!(
            thread1
                .read(cx)
                .messages
                .iter()
                .find(|m| m.ts == reply_ts)
                .expect("thread1 reply")
                .text,
            "Authoritative thread reply",
            "thread popout for team1 must roll back optimistic edit from SQLite"
        );
        assert_eq!(
            conv2
                .read(cx)
                .messages
                .iter()
                .find(|m| m.ts == ch_ts)
                .expect("conv2 msg")
                .text,
            "Team two optimistic edit",
            "popout belonging to another workspace must not be reloaded"
        );
    });
}
