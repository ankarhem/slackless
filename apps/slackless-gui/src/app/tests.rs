//! Unit & GPUI tests for `App` and its helpers.

use super::chrome::*;
use super::helpers::*;
use super::*;
use crate::slash::SHRUG;
use gpui_kit::gpui;
use slackless_core::types::User;

#[test]
fn permalinks_parse_into_their_in_app_targets() {
    let message =
        parse_permalink("https://acme.slack.com/archives/C0ENG/p17600000000123456").unwrap();
    assert_eq!(message.channel, ChannelId::from("C0ENG"));
    assert_eq!(message.ts.as_str(), "17600000000.123456");
    assert_eq!(message.thread_ts, None);

    // A thread link names its root in `thread_ts`; DM links carry the channel in `cid`.
    let thread = parse_permalink(
        "https://acme.slack.com/archives/D0ALICE/p17600000000654321?thread_ts=17600000000.123456&cid=D0ALICE",
    )
    .unwrap();
    assert_eq!(thread.channel, ChannelId::from("D0ALICE"));
    assert_eq!(
        thread.thread_ts.as_ref().map(Ts::as_str),
        Some("17600000000.123456")
    );

    // Anything else stays a web URL.
    assert!(parse_permalink("https://github.com/gpui").is_none());
    assert!(parse_permalink("https://acme.slack.com/help").is_none());
    assert!(parse_permalink("https://acme.slack.com/archives/C0ENG").is_none());
    assert!(parse_permalink("https://acme.slack.com/archives/C0ENG/plive").is_none());
}

#[test]
fn includes_line_joins_slacks_member_list() {
    assert_eq!(includes_line(&[]), None);
    assert_eq!(includes_line(&["A".into()]), Some("Includes A".into()));
    assert_eq!(
        includes_line(&["A".into(), "B".into()]),
        Some("Includes A and B".into())
    );
    assert_eq!(
        includes_line(&["A".into(), "B".into(), "C".into()]),
        Some("Includes A, B, and C".into())
    );
    // Slack names three; a longer list never renders but still joins three.
    assert_eq!(
        includes_line(&["A".into(), "B".into(), "C".into(), "D".into()]),
        Some("Includes A, B, and C".into())
    );
}

#[test]
fn channel_people_recent_authors_then_members() {
    let fixtures = fixtures::load();
    let person = |id: &str| User {
        id: UserId::from(id),
        real_name: Some(id.to_owned()),
        ..Default::default()
    };
    let bot = User {
        id: UserId::from("UBOT"),
        is_bot: true,
        ..Default::default()
    };
    let message = |user: Option<&str>, bot_profile: bool| Message {
        user: user.map(UserId::from),
        bot_profile: bot_profile.then(Default::default),
        ..Default::default()
    };
    // Newest last, so the popover reads authors newest first, skipping bots, the
    // signed-in user and repeats, then tops up from the member list.
    let history = vec![
        message(Some("U0ONE"), false),
        message(Some("UBOT"), false),
        message(Some("U0TWO"), false),
        message(None, true),
        message(Some("U0SELF"), false),
        message(Some("U0TWO"), false),
    ];
    let members = ["U0ONE", "U0THREE"].map(UserId::from).to_vec();
    let mut fixtures = fixtures;
    fixtures.self_user = UserId::from("U0SELF");
    fixtures.replace_users(vec![
        person("U0ONE"),
        person("U0TWO"),
        person("U0THREE"),
        bot,
    ]);
    let people = channel_people(&fixtures, &members, &history);
    assert_eq!(
        people.iter().map(UserId::as_str).collect::<Vec<_>>(),
        ["U0TWO", "U0ONE", "U0THREE"],
        "newest author first, then member top-up"
    );
}

#[test]
fn notifications_follow_mentions_broadcasts_and_keywords() {
    let me = UserId::from("U1");
    assert!(mentions_me("hi <@U1>", &me, ""));
    assert!(mentions_me("hi <@U1|jakob>", &me, ""));
    assert!(!mentions_me("hi <@U12>", &me, ""));
    assert!(mentions_me("<!here> deploying", &me, ""));
    assert!(mentions_me("The Checkout is down", &me, "deploy, checkout"));
    assert!(!mentions_me("nothing here", &me, "deploy, , checkout"));
}

#[gpui::test]
fn composer_typing_and_editing_are_not_swallowed_by_app_message_shortcuts(
    cx: &mut gpui::TestAppContext,
) {
    use gpui_kit::base::Root;
    use std::cell::RefCell;

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        theme::init(cx);
    });
    let mounted = Rc::new(RefCell::new(None));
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
    let app = mounted.borrow_mut().take().unwrap();
    cx.run_until_parked();
    cx.update(|window, cx| {
        let _ = window.draw(cx);
        let _ = window.draw(cx);
    });

    // Focus the main composer and type every single-key shortcut letter (e, t, f, p, a, u, m, r)
    // plus Backspace and Right arrow through the full GPUI key dispatch tree.
    cx.update(|window, cx| {
        let composer = app.read(cx).composer.clone();
        composer.update(cx, |composer, cx| composer.focus_input(window, cx));
    });
    cx.run_until_parked();

    cx.simulate_keystrokes("e t f p a u m r");
    cx.run_until_parked();
    let typed = app.read_with(cx, |app, cx| app.composer.read(cx).text());
    assert_eq!(
        typed, "etfpaumr",
        "one-key message shortcuts must not swallow letters typed into the composer"
    );

    // Left, Backspace, Right, and typing at the end all reach the composer's textarea.
    cx.simulate_keystrokes("left backspace right !");
    cx.run_until_parked();
    let edited = app.read_with(cx, |app, cx| app.composer.read(cx).text());
    assert_eq!(
        edited, "etfpaur!",
        "backspace and right arrow must reach the focused composer"
    );

    // Select all + Secondary+B bolds the draft in place.
    let select_and_bold = cx.update(|_, cx| {
        format!(
            "{} {}",
            crate::shortcuts::primary_key(cx, "a"),
            crate::shortcuts::primary_key(cx, "b")
        )
    });
    cx.simulate_keystrokes(&select_and_bold);
    cx.run_until_parked();
    let bolded = app.read_with(cx, |app, cx| app.composer.read(cx).text());
    assert_eq!(bolded, "*etfpaur!*");

    // Blurring back to the App root restores one-key message shortcuts (`e` opens WYSIWYG edit).
    let own_ts = app.read_with(cx, |app, cx| {
        app.messages
            .read(cx)
            .own_message_ts_for_test()
            .expect("fixture channel has an own message")
    });
    cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            app.messages
                .update(cx, |list, cx| list.set_focused_for_test(&own_ts, cx));
            app.focus.focus(window, cx);
        });
    });
    cx.run_until_parked();

    cx.simulate_keystrokes("e");
    cx.run_until_parked();
    let editing = app.read_with(cx, |app, cx| app.messages.read(cx).is_editing_for_test(cx));
    assert!(
        editing,
        "pressing `e` outside an input opens inline WYSIWYG edit"
    );

    // Inside inline edit mode, typing `e, t, f, p, a, u, m, r` + backspace works and Esc cancels.
    cx.simulate_keystrokes("space e t f p a u m r backspace");
    cx.run_until_parked();
    let edit_text = app.read_with(cx, |app, cx| app.messages.read(cx).edit_text_for_test(cx));
    assert!(
        edit_text.ends_with(" etfpaum"),
        "typing in inline edit composer should work, got: {edit_text:?}"
    );

    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    let still_editing = app.read_with(cx, |app, cx| app.messages.read(cx).is_editing_for_test(cx));
    assert!(!still_editing, "Esc cancels inline WYSIWYG edit mode");
    drop(root);
}

#[gpui::test]
fn composer_live_preview_collapses_and_reveals_markdown_on_cursor_movement(
    cx: &mut gpui::TestAppContext,
) {
    use gpui_kit::base::Root;
    use std::cell::RefCell;

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        theme::init(cx);
    });
    let mounted = Rc::new(RefCell::new(None));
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
    let app = mounted.borrow_mut().take().unwrap();
    cx.run_until_parked();
    cx.update(|window, cx| {
        let _ = window.draw(cx);
        let _ = window.draw(cx);
    });

    // Focus composer and type 3 headings + a paragraph with *bold* + trailing space.
    cx.update(|window, cx| {
        let composer = app.read(cx).composer.clone();
        composer.update(cx, |composer, cx| composer.focus_input(window, cx));
    });
    cx.run_until_parked();

    cx.simulate_keystrokes(
        "# space H 1 enter # # space H 2 enter # # # space H 3 enter * b o l d * space",
    );
    cx.run_until_parked();

    let tokens = app.read_with(cx, |app, cx| app.composer.read(cx).token_ids_for_test(cx));
    assert_eq!(
        tokens,
        vec![
            ("h1".into(), "# ".into()),
            ("h2".into(), "## ".into()),
            ("h3".into(), "### ".into()),
            ("hide".into(), "*".into()),
            ("hide".into(), "*".into()),
        ],
        "inactive headings show H1/H2/H3 badges and inactive *bold* hides its `*` markers"
    );

    // Moving Left onto `*bold*` reveals its `*` delimiters while headings stay badges.
    cx.simulate_keystrokes("left");
    cx.run_until_parked();
    let tokens = app.read_with(cx, |app, cx| app.composer.read(cx).token_ids_for_test(cx));
    assert_eq!(
        tokens,
        vec![
            ("h1".into(), "# ".into()),
            ("h2".into(), "## ".into()),
            ("h3".into(), "### ".into()),
        ],
        "caret touching `*bold*` reveals its `*` syntax"
    );

    // Moving Up onto `### H3` reveals `### ` while `*bold*` collapses again and H1/H2 stay badges.
    cx.simulate_keystrokes("up");
    cx.run_until_parked();
    let tokens = app.read_with(cx, |app, cx| app.composer.read(cx).token_ids_for_test(cx));
    assert_eq!(
        tokens,
        vec![
            ("h1".into(), "# ".into()),
            ("h2".into(), "## ".into()),
            ("hide".into(), "*".into()),
            ("hide".into(), "*".into()),
        ],
        "caret on H3 reveals `### ` while H1/H2 stay badges and `*bold*` re-collapses"
    );

    drop(root);
}

#[test]
fn notification_tag_round_trips_channel_and_ts() {
    assert_eq!(
        parse_notification_tag("msg:C0ENG:1700000001.000200"),
        Some((ChannelId::from("C0ENG"), Ts::from("1700000001.000200")))
    );
    assert_eq!(
        parse_notification_tag("later:D123:1700000002.000300"),
        Some((ChannelId::from("D123"), Ts::from("1700000002.000300")))
    );
    assert_eq!(parse_notification_tag("other:C1:1.0"), None);
    assert_eq!(parse_notification_tag("msg:C1:"), None);
}

#[test]
fn broadcast_kind_detects_channel_here_and_ignores_plain() {
    let fixtures = crate::fixtures::load();
    let plain = crate::composer::content_of("hello team", &fixtures);
    assert_eq!(broadcast_kind(&plain), None);

    let here = crate::composer::content_of("<!here> standup", &fixtures);
    assert_eq!(broadcast_kind(&here), Some(BroadcastRange::Here));

    let channel = crate::composer::content_of("> <!channel> deploy", &fixtures);
    assert_eq!(broadcast_kind(&channel), Some(BroadcastRange::Channel));
}

#[test]
fn draft_round_trips_underline_and_usergroup_without_leaking_u_tag_to_mrkdwn() {
    let fixtures = crate::fixtures::load();
    let doc = crate::editor::from_mrkdwn("<u>important</u> ping <!subteam^S0ENG> now", &fixtures);
    assert_eq!(doc.to_draft(), "<u>important</u> ping <!subteam^S0ENG> now");
    assert_eq!(doc.to_mrkdwn(), "important ping <!subteam^S0ENG> now");
    let rt = doc.to_rich_text();
    let round = crate::editor::from_rich_text(&[rt.into()], &fixtures).unwrap();
    assert_eq!(round.to_draft(), doc.to_draft());
}

#[test]
fn workspace_badge_aggregates_mentions_activity_and_unreads() {
    let mut counts = HashMap::new();
    counts.insert(
        ChannelId::from("C1"),
        ConversationCounts {
            id: ChannelId::from("C1"),
            has_unreads: true,
            mention_count: 0,
            ..Default::default()
        },
    );
    assert_eq!(
        workspace_badge_from_counts(&counts, 0),
        WorkspaceBadge {
            mentions: 0,
            has_unreads: true,
        }
    );

    counts.insert(
        ChannelId::from("D1"),
        ConversationCounts {
            id: ChannelId::from("D1"),
            has_unreads: true,
            mention_count: 3,
            ..Default::default()
        },
    );
    assert_eq!(
        workspace_badge_from_counts(&counts, 2),
        WorkspaceBadge {
            mentions: 5,
            has_unreads: true,
        }
    );
}

#[test]
fn workspace_state_defaults_cleanly_for_atomic_swap() {
    let mut a = WorkspaceState::default();
    let mut b = WorkspaceState::default();
    a.chosen = true;
    a.offline_queued = 3;
    a.active_canvas = Some("F123".into());
    a.pins.insert(ChannelId::from("C1"), Ok(Vec::new()));

    let prev = mem::replace(&mut a, b);
    b = prev;

    assert!(!a.chosen);
    assert_eq!(a.offline_queued, 0);
    assert!(a.active_canvas.is_none());
    assert!(a.pins.is_empty());

    assert!(b.chosen);
    assert_eq!(b.offline_queued, 3);
    assert_eq!(b.active_canvas.as_deref(), Some("F123"));
    assert!(b.pins.contains_key(&ChannelId::from("C1")));
}

#[test]
fn channel_cache_drops_the_least_recently_loaded_channel() {
    let channel = |ix: usize| ChannelId::from(format!("C{ix}"));
    let mut cache = ChannelCache::default();
    for ix in 0..CHANNEL_CACHE_MAX {
        cache.insert(channel(ix), ix);
    }
    // Loading the oldest channel again makes it the most recent one.
    cache.insert(channel(0), 0);
    cache.insert(channel(CHANNEL_CACHE_MAX), CHANNEL_CACHE_MAX);

    assert!(
        !cache.contains_key(&channel(1)),
        "the least recently loaded channel is dropped"
    );
    assert_eq!(cache.get(&channel(0)), Some(&0), "a reloaded channel stays");
    assert!((2..=CHANNEL_CACHE_MAX).all(|ix| cache.contains_key(&channel(ix))));
}

#[test]
fn parsed_documents_are_dropped_past_the_document_cache_bound() {
    let mut ws = WorkspaceState::default();
    let file = |ix: usize| format!("F{ix}");
    for ix in 0..=DOC_CACHE_MAX {
        ws.canvases.insert(file(ix), Err(String::new()));
        ws.canvas_comments.insert(file(ix), Vec::new());
        ws.lists.insert(file(ix), Err(String::new()));
        ws.app_homes
            .insert(ChannelId::from(file(ix)), Err(String::new()));
    }
    let oldest = file(0);
    assert!(!ws.canvases.contains_key(&oldest), "canvases stay bounded");
    assert!(
        !ws.canvas_comments.contains_key(&oldest),
        "comments stay bounded"
    );
    assert!(!ws.lists.contains_key(&oldest), "lists stay bounded");
    assert!(
        !ws.app_homes.contains_key(&ChannelId::from(oldest)),
        "App Homes stay bounded"
    );
    assert!(ws.canvases.contains_key(&file(DOC_CACHE_MAX)));
}

#[gpui::test]
fn mouse_back_and_forward_navigate_across_channels_and_pages(cx: &mut gpui::TestAppContext) {
    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });
    let fixtures = Arc::new(crate::fixtures::load());
    let app_cell = Rc::new(std::cell::RefCell::new(None));
    let cell = app_cell.clone();
    let (_root, cx) = cx.add_window_view(|window, cx| {
        let app = App::new(fixtures.clone(), CoreBridge::offline(), window, cx);
        *cell.borrow_mut() = Some(app.clone());
        gpui_kit::base::Root::new(app, window, cx)
    });
    let app = app_cell.borrow_mut().take().unwrap();
    cx.update(|window, cx| {
        let _ = window.draw(cx);
    });

    // Visit: initial channel -> Threads -> Unreads -> #engineering
    let initial = cx.update(|_, cx| app.read(cx).channel.clone());
    cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            app.open_threads(cx);
            app.open_unreads(window, cx);
            app.select(ChannelId::from("C0ENG"), cx);
        });
        let _ = window.draw(cx);
    });
    cx.update(|_, cx| {
        assert_eq!(
            app.read(cx).current_place(cx),
            NavPlace::Channel(ChannelId::from("C0ENG"))
        );
    });

    // Mouse Back button: #engineering -> Unreads -> Threads -> initial channel
    cx.simulate_mouse_down(
        point(px(400.), px(300.)),
        MouseButton::Navigate(NavigationDirection::Back),
        gpui::Modifiers::none(),
    );
    cx.update(|window, cx| {
        assert_eq!(app.read(cx).current_place(cx), NavPlace::Unreads);
        let _ = window.draw(cx);
    });

    cx.simulate_mouse_down(
        point(px(400.), px(300.)),
        MouseButton::Navigate(NavigationDirection::Back),
        gpui::Modifiers::none(),
    );
    cx.update(|window, cx| {
        assert_eq!(app.read(cx).current_place(cx), NavPlace::Threads);
        let _ = window.draw(cx);
    });

    cx.simulate_mouse_down(
        point(px(400.), px(300.)),
        MouseButton::Navigate(NavigationDirection::Back),
        gpui::Modifiers::none(),
    );
    cx.update(|window, cx| {
        assert_eq!(
            app.read(cx).current_place(cx),
            NavPlace::Channel(initial.clone())
        );
        let _ = window.draw(cx);
    });

    // Mouse Forward button: initial -> Threads -> Unreads -> #engineering
    cx.simulate_mouse_down(
        point(px(400.), px(300.)),
        MouseButton::Navigate(NavigationDirection::Forward),
        gpui::Modifiers::none(),
    );
    cx.update(|window, cx| {
        assert_eq!(app.read(cx).current_place(cx), NavPlace::Threads);
        let _ = window.draw(cx);
    });

    cx.simulate_mouse_down(
        point(px(400.), px(300.)),
        MouseButton::Navigate(NavigationDirection::Forward),
        gpui::Modifiers::none(),
    );
    cx.update(|window, cx| {
        assert_eq!(app.read(cx).current_place(cx), NavPlace::Unreads);
        let _ = window.draw(cx);
    });

    cx.simulate_mouse_down(
        point(px(400.), px(300.)),
        MouseButton::Navigate(NavigationDirection::Forward),
        gpui::Modifiers::none(),
    );
    cx.update(|_, cx| {
        assert_eq!(
            app.read(cx).current_place(cx),
            NavPlace::Channel(ChannelId::from("C0ENG"))
        );
    });
}

#[gpui::test]
fn app_home_huddle_threads_and_list_csv_work_end_to_end(cx: &mut gpui::TestAppContext) {
    use crate::blockkit::serde_json::json;
    use gpui_kit::base::Root;
    use std::cell::RefCell;

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        theme::init(cx);
    });

    // Augment sample fixtures with a bot user + bot DM so App Home tab behavior is exercised live.
    let mut fx = fixtures::load();
    let bot_id = UserId::from("U0APPBOT");
    let mut bot = User {
        id: bot_id.clone(),
        name: "deploybot".into(),
        real_name: Some("DeployBot".into()),
        is_bot: true,
        ..Default::default()
    };
    bot.profile.title = Some("Release orchestrator".into());
    fx.users_mut().push(bot);
    let bot_dm = ChannelId::from("D0APPBOT");
    fx.dms.push(Conversation {
        id: bot_dm.clone(),
        is_im: true,
        user: Some(bot_id),
        ..Default::default()
    });

    let mounted = Rc::new(RefCell::new(None));
    let slot = mounted.clone();
    let (_root, cx) = cx.add_window_view(move |window, cx| {
        let app = App::new(Arc::new(fx), CoreBridge::offline(), window, cx);
        *slot.borrow_mut() = Some(app.clone());
        Root::new(app, window, cx)
    });
    let app = mounted.borrow_mut().take().unwrap();
    cx.run_until_parked();

    // 1. Huddle bar thread toggle (`HuddleEvent::OpenThread` -> `toggle_huddle_thread`) on `#general`.
    cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            app.select(ChannelId::from("C0GENERAL"), cx);
            app.start_huddle(window, cx);
            assert!(
                app.huddle_state.is_some(),
                "fixture huddle should mount on #general"
            );
            assert!(!app.right_pane.is_thread());
            app.toggle_huddle_thread(cx);
            assert!(
                app.right_pane.is_thread(),
                "Huddle thread button should open the thread panel"
            );
        });
        let _ = window.draw(cx);
        app.update(cx, |app, cx| {
            app.toggle_huddle_thread(cx);
            assert!(
                !app.right_pane.is_thread(),
                "second click should toggle the huddle thread closed"
            );
            // Browsing another channel while the huddle bar is open must still open the huddle's own channel thread.
            app.select(ChannelId::from("C0DESIGN"), cx);
            app.toggle_huddle_thread(cx);
            assert_eq!(
                app.thread.read(cx).open_thread().map(|(ch, _)| ch),
                Some(ChannelId::from("C0GENERAL")),
                "Huddle thread must target the huddle's channel even when browsing another channel"
            );
            app.close_thread(cx);
        });
        let _ = window.draw(cx);
    });

    // 1b. Huddles page (`HuddlesView::show_local`) populates ts and renders cleanly.
    cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            app.show_huddles(cx);
            assert_eq!(app.page, MainPage::Huddles);
        });
        let _ = window.draw(cx);
        app.update(cx, |app, cx| {
            let general_ts = app
                .fixtures
                .messages
                .get(&ChannelId::from("C0GENERAL"))
                .and_then(|msgs| msgs.last())
                .map(|m| m.ts.clone())
                .expect("general has fixture messages");
            app.select(ChannelId::from("C0GENERAL"), cx);
            app.open_thread(ChannelId::from("C0GENERAL"), general_ts, cx);
            assert_ne!(app.page, MainPage::Huddles);
            assert!(app.right_pane.is_thread());
            app.close_thread(cx);
        });
        let _ = window.draw(cx);
    });

    // 2. Lists tab (including CSV button) renders cleanly.
    cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            app.select_tab(ConversationTab::List, cx);
        });
        let _ = window.draw(cx);
    });

    // 3. App Home tab on bot DM: Ctrl+1 selects Home, Ctrl+2 selects Messages, BlockKitState inputs
    //    are prepared, and switching away resets tab to Messages.
    let home_dm = bot_dm.clone();
    cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            app.select(home_dm.clone(), cx);
            app.ws.app_homes.insert(
                home_dm.clone(),
                Ok(slackless_core::api::AppHomeResponse {
                    home_tab_enabled: true,
                    messages_tab_enabled: true,
                    home_view: Some(json!({
                        "id": "V0HOME",
                        "app_id": "A0DEPLOY",
                        "bot_id": "B0DEPLOY",
                        "blocks": [
                            { "type": "header", "text": { "type": "plain_text", "text": "Deploy Dashboard" } },
                            { "type": "markdown", "text": "Release **v2.4** is live — see [notes](https://acme.example/v2.4)." },
                            { "type": "alert", "style": "success", "text": { "type": "mrkdwn", "text": "All systems operational." } },
                            {
                                "type": "input",
                                "block_id": "note_blk",
                                "label": { "type": "plain_text", "text": "Release note" },
                                "element": { "type": "plain_text_input", "action_id": "note_act", "initial_value": "Shipped" }
                            }
                        ]
                    })),
                }),
            );
            // Ctrl+1 on a bot DM must pick Home (index 0).
            app.select_conversation_tab(0, cx);
            assert_eq!(app.tab, ConversationTab::Home);
        });
        let _ = window.draw(cx);
        let _ = window.draw(cx);
        app.update(cx, |app, cx| {
            // Ctrl+2 picks Messages (index 1).
            app.select_conversation_tab(1, cx);
            assert_eq!(app.tab, ConversationTab::Messages);
            // Switch back to Home, then navigate to #general -> tab must reset to Messages.
            app.select_conversation_tab(0, cx);
            assert_eq!(app.tab, ConversationTab::Home);
            app.select(ChannelId::from("C0GENERAL"), cx);
            assert_eq!(app.tab, ConversationTab::Messages);
        });
        let _ = window.draw(cx);
    });

    // 4. Opening a thread from All Unreads opens the right-hand ThreadPanel WITHOUT
    //    leaving Unreads, AND navigating from Unreads records Unreads in Back history.
    let (unreads_entity, eng_thread_ts) = cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            app.show_unreads(window, cx);
            assert_eq!(app.page, MainPage::Unreads);
            let ts = app
                .fixtures
                .messages
                .get(&ChannelId::from("C0ENG"))
                .and_then(|msgs| msgs.iter().find(|m| m.reply_count.unwrap_or(0) > 0))
                .map(|m| m.ts.clone())
                .expect("engineering has a thread root");
            (app.unreads.clone(), ts)
        })
    });
    cx.update(|_, cx| {
        unreads_entity.update(cx, |_, cx| {
            cx.emit(UnreadsEvent::OpenThread {
                channel: ChannelId::from("C0ENG"),
                thread_ts: eng_thread_ts.clone(),
            });
        });
    });
    cx.update(|window, cx| {
        let _ = window.draw(cx);
        app.read_with(cx, |app, cx| {
            assert_eq!(
                app.page,
                MainPage::Unreads,
                "clicking replies in Unreads must keep the Unreads panel open"
            );
            assert!(
                app.right_pane.is_thread(),
                "clicking replies in Unreads must open the right-hand thread panel"
            );
            assert_eq!(
                app.thread.read(cx).open_thread(),
                Some((ChannelId::from("C0ENG"), eng_thread_ts)),
            );
        });
    });

    // Navigating to a conversation from Unreads must push `NavPlace::Unreads` onto Back.
    cx.update(|_, cx| {
        unreads_entity.update(cx, |_, cx| {
            cx.emit(UnreadsEvent::OpenConversation(ChannelId::from("C0ENG")));
        });
    });
    cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            assert_ne!(app.page, MainPage::Unreads);
            assert_eq!(
                app.current_place(cx),
                NavPlace::Channel(ChannelId::from("C0ENG"))
            );
            app.go_back(window, cx);
            assert_eq!(
                app.page,
                MainPage::Unreads,
                "Back button after navigating from Unreads must return to Unreads"
            );
            assert_eq!(app.current_place(cx), NavPlace::Unreads);
        });
        let _ = window.draw(cx);
    });
}

#[gpui::test]
fn dm_unread_clears_when_viewed_and_stays_read(cx: &mut gpui::TestAppContext) {
    use gpui_kit::component::Root;
    use slackless_core::api::ClientCounts;
    use std::cell::RefCell;

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        theme::init(cx);
    });
    let fx = fixtures::load();
    let mounted = Rc::new(RefCell::new(None));
    let slot = mounted.clone();
    let (_root, cx) = cx.add_window_view(move |window, cx| {
        let app = App::new(Arc::new(fx), CoreBridge::offline(), window, cx);
        *slot.borrow_mut() = Some(app.clone());
        Root::new(app, window, cx)
    });
    let app = mounted.borrow_mut().take().unwrap();
    cx.run_until_parked();

    // Switch fixtures to live-like mode (`sample = false`) with an unread DM carrying `dm_count`.
    let (general_id, dm_id) = cx.update(|window, cx| {
        let mut general_id = ChannelId::from("C0GENERAL");
        let mut dm_id = ChannelId::default();
        app.update(cx, |app, cx| {
            let mut live_like = (*app.fixtures).with_counts(HashMap::new());
            live_like.sample = false;
            live_like.messages.clear();
            general_id = live_like.channels[0].id.clone();
            dm_id = live_like.dms[0].id.clone();
            app.apply_snapshot(Arc::new(live_like), window, cx);
            app.sidebar
                .update(cx, |sidebar, cx| sidebar.set_activity_unread(0, cx));
            app.select(general_id.clone(), cx);

            // 1. Server `client.counts` reports unread DM via `dm_count` (even if `has_unreads` is false).
            let counts = ClientCounts {
                ims: vec![ConversationCounts {
                    id: dm_id.clone(),
                    last_read: Some(Ts::from("1700000100.000100")),
                    latest: Some(Ts::from("1700000200.000100")),
                    mention_count: 0,
                    dm_count: 2,
                    has_unreads: false,
                    extra: Default::default(),
                }],
                ..Default::default()
            };
            app.on_core_event(&Event::Counts(Box::new(counts)), window, cx);
            assert!(
                app.sidebar.read(cx).unread_ids().contains(&dm_id),
                "DM with dm_count > 0 must show unread in sidebar"
            );
            assert_eq!(app.sidebar.read(cx).badge_count(), 2);
            assert!(
                crate::unreads::local_groups(&app.fixtures, std::slice::from_ref(&dm_id))
                    .iter()
                    .any(|g| g.channel == dm_id),
                "unread DM must appear in All Unreads"
            );

            // 2. Open the DM and simulate stale SQLite history (`newest = 100`, behind `latest = 200`):
            //    `mark_read` must advance cursor to `latest = 200` and sync `fixtures` + sidebar.
            app.select(dm_id.clone(), cx);
            app.mark_read(&dm_id, Ts::from("1700000100.000100"), cx);
            assert_eq!(
                app.ws
                    .counts
                    .get(&dm_id)
                    .and_then(|c| c.last_read.as_ref())
                    .map(Ts::as_str),
                Some("1700000200.000100")
            );
            assert!(
                !app.ws.counts.get(&dm_id).unwrap().is_unread(),
                "ws.counts must clear unread state on viewed DM"
            );
            assert_eq!(
                app.fixtures.last_read(&dm_id).map(Ts::as_str),
                Some("1700000200.000100"),
                "fixtures.last_read must advance so re-entering clears New divider"
            );

            // 3. Switch away from the DM: it must STAY read in sidebar, badge, and All Unreads.
            app.select(general_id.clone(), cx);
            assert!(
                !app.sidebar.read(cx).unread_ids().contains(&dm_id),
                "viewed DM must not become unread again after switching away"
            );
            assert_eq!(app.sidebar.read(cx).badge_count(), 0);
            assert!(
                crate::unreads::local_groups(&app.fixtures, std::slice::from_ref(&dm_id))
                    .is_empty(),
                "viewed DM must disappear from All Unreads"
            );

            // 4. Stale in-flight `client.counts` (same `latest = 200`) must NOT resurrect unreads.
            let stale_counts = ClientCounts {
                ims: vec![ConversationCounts {
                    id: dm_id.clone(),
                    last_read: Some(Ts::from("1700000100.000100")),
                    latest: Some(Ts::from("1700000200.000100")),
                    mention_count: 2,
                    dm_count: 2,
                    has_unreads: true,
                    extra: Default::default(),
                }],
                ..Default::default()
            };
            app.on_core_event(&Event::Counts(Box::new(stale_counts)), window, cx);
            assert!(
                !app.sidebar.read(cx).unread_ids().contains(&dm_id),
                "stale in-flight client.counts must not resurrect unread on already-viewed DM"
            );

            // 5. A new live DM arrives via RTM (`ts = 300`) while viewing `#general`:
            //    it must light up as unread again (clearing `sidebar.read`), and then viewing
            //    it must mark `300` read cleanly.
            let incoming = slackless_core::types::Message {
                ts: Ts::from("1700000300.000100"),
                user: Some(UserId::from("U0OTHER")),
                text: "hey there".to_owned(),
                ..Default::default()
            };
            app.on_core_event(
                &Event::MessagePosted {
                    channel: dm_id.clone(),
                    message: Box::new(incoming),
                },
                window,
                cx,
            );
            assert!(
                app.sidebar.read(cx).unread_ids().contains(&dm_id),
                "live incoming DM must show unread even after earlier mark_read"
            );
            assert_eq!(app.sidebar.read(cx).badge_count(), 1);

            // 6. An `im_marked` read marker from another device clears the unread DM cleanly.
            app.on_core_event(
                &Event::ReadMarker {
                    channel: dm_id.clone(),
                    ts: Ts::from("1700000300.000100"),
                },
                window,
                cx,
            );
            assert!(
                !app.sidebar.read(cx).unread_ids().contains(&dm_id),
                "Event::ReadMarker (im_marked) must clear unread DM"
            );
            assert_eq!(app.sidebar.read(cx).badge_count(), 0);
            assert_eq!(
                app.fixtures.last_read(&dm_id).map(Ts::as_str),
                Some("1700000300.000100")
            );
        });
        let _ = window.draw(cx);
        (general_id, dm_id)
    });
    assert_ne!(general_id, dm_id);
}

#[gpui::test]
fn native_huddle_dock_invite_banner_and_audio_preferences_work_end_to_end(
    cx: &mut gpui::TestAppContext,
) {
    cx.update(gpui_kit::init);
    cx.update(crate::theme::init);
    cx.update(|cx| cx.set_global(crate::zoom::Zoom::default()));
    let fixtures = Arc::new(fixtures::load());
    let general = ChannelId::from("C0GENERAL");
    let design = ChannelId::from("C0DESIGN");
    let inviter = fixtures
        .people()
        .find(|u| u.id != fixtures.self_user)
        .expect("other user in fixtures")
        .id
        .clone();

    let mounted: Rc<std::cell::RefCell<Option<gpui::Entity<App>>>> =
        Rc::new(std::cell::RefCell::new(None));
    let slot = mounted.clone();
    let win = cx.add_window(|window, cx| {
        let app = App::new(fixtures.clone(), CoreBridge::offline(), window, cx);
        *slot.borrow_mut() = Some(app.clone());
        gpui_kit::component::Root::new(app, window, cx)
    });
    let app = mounted.borrow_mut().take().unwrap();
    let mut cx = gpui::VisualTestContext::from_window(win.into(), cx);
    cx.run_until_parked();

    let _popout = cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            // 1. Start huddle in #general -> persistent sidebar mini-dock mounts.
            app.select(general.clone(), cx);
            app.start_huddle(window, cx);
            assert!(app.huddle_dock.is_some(), "sidebar mini-dock should mount");
            assert_eq!(
                app.huddle_session.as_ref().map(|s| &s.channel),
                Some(&general)
            );

            // 2. Switching channels keeps the mini-dock pinned in the sidebar.
            app.select(design.clone(), cx);
            assert!(
                app.huddle_dock.is_some(),
                "sidebar mini-dock must persist across channel switches"
            );

            // 3. Mute toggle updates session + shared HuddleState.
            let was_muted = app.huddle_session.as_ref().unwrap().muted;
            app.toggle_huddle_mute(cx);
            assert_eq!(app.huddle_session.as_ref().unwrap().muted, !was_muted);
            assert_eq!(
                app.huddle_state.as_ref().unwrap().read(cx).session().muted,
                !was_muted
            );

            // 4. Live speaking / RMS audio levels arrive on the dedicated HuddleMediaEvent lane.
            app.on_huddle_media_event(
                0,
                &HuddleMediaEvent::AudioLevels(slackless_core::huddle::HuddleAudioLevels {
                    local_rms: 0.25,
                    active_speakers: vec![(inviter.clone(), 0.72)],
                    muted_peers: Vec::new(),
                }),
                window,
                cx,
            );

            // 4b. Phase 2–4: video frames (camera & screen share) arrive on HuddleMediaEvent and
            // DATA_MESSAGE events (reactions, hand raise, topic, captions) arrive on Event::Huddle
            // -> HuddleState. The store converts frames, off the UI thread,
            // only while a huddle pop-out window shows video.
            let video_store = app.huddle_state.as_ref().unwrap().read(cx).video_store();
            let popout = video_store.update(cx, |vs, cx| vs.register_popout(cx));
            let frame = slackless_core::huddle::VideoFrame::from_bgra(4, 4, vec![180u8; 4 * 4 * 4]);
            app.on_huddle_media_event(
                0,
                &HuddleMediaEvent::VideoFrame {
                    tile: slackless_core::huddle::VideoTileKey::LocalCamera,
                    frame: frame.clone(),
                },
                window,
                cx,
            );
            app.on_huddle_media_event(
                0,
                &HuddleMediaEvent::VideoFrame {
                    tile: slackless_core::huddle::VideoTileKey::RemoteScreen(inviter.clone()),
                    frame,
                },
                window,
                cx,
            );
            app.on_core_event(
                &Event::Huddle(HuddleEvent::Data(
                    slackless_core::huddle::HuddleDataEvent::Reaction {
                        user: inviter.clone(),
                        emoji: "confetti".to_owned(),
                        kind: slackless_core::huddle::HuddleReactionKind::Effect,
                        emoji_url: None,
                        at_ms: 0,
                    },
                )),
                window,
                cx,
            );
            app.on_core_event(
                &Event::Huddle(HuddleEvent::Data(
                    slackless_core::huddle::HuddleDataEvent::HandRaise {
                        user: inviter.clone(),
                        raised: true,
                    },
                )),
                window,
                cx,
            );
            assert!(
                app.huddle_state
                    .as_ref()
                    .unwrap()
                    .read(cx)
                    .raised_hands()
                    .contains(&inviter),
                "HandRaise(true) must insert inviter into raised_hands"
            );
            app.on_core_event(
                &Event::Huddle(HuddleEvent::Data(
                    slackless_core::huddle::HuddleDataEvent::StickyEmoji {
                        user: inviter.clone(),
                        emoji: Some("coffee".to_owned()),
                    },
                )),
                window,
                cx,
            );
            app.on_core_event(
                &Event::Huddle(HuddleEvent::Data(
                    slackless_core::huddle::HuddleDataEvent::Draw {
                        user: inviter.clone(),
                        message: slackless_core::huddle::HuddleDrawMessage::ChangeHue {
                            item_id: inviter.to_string(),
                            hue: 135,
                        },
                        at_ms: 0,
                    },
                )),
                window,
                cx,
            );
            app.on_core_event(
                &Event::Huddle(HuddleEvent::Data(
                    slackless_core::huddle::HuddleDataEvent::Draw {
                        user: inviter.clone(),
                        message: slackless_core::huddle::HuddleDrawMessage::New {
                            item_id: inviter.to_string(),
                            segment: slackless_core::huddle::HuddleDrawSegment {
                                a: [0.1, 0.2],
                                b: [0.2, 0.3],
                                c: [0.3, 0.4],
                                d: [0.4, 0.5],
                            },
                        },
                        at_ms: 0,
                    },
                )),
                window,
                cx,
            );
            app.on_core_event(
                &Event::Huddle(HuddleEvent::Data(
                    slackless_core::huddle::HuddleDataEvent::Draw {
                        user: inviter.clone(),
                        message: slackless_core::huddle::HuddleDrawMessage::Position {
                            item_id: inviter.to_string(),
                            x: 0.4,
                            y: 0.5,
                        },
                        at_ms: 0,
                    },
                )),
                window,
                cx,
            );
            app.on_core_event(
                &Event::Huddle(HuddleEvent::Data(
                    slackless_core::huddle::HuddleDataEvent::Jukebox {
                        user: inviter.clone(),
                        song_key: Some("lofi".to_owned()),
                    },
                )),
                window,
                cx,
            );
            app.on_core_event(
                &Event::Huddle(HuddleEvent::Data(
                    slackless_core::huddle::HuddleDataEvent::Topic {
                        user: inviter.clone(),
                        topic: "Release readiness".to_owned(),
                    },
                )),
                window,
                cx,
            );
            app.on_core_event(
                &Event::Huddle(HuddleEvent::Data(
                    slackless_core::huddle::HuddleDataEvent::Caption {
                        user: inviter.clone(),
                        text: "Shipping full parity…".to_owned(),
                        is_partial: true,
                        at_ms: 0,
                        lang: Some("en".to_owned()),
                    },
                )),
                window,
                cx,
            );
            app.on_core_event(
                &Event::Huddle(HuddleEvent::Data(
                    slackless_core::huddle::HuddleDataEvent::Caption {
                        user: inviter.clone(),
                        text: "Shipping full parity today!".to_owned(),
                        is_partial: false,
                        at_ms: 0,
                        lang: Some("en".to_owned()),
                    },
                )),
                window,
                cx,
            );
            popout
        })
    });
    cx.run_until_parked();
    cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            let state = app.huddle_state.as_ref().unwrap().read(cx);
            let video_store = state.video_store();
            assert_eq!(video_store.read(cx).frames().len(), 2);
            assert!(
                !state.raised_hands().contains(&inviter),
                "non-hand StickyEmoji replaces inviter's raised hand"
            );
            assert_eq!(
                state.sticky_emojis().get(&inviter).map(String::as_str),
                Some("coffee")
            );
            assert_eq!(state.reactions().len(), 1);
            assert!(state.active_effect().is_some());
            assert_eq!(state.draw_strokes().len(), 1);
            assert_eq!(state.draw_strokes()[0].hue, 135);
            assert!(state.draw_cursors().contains_key(&inviter));
            assert_eq!(state.session().jukebox_song.as_deref(), Some("lofi"));
            assert_eq!(state.session().topic.as_deref(), Some("Release readiness"));
            // Partial caption updated in-place by final caption -> 1 row!
            assert_eq!(state.captions().len(), 1);
            assert_eq!(state.captions()[0].text, "Shipping full parity today!");
            assert!(!state.captions()[0].partial);
            app.on_huddle_media_event(
                0,
                &HuddleMediaEvent::VideoTileClosed(
                    slackless_core::huddle::VideoTileKey::LocalCamera,
                ),
                window,
                cx,
            );
            assert_eq!(video_store.read(cx).frames().len(), 1);
            // The ordered-stream copy of a closure (the one a full media lane cannot drop)
            // removes the tile too.
            app.on_core_event(
                &Event::Huddle(HuddleEvent::VideoTileClosed(
                    slackless_core::huddle::VideoTileKey::RemoteScreen(inviter.clone()),
                )),
                window,
                cx,
            );
            assert!(video_store.read(cx).frames().is_empty());

            // 5. Incoming DM huddle invite banner mounts and cancels cleanly.
            app.on_core_event(
                &Event::Huddle(HuddleEvent::Invite {
                    channel: design.clone(),
                    inviter: inviter.clone(),
                    call_id: "R0INVITE1".to_owned(),
                }),
                window,
                cx,
            );
            assert!(
                app.huddle_invite.is_some(),
                "incoming DM huddle invite should mount floating ring banner"
            );
            app.on_core_event(
                &Event::Huddle(HuddleEvent::InviteCancelled {
                    channel: Some(design.clone()),
                    call_id: None,
                }),
                window,
                cx,
            );
            assert!(
                app.huddle_invite.is_none(),
                "huddle_invite_cancel should dismiss floating ring banner"
            );

            // 6. Preferences -> Audio & video section renders and releases mic probe on exit.
            app.preferences
                .update(cx, |p, cx| p.show(Section::AudioVideo, cx));
        });
        let _ = window.draw(cx);
        app.update(cx, |app, cx| {
            app.preferences
                .update(cx, |p, cx| p.show(Section::Notifications, cx));
            // 7. Leaving clears session and unmounts sidebar mini-dock.
            app.leave_huddle(cx);
            assert!(app.huddle_dock.is_none());
            assert!(app.huddle_session.is_none());
        });
        let _ = window.draw(cx);
    });
}

#[gpui::test]
fn huddle_links_ask_before_joining_then_join_like_the_huddle_button(cx: &mut gpui::TestAppContext) {
    let (_root, app, cx) = mount_test_app(fixtures::load(), cx);
    let design = ChannelId::from("C0DESIGN");
    cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            app.preferences.update(cx, |p, cx| {
                let mut s = p.settings().clone();
                s.huddle_join_muted = true;
                p.load_settings(s, window, cx);
            });
            assert!(!window.has_active_dialog(cx));

            // 1. A huddle link (from the OS or in a message) only asks: nothing joins yet.
            assert!(app.handle_deep_link("slack://huddle?team=T0ACME&id=C0DESIGN", window, cx));
            assert_eq!(app.channel, design);
            assert!(
                window.has_active_dialog(cx),
                "a huddle link must ask before joining"
            );
            assert!(
                app.huddle_session.is_none(),
                "a huddle link must not join (microphone live) before the user confirms"
            );

            // 2. Join huddle joins as the huddle button does: Join muted applies.
            window.close_dialog(cx);
            app.start_huddle_in(design.clone(), window, cx);
            let session = app.huddle_session.as_ref().expect("a confirmed link joins");
            assert_eq!(session.channel, design);
            assert!(session.muted, "Join muted applies to a linked huddle");
            app.leave_huddle(cx);

            // 3. In a large channel, confirming still brings the huddle button's member warning.
            app.ws.member_counts.insert(design.clone(), 200);
            assert!(app.handle_deep_link(
                "https://app.slack.com/huddle/T0ACME/C0DESIGN",
                window,
                cx
            ));
            assert!(window.has_active_dialog(cx));
            assert!(app.huddle_session.is_none());
            window.close_dialog(cx);
            app.start_huddle_in(design.clone(), window, cx);
            assert!(
                window.has_active_dialog(cx),
                "the large-channel warning still applies to a linked huddle"
            );
            assert!(app.huddle_session.is_none());
        });
    });
}

#[gpui::test]
fn qa_image_viewer_keyboard_zoom_step_and_zero_subscription_leak(cx: &mut gpui::TestAppContext) {
    use gpui_kit::base::Root;
    use std::cell::RefCell;

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        theme::init(cx);
    });
    let mounted = Rc::new(RefCell::new(None));
    let slot = mounted.clone();
    let (_root, cx) = cx.add_window_view(move |window, cx| {
        let app = App::new(
            Arc::new(fixtures::load()),
            CoreBridge::offline(),
            window,
            cx,
        );
        *slot.borrow_mut() = Some(app.clone());
        Root::new(app, window, cx)
    });
    let app = mounted.borrow_mut().take().unwrap();
    cx.run_until_parked();
    cx.update(|window, cx| {
        let _ = window.draw(cx);
    });

    let baseline_subs = app.read_with(cx, |app, _| app._subscriptions.len());
    let sample_images = || {
        let img = |name: &str| ViewerImage {
            name: name.to_owned(),
            source: gpui::ImageSource::Image(Arc::new(gpui::Image::from_bytes(
                gpui::ImageFormat::Png,
                Vec::new(),
            ))),
            user: None,
            taken_at: None,
            download: None,
            media: crate::image_viewer::ViewerMedia::Image,
        };
        std::rc::Rc::new(vec![img("one.png"), img("two.png")])
    };

    cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            let ch = app.channel.clone();
            app.open_image_viewer(ch, sample_images(), 0, window, cx);
        });
        let _ = window.draw(cx);
    });
    assert_eq!(
        app.read_with(cx, |app, _| app._subscriptions.len()),
        baseline_subs,
        "opening ImageViewer must not append to App._subscriptions"
    );

    // Step forward/back, zoom in/out/reset, then close with Escape.
    cx.simulate_keystrokes("right");
    cx.run_until_parked();
    assert_eq!(
        app.read_with(cx, |app, cx| app
            .image_viewer
            .as_ref()
            .unwrap()
            .read(cx)
            .current_index()),
        1
    );

    let fit_zoom = app.read_with(cx, |app, cx| {
        app.image_viewer.as_ref().unwrap().read(cx).zoom_index()
    });
    cx.simulate_keystrokes("=");
    cx.run_until_parked();
    assert_eq!(
        app.read_with(cx, |app, cx| app
            .image_viewer
            .as_ref()
            .unwrap()
            .read(cx)
            .zoom_index()),
        fit_zoom + 1,
        "`=` should zoom in"
    );
    cx.simulate_keystrokes("0");
    cx.run_until_parked();
    assert_eq!(
        app.read_with(cx, |app, cx| app
            .image_viewer
            .as_ref()
            .unwrap()
            .read(cx)
            .zoom_index()),
        fit_zoom,
        "`0` should reset zoom to fit"
    );
    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    assert!(app.read_with(cx, |app, _| app.image_viewer.is_none()));
    assert!(app.read_with(cx, |app, _| app._viewer_sub.is_none()));

    // Video viewer shortcuts: `c` toggles transcript drawer while `cmd-c` does NOT intercept copy.
    let video_items = std::rc::Rc::new(vec![ViewerImage {
        name: "clip.mp4".into(),
        source: gpui::ImageSource::Image(Arc::new(gpui::Image::from_bytes(
            gpui::ImageFormat::Png,
            Vec::new(),
        ))),
        user: None,
        taken_at: None,
        download: None,
        media: crate::image_viewer::ViewerMedia::Video(crate::image_viewer::ViewerVideo {
            file_id: "F_KEY_VID".into(),
            url: "https://files.slack.com/pri/clip.mp4".into(),
            ext: "mp4".into(),
            duration_ms: Some(15_000),
            inline_transcript: Some("Sample spoken words.".into()),
            vtt_url: None,
        }),
    }]);
    cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            let ch = app.channel.clone();
            app.open_image_viewer(ch, video_items, 0, window, cx);
        });
        let _ = window.draw(cx);
    });
    assert!(!app.read_with(cx, |app, cx| {
        app.image_viewer
            .as_ref()
            .unwrap()
            .read(cx)
            .showing_transcript()
    }));
    cx.simulate_keystrokes("c");
    cx.run_until_parked();
    assert!(
        app.read_with(cx, |app, cx| app
            .image_viewer
            .as_ref()
            .unwrap()
            .read(cx)
            .showing_transcript()),
        "`c` must open the transcript drawer on a video"
    );
    let copy_combo = cx.update(|_, cx| crate::shortcuts::primary_key(cx, "c"));
    cx.simulate_keystrokes(&copy_combo);
    cx.run_until_parked();
    assert!(
        app.read_with(cx, |app, cx| app
            .image_viewer
            .as_ref()
            .unwrap()
            .read(cx)
            .showing_transcript()),
        "`cmd-c` must NOT toggle the transcript drawer so selected text copy still works"
    );
    cx.simulate_keystrokes("up");
    cx.simulate_keystrokes("down");
    cx.simulate_keystrokes("c");
    cx.run_until_parked();
    assert!(
        !app.read_with(cx, |app, cx| app
            .image_viewer
            .as_ref()
            .unwrap()
            .read(cx)
            .showing_transcript()),
        "second `c` must close the transcript drawer"
    );
    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    assert!(app.read_with(cx, |app, _| app.image_viewer.is_none()));

    // Floating mini-player / PiP dock renders cleanly when an inline video is playing off-screen.
    cx.update(|window, cx| {
        let ch = app.read(cx).channel.clone();
        crate::media::seed_inline_video_for_test(
            crate::media::InlineVideoMeta {
                file_id: "F_PIP_APP".into(),
                title: "standup-demo.mp4".into(),
                channel: Some(ch),
                message_ts: Some(slackless_core::types::Ts::from("1700000001.000100")),
                url: "https://files.slack.com/pri/standup-demo.mp4".into(),
                ext: "mp4".into(),
                duration_ms: Some(30_000),
                ..Default::default()
            },
            true,
            false,
            cx,
        );
        let win_id = window.window_handle().window_id();
        let _ = window.draw(cx);
        assert!(
            crate::media::active_pip_video(false, win_id, cx).is_some(),
            "floating mini-player dock should be active when inline video is off-screen"
        );
        // Switching workspaces cleanly stops any active inline video / PiP from the outgoing workspace.
        app.update(cx, |app, cx| app.switch_workspace(1, window, cx));
        assert!(
            crate::media::active_pip_video(false, win_id, cx).is_none(),
            "switching workspaces must stop outgoing inline video / PiP"
        );
    });
}

#[gpui::test]
fn qa_personal_todo_and_major_views_render_cleanly(cx: &mut gpui::TestAppContext) {
    use gpui_kit::base::Root;
    use std::cell::RefCell;

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        theme::init(cx);
    });
    let mounted = Rc::new(RefCell::new(None));
    let slot = mounted.clone();
    let (_root, cx) = cx.add_window_view(move |window, cx| {
        let app = App::new(
            Arc::new(fixtures::load()),
            CoreBridge::offline(),
            window,
            cx,
        );
        *slot.borrow_mut() = Some(app.clone());
        Root::new(app, window, cx)
    });
    let app = mounted.borrow_mut().take().unwrap();
    cx.run_until_parked();

    let initial_channel = app.read_with(cx, |app, _| app.channel.clone());

    cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            // Add a personal to-do and emit LaterEvent::Open with the sentinel channel:
            // App must ignore it rather than switching to a nonexistent `"TODO"` channel.
            app.open_later(cx);
            app.later.update(cx, |later, cx| {
                later.add_todo("Review QA checklist".into(), cx)
            });
        });
        let _ = window.draw(cx);

        app.update(cx, |app, cx| {
            // Walk every top-level view and draw each frame to catch layout/render regressions.
            app.open_unreads(window, cx);
        });
        let _ = window.draw(cx);

        app.update(cx, |app, cx| {
            app.open_threads(cx);
        });
        let _ = window.draw(cx);

        app.update(cx, |app, cx| {
            app.open_drafts(cx);
        });
        let _ = window.draw(cx);

        app.update(cx, |app, cx| {
            app.open_activity(window, cx);
        });
        let _ = window.draw(cx);

        app.update(cx, |app, cx| {
            app.open_directory(cx);
        });
        let _ = window.draw(cx);

        app.update(cx, |app, cx| {
            app.open_files(cx);
        });
        let _ = window.draw(cx);

        app.update(cx, |app, cx| {
            app.open_huddles(cx);
        });
        let _ = window.draw(cx);

        app.update(cx, |app, cx| {
            app.open_home(cx);
            assert_eq!(app.channel, initial_channel);

            // Populate Preferences -> Advanced with an available release + notes highlights.
            let info = crate::updater::ReleaseInfo {
                version: "2026.11.24-99".to_owned(),
                html_url: "https://github.com/ankarhem/slackless/releases/tag/2026.11.24-99"
                    .to_owned(),
                asset_name: "Slackless-2026.11.24-99-macos-arm64.app.tar.gz".to_owned(),
                download_url: "https://example.com/archive.tar.gz".to_owned(),
                sha256_url: Some("https://example.com/SHA256SUMS.txt".to_owned()),
                notes: vec![
                    "Add cross-workspace search".to_owned(),
                    "Keep scroll smooth over hover popovers".to_owned(),
                ],
                is_prerelease: false,
            };
            app.preferences.update(cx, |prefs, cx| {
                prefs.set_update_state(
                    crate::updater::UpdateState::Available(info.clone()),
                    Some(info),
                    cx,
                );
                prefs.show(Section::Advanced, cx);
            });
        });
        let _ = window.draw(cx);
    });
}

fn mount_test_app(
    fx: Fixtures,
    cx: &mut gpui::TestAppContext,
) -> (
    gpui::Entity<gpui_kit::base::Root>,
    gpui::Entity<App>,
    &mut gpui::VisualTestContext,
) {
    mount_app(fx, vec![CoreBridge::offline()], cx)
}

/// [`mount_test_app`] over `bridges`, one per workspace.
fn mount_app(
    fx: Fixtures,
    bridges: Vec<CoreBridge>,
    cx: &mut gpui::TestAppContext,
) -> (
    gpui::Entity<gpui_kit::base::Root>,
    gpui::Entity<App>,
    &mut gpui::VisualTestContext,
) {
    use gpui_kit::base::Root;
    use std::cell::RefCell;

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        theme::init(cx);
    });
    let mounted = Rc::new(RefCell::new(None));
    let slot = mounted.clone();
    let (root, cx) = cx.add_window_view(move |window, cx| {
        let app = App::new_multi(Arc::new(fx), bridges, window, cx);
        *slot.borrow_mut() = Some(app.clone());
        Root::new(app, window, cx)
    });
    let app = mounted.borrow_mut().take().unwrap();
    cx.run_until_parked();
    (root, app, cx)
}

/// A workspace signed in as `U0ME` over an in-memory store holding `channels` and `users`,
/// and that store.
fn memory_workspace(team: &str, channels: &[&str], users: &[User]) -> (CoreBridge, SharedStore) {
    let team_id = slackless_core::types::TeamId::from(team);
    let mut store = slackless_core::store::Store::open_in_memory().unwrap();
    let record = Team {
        id: team_id.clone(),
        name: team.to_owned(),
        ..Default::default()
    };
    store.upsert_team(&team_id, &record).unwrap();
    for id in channels {
        let channel = Conversation {
            id: ChannelId::from(*id),
            name: Some(id.to_lowercase()),
            is_channel: true,
            is_member: true,
            ..Default::default()
        };
        store.upsert_conversation(&team_id, &channel).unwrap();
    }
    store.upsert_users(&team_id, users).unwrap();
    let store: SharedStore = Arc::new(std::sync::Mutex::new(store));
    let session = slackless_core::auth::Session {
        team_id,
        user_id: UserId::from("U0ME"),
        workspace_url: format!("https://{}.slack.com", team.to_lowercase()),
        xoxc_token: String::new(),
        d_cookie: String::new(),
    };
    (CoreBridge::with_store(session, store.clone()), store)
}

#[gpui::test]
fn users_changed_patches_people_without_rereading_the_workspace(cx: &mut gpui::TestAppContext) {
    let person = |id: &str, status: &str| User {
        id: UserId::from(id),
        name: id.to_lowercase(),
        profile: slackless_core::types::Profile {
            status_text: Some(status.to_owned()),
            ..Default::default()
        },
        ..Default::default()
    };
    let (bridge, store) = memory_workspace(
        "T0ONE",
        &["C0GENERAL"],
        &[person("U0ME", ""), person("U0ALICE", "lunch")],
    );
    let fx = bridge.snapshot(&HashMap::new()).unwrap();
    let (_root, app, cx) = mount_app(fx, vec![bridge], cx);
    {
        let team = slackless_core::types::TeamId::from("T0ONE");
        let mut store = store.lock().unwrap();
        // Alice's status moves and a stranger is resolved, while a channel lands unannounced:
        // only a re-read of the whole workspace would show it.
        let people = [person("U0ALICE", "in a meeting"), person("U0EXT", "")];
        store.upsert_users(&team, &people).unwrap();
        let channel = Conversation {
            id: ChannelId::from("C0NEW"),
            is_channel: true,
            is_member: true,
            ..Default::default()
        };
        store.upsert_conversation(&team, &channel).unwrap();
    }
    cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            let changed = vec![UserId::from("U0ALICE"), UserId::from("U0EXT")];
            app.on_core_event(&Event::UsersChanged(changed), window, cx);
        })
    });
    // The debounced read lands.
    cx.executor().advance_clock(RELOAD_DEBOUNCE);
    cx.run_until_parked();
    cx.update(|_, cx| {
        let fixtures = &app.read(cx).fixtures;
        let status = |id: &str| {
            fixtures
                .user(&UserId::from(id))
                .and_then(|user| user.profile.status_text.as_deref())
        };
        assert_eq!(status("U0ALICE"), Some("in a meeting"));
        assert_eq!(status("U0EXT"), Some(""), "a newly stored person is added");
        assert_eq!(status("U0ME"), Some(""));
        assert!(
            fixtures
                .conversation(&ChannelId::from("C0GENERAL"))
                .is_some(),
            "the rest of the snapshot is kept"
        );
        assert!(
            fixtures.conversation(&ChannelId::from("C0NEW")).is_none(),
            "a people change must not re-read the whole workspace"
        );
    });
}

#[gpui::test]
fn first_workspace_visit_reads_its_snapshot_off_the_ui_thread_and_drops_a_stale_one(
    cx: &mut gpui::TestAppContext,
) {
    let me = User {
        id: UserId::from("U0ME"),
        ..Default::default()
    };
    let (one, _) = memory_workspace("T0ONE", &["C0ONE"], std::slice::from_ref(&me));
    let (two, _) = memory_workspace("T0TWO", &["C0TWO"], std::slice::from_ref(&me));
    let mut fx = one.snapshot(&HashMap::new()).unwrap();
    fx.set_rail_workspaces(vec![
        one.team_summary().unwrap(),
        two.team_summary().unwrap(),
    ]);
    let (_root, app, cx) = mount_app(fx, vec![one, two], cx);
    let switch = |cx: &mut gpui::VisualTestContext, index: usize| {
        cx.update(|window, cx| app.update(cx, |app, cx| app.switch_workspace(index, window, cx)));
    };
    let shows = |cx: &mut gpui::VisualTestContext, id: &str| {
        cx.update(|_, cx| {
            app.read(cx)
                .fixtures
                .conversation(&ChannelId::from(id))
                .is_some()
        })
    };

    // The first visit paints at once: its snapshot is not read on the UI thread.
    switch(cx, 1);
    assert!(!shows(cx, "C0TWO"));
    // Leaving before it lands drops it: the workspace switched back to keeps its own.
    switch(cx, 0);
    cx.executor().advance_clock(RELOAD_DEBOUNCE);
    cx.run_until_parked();
    assert!(shows(cx, "C0ONE"));
    assert!(!shows(cx, "C0TWO"));
    // Coming back resumes the read.
    switch(cx, 1);
    cx.executor().advance_clock(RELOAD_DEBOUNCE);
    cx.run_until_parked();
    assert!(shows(cx, "C0TWO"));
    assert!(!shows(cx, "C0ONE"));
}

#[gpui::test]
fn should_notify_and_system_notification_dedup_cover_all_rules(cx: &mut gpui::TestAppContext) {
    let mut fx = fixtures::load();
    let me = fx.self_user.clone();
    let peer = fx
        .people()
        .find(|u| u.id != me && !u.is_bot)
        .expect("peer user")
        .id
        .clone();
    let eng = ChannelId::from("C0ENG");
    let general = ChannelId::from("C0GENERAL");
    let dm = fx.dms[0].id.clone();
    fx.notify_levels
        .insert(eng.clone(), NotifyLevel::Everything);
    fx.notify_levels.insert(general.clone(), NotifyLevel::Muted);

    let (root, app, cx) = mount_test_app(fx, cx);
    cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            // Ensure app is viewing a different channel than eng/general/dm.
            app.select(ChannelId::from("C0DESIGN"), cx);

            let plain_msg = |user: &UserId, text: &str| Message {
                ts: Ts::from("1700000100.000100"),
                user: Some(user.clone()),
                text: text.to_owned(),
                ..Default::default()
            };

            // 1. Desktop notifications disabled -> never notifies.
            app.preferences.update(cx, |p, cx| {
                let mut s = p.settings().clone();
                s.desktop_notifications = false;
                p.load_settings(s, window, cx);
            });
            assert!(!app.should_notify(&dm, &plain_msg(&peer, "hi"), window, cx));

            // Re-enable desktop notifications with global notify_level = 1 (Mentions) and disable
            // the 9-18 quiet-hours schedule so the test is deterministic at any hour of day.
            app.preferences.update(cx, |p, cx| {
                let mut s = p.settings().clone();
                s.desktop_notifications = true;
                s.schedule_enabled = false;
                s.notify_level = 1;
                p.load_settings(s, window, cx);
            });

            // 2. Own message never notifies.
            assert!(!app.should_notify(&dm, &plain_msg(&me, "my own msg"), window, cx));

            // 3. Per-channel NotifyLevel::Everything overrides global Mentions (1) and Nothing (2).
            assert!(
                app.should_notify(&eng, &plain_msg(&peer, "regular update"), window, cx),
                "per-channel Everything must notify even under global Mentions"
            );
            app.preferences.update(cx, |p, cx| {
                let mut s = p.settings().clone();
                s.notify_level = 2;
                p.load_settings(s, window, cx);
            });
            assert!(
                app.should_notify(&eng, &plain_msg(&peer, "regular update"), window, cx),
                "per-channel Everything must notify even under global Nothing"
            );
            assert!(
                !app.should_notify(
                    &ChannelId::from("C0RANDOM"),
                    &plain_msg(&peer, &format!("hi <@{me}>")),
                    window,
                    cx
                ),
                "global Nothing suppresses channels without override"
            );

            // 4. Muted channel suppresses normal messages and mentions unless breakthrough.
            app.preferences.update(cx, |p, cx| {
                let mut s = p.settings().clone();
                s.notify_level = 0; // All
                p.load_settings(s, window, cx);
            });
            assert!(!app.should_notify(&general, &plain_msg(&peer, "muted"), window, cx));

            // 5. DND / Focus mode blocks normal DMs, but VIP and urgent DM override break through
            //    (including muted channels).
            app.ws.self_state.paused_until = Some(crate::messages::now_secs() + 3600);
            assert!(!app.should_notify(&dm, &plain_msg(&peer, "normal dm"), window, cx));

            app.preferences.update(cx, |p, cx| {
                let mut s = p.settings().clone();
                s.urgent_dm_override = true;
                p.load_settings(s, window, cx);
            });
            assert!(
                app.should_notify(&dm, &plain_msg(&peer, "[URGENT] prod down"), window, cx),
                "urgent DM breaks through DND"
            );

            app.preferences.update(cx, |p, cx| {
                let mut s = p.settings().clone();
                s.urgent_dm_override = false;
                s.vip_users = peer.as_str().to_owned();
                p.load_settings(s, window, cx);
            });
            assert!(
                app.should_notify(&general, &plain_msg(&peer, "vip ping"), window, cx),
                "VIP sender breaks through DND and muted channel"
            );

            // Clear DND + VIP for remaining checks.
            app.ws.self_state.paused_until = None;
            app.preferences.update(cx, |p, cx| {
                let mut s = p.settings().clone();
                s.vip_users.clear();
                s.notify_level = 0;
                s.thread_replies = true;
                p.load_settings(s, window, cx);
            });

            // 6. On-screen suppression when window is active.
            window.activate_window();
            app.select(eng.clone(), cx);
            if window.is_window_active() {
                assert!(
                    !app.should_notify(&eng, &plain_msg(&peer, "on screen"), window, cx),
                    "active channel on screen must not notify"
                );
            }
            app.select(ChannelId::from("C0DESIGN"), cx);

            // 7. Thread reply rules: parent_user_id == me notifies when thread_replies=true,
            //    non-parent reply suppressed unless channel is in follow_all_threads_channels.
            let mut reply_to_me = plain_msg(&peer, "following up");
            reply_to_me.thread_ts = Some(Ts::from("1700000001.000100"));
            reply_to_me.parent_user_id = Some(me.clone());
            assert!(app.should_notify(&eng, &reply_to_me, window, cx));

            let mut reply_to_other = reply_to_me.clone();
            reply_to_other.parent_user_id = Some(peer.clone());
            assert!(!app.should_notify(&eng, &reply_to_other, window, cx));

            app.preferences.update(cx, |p, cx| {
                let mut s = p.settings().clone();
                s.follow_all_threads_channels = vec![eng.to_string()];
                p.load_settings(s, window, cx);
            });
            assert!(app.should_notify(&eng, &reply_to_other, window, cx));

            // 8. system_notification_kind 60s duplicate-tag dedup.
            app.recent_notified_tags.clear();
            app.system_notification_kind("msg:C0ENG:1.1", "T", "B", false, cx);
            assert_eq!(app.recent_notified_tags.len(), 1);
            app.system_notification_kind("msg:C0ENG:1.1", "T", "B", false, cx);
            assert_eq!(
                app.recent_notified_tags.len(),
                1,
                "duplicate tag within 60s must be ignored"
            );
            app.system_notification_kind("msg:C0ENG:1.2", "T", "B", false, cx);
            assert_eq!(app.recent_notified_tags.len(), 2);

            // 9. A DM this very message opens, which the snapshot does not hold yet, notifies as
            //    a DM under Mentions: its banner posts.
            app.preferences.update(cx, |p, cx| {
                let mut s = p.settings().clone();
                s.notify_level = 1;
                p.load_settings(s, window, cx);
            });
            let new_dm = ChannelId::from("D0NEW");
            let opener = plain_msg(&peer, "hi");
            app.message_posted(&new_dm, &opener, window, cx);
            let tag = format!("ws:{}:msg:{new_dm}:{}", app.workspace, opener.ts);
            assert!(
                app.recent_notified_tags.iter().any(|(t, _)| *t == tag),
                "a new DM's first message posts its banner"
            );
        });
    });
    drop(root);
}

/// The header's star stars and unstars the open conversation, as Slack's does.
#[gpui::test]
fn the_header_star_toggles_the_open_conversation(cx: &mut gpui::TestAppContext) {
    let (_root, app, cx) = mount_test_app(fixtures::load(), cx);
    let eng = ChannelId::from("C0ENG");
    cx.update(|_, cx| app.update(cx, |app, cx| app.select(eng.clone(), cx)));
    let starred = |cx: &mut gpui::VisualTestContext| {
        cx.update(|window, cx| {
            let _ = window.draw(cx);
            app.read(cx).sidebar.read(cx).is_starred(&eng)
        })
    };
    let before = starred(cx);
    for expected in [!before, before] {
        let star = cx
            .debug_bounds("hdr-star")
            .expect("the header star")
            .center();
        cx.simulate_click(star, gpui::Modifiers::default());
        cx.run_until_parked();
        assert_eq!(starred(cx), expected);
    }
}

/// `Cmd+J`, like Slack's, lands on the oldest unread message of the open conversation and never
/// opens another one, even when nothing in it is unread.
#[gpui::test]
fn jump_to_unread_never_leaves_the_open_conversation(cx: &mut gpui::TestAppContext) {
    let fx = fixtures::load();
    let ids: Vec<ChannelId> = (fx.channels.iter().chain(&fx.dms))
        .map(|c| c.id.clone())
        .collect();
    let (_root, app, cx) = mount_test_app(fx, cx);
    for id in ids {
        let (opened, after) = cx.update(|_, cx| {
            app.update(cx, |app, cx| {
                app.select(id.clone(), cx);
                let opened = app.channel.clone();
                app.jump_to_unread(cx);
                (opened, app.channel.clone())
            })
        });
        assert_eq!(after, opened, "Cmd+J in {id} opened another conversation");
    }
}

/// Activity takes the keyboard focus while shown; leaving it hands the focus back to the app,
/// or every app shortcut would be dispatched from a view that is no longer drawn.
#[gpui::test]
fn leaving_activity_hands_the_focus_back_to_the_app(cx: &mut gpui::TestAppContext) {
    let fx = fixtures::load();
    let channel = fx.channels[0].id.clone();
    let (_root, app, cx) = mount_test_app(fx, cx);
    let on_activity = cx.update(|window, cx| {
        app.update(cx, |app, cx| app.open_activity(window, cx));
        let _ = window.draw(cx);
        let feed = app.read(cx).activity.read(cx).focus_handle(cx);
        feed.contains_focused(window, cx)
    });
    assert!(on_activity, "Activity should hold the focus while shown");
    let back = cx.update(|window, cx| {
        app.update(cx, |app, cx| app.select(channel, cx));
        let _ = window.draw(cx);
        app.read(cx).focus.is_focused(window)
    });
    assert!(
        back,
        "the app should hold the focus again after leaving Activity"
    );
}

/// Like Slack, the window is titled after a full-page view (Activity, Files) while it is
/// shown, and after the conversation again once one is opened.
#[gpui::test]
fn the_window_title_names_the_shown_page(cx: &mut gpui::TestAppContext) {
    let fx = fixtures::load();
    let channel = fx.channels[0].id.clone();
    let (_root, app, cx) = mount_test_app(fx, cx);
    cx.update(|window, cx| app.update(cx, |app, cx| app.open_activity(window, cx)));
    let activity = cx.update(|window, cx| {
        let _ = window.draw(cx);
        app.read(cx).window_title.clone()
    });
    assert!(activity.starts_with("Activity - "), "{activity}");
    cx.update(|_, cx| app.update(cx, |app, cx| app.open_files(cx)));
    let files = cx.update(|window, cx| {
        let _ = window.draw(cx);
        app.read(cx).window_title.clone()
    });
    assert!(files.starts_with("Files - "), "{files}");
    cx.update(|_, cx| app.update(cx, |app, cx| app.open_threads(cx)));
    let threads = cx.update(|window, cx| {
        let _ = window.draw(cx);
        app.read(cx).window_title.clone()
    });
    assert!(threads.starts_with("Threads - "), "{threads}");
    for (open, expected) in [
        (0usize, "Unread Messages - "),
        (1, "Huddles - "),
        (2, "Drafts & sent - "),
        (3, "To-dos - "),
        (4, "New message - "),
        (5, "Search Results - "),
        (6, "Saved - "),
        (7, "Agents & tools - "),
        (8, "Home - "),
    ] {
        cx.update(|window, cx| {
            app.update(cx, |app, cx| match open {
                0 => app.open_unreads(window, cx),
                1 => app.open_huddles(cx),
                2 => app.open_drafts(cx),
                3 => app.open_later(cx),
                4 => app.open_compose("", window, cx),
                5 => app.run_message_search("deploy".to_owned(), cx),
                6 => app.open_saved(cx),
                7 => app.open_tools(cx),
                _ => app.open_directory(cx),
            });
        });
        let title = cx.update(|window, cx| {
            let _ = window.draw(cx);
            app.read(cx).window_title.clone()
        });
        assert!(title.starts_with(expected), "{expected}: {title}");
    }
    cx.update(|_, cx| app.update(cx, |app, cx| app.open_later(cx)));
    let todos = cx.update(|_, cx| app.read(cx).window_title.clone());
    assert!(todos.starts_with("To-dos - "), "{todos}");
    cx.update(|_, cx| app.update(cx, |app, cx| app.open_saved(cx)));
    let saved = cx.update(|_, cx| app.read(cx).window_title.clone());
    assert!(saved.starts_with("Saved - "), "{saved}");
    cx.update(|_, cx| app.update(cx, |app, cx| app.open_later(cx)));
    let todos = cx.update(|_, cx| app.read(cx).window_title.clone());
    assert!(todos.starts_with("To-dos - "), "{todos}");
    cx.update(|_, cx| app.update(cx, |app, cx| app.select(channel, cx)));
    let conversation = cx.update(|window, cx| {
        let _ = window.draw(cx);
        app.read(cx).window_title.clone()
    });
    assert!(conversation.contains(" (Channel) - "), "{conversation}");
}

/// Back and Forward replay the Later page under the title it had when visited: the Saved
/// row's page reads "Saved", the rail's To-dos reads "To-dos".
#[gpui::test]
fn later_history_restores_the_saved_and_todos_titles(cx: &mut gpui::TestAppContext) {
    let fx = fixtures::load();
    let (_root, app, cx) = mount_test_app(fx, cx);
    cx.update(|_, cx| app.update(cx, |app, cx| app.open_saved(cx)));
    cx.update(|_, cx| app.update(cx, |app, cx| app.open_later(cx)));
    cx.update(|window, cx| app.update(cx, |app, cx| app.go_back(window, cx)));
    let saved = cx.update(|_, cx| app.read(cx).window_title.clone());
    assert!(saved.starts_with("Saved - "), "{saved}");
    cx.update(|window, cx| app.update(cx, |app, cx| app.go_forward(window, cx)));
    let todos = cx.update(|_, cx| app.read(cx).window_title.clone());
    assert!(todos.starts_with("To-dos - "), "{todos}");
}

/// Sending a message brings the conversation back to its newest message, as in Slack, even
/// when the reader had scrolled up through history.
#[gpui::test]
fn sending_brings_the_conversation_back_to_its_newest_message(cx: &mut gpui::TestAppContext) {
    use slackless_core::types::{Message, Ts, UserId};

    let (_root, app, cx) = mount_test_app(fixtures::load(), cx);
    let eng = ChannelId::from("C0ENG");
    let first = Ts::from("1700100000.000100");
    let list = cx.update(|window, cx| {
        app.update(cx, |app, cx| app.select(eng.clone(), cx));
        let list = app.read(cx).messages.clone();
        list.update(cx, |list, cx| {
            for i in 0..60 {
                let message = Message {
                    ts: Ts::from(format!("{}.000100", 1_700_100_000 + i)),
                    user: Some(UserId::from("U0ALICE")),
                    text: format!("filler {i}"),
                    ..Default::default()
                };
                list.append(eng.clone(), message, cx);
            }
        });
        let _ = window.draw(cx);
        list.update(cx, |list, cx| list.reveal(&first, cx));
        let _ = window.draw(cx);
        list
    });
    let shows_latest = |cx: &mut gpui::VisualTestContext| {
        cx.update(|window, cx| {
            let _ = window.draw(cx);
            list.read(cx).shows_latest(cx)
        })
    };
    assert!(!shows_latest(cx), "scrolled up to the first filler");
    cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            app.submit(
                messaging::OutgoingMessage {
                    workspace: app.workspace,
                    channel: eng.clone(),
                    thread_ts: None,
                    broadcast: false,
                    content: slackless_core::api::MessageContent::plain("hello"),
                    files: None,
                    origin: messaging::OutgoingOrigin::MainComposer,
                },
                window,
                cx,
            )
        });
    });
    assert!(shows_latest(cx), "sending shows the newest message");
}

/// Someone's typing indicator lasts [`TYPING_TTL`] after their last announcement, as in Slack:
/// a fresh announcement extends it, silence ends it.
#[gpui::test]
fn a_typing_indicator_lasts_until_the_last_announcement_runs_out(cx: &mut gpui::TestAppContext) {
    let mut fx = fixtures::load();
    fx.sample = false;
    let peer = (fx.people())
        .find(|u| u.id != fx.self_user && !u.is_bot)
        .unwrap()
        .id
        .clone();
    let eng = ChannelId::from("C0ENG");
    let key = (eng.clone(), None);
    let (_root, app, cx) = mount_test_app(fx, cx);
    let almost = TYPING_TTL - std::time::Duration::from_millis(1);
    let announce = |cx: &mut gpui::VisualTestContext| {
        cx.update(|_, cx| app.update(cx, |app, cx| app.someone_typing(&eng, &peer, None, cx)));
    };
    let typing = |cx: &mut gpui::VisualTestContext| {
        cx.run_until_parked();
        cx.update(|_, cx| app.read(cx).typing.contains_key(&key))
    };

    announce(cx);
    cx.executor().advance_clock(almost);
    assert!(
        typing(cx),
        "still typing just before the announcement runs out"
    );
    announce(cx);
    cx.executor().advance_clock(almost);
    assert!(typing(cx), "a fresh announcement extends it");
    cx.executor()
        .advance_clock(std::time::Duration::from_millis(2));
    assert!(!typing(cx), "silence ends it");
}

#[gpui::test]
fn message_posted_typing_cleanup_thread_reply_rules_and_multi_workspace_sync_badge(
    cx: &mut gpui::TestAppContext,
) {
    let mut fx = fixtures::load();
    fx.sample = false;
    fx.messages.clear();
    fx.counts.clear();
    let peer = fx
        .people()
        .find(|u| u.id != fx.self_user && !u.is_bot)
        .unwrap()
        .id
        .clone();
    let me = fx.self_user.clone();
    let general = ChannelId::from("C0GENERAL");
    let eng = ChannelId::from("C0ENG");
    let dm = fx.dms[0].id.clone();

    let (root, app, cx) = mount_test_app(fx, cx);
    cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            app.select(general.clone(), cx);
            app.sidebar.update(cx, |s, cx| s.set_activity_unread(0, cx));

            // 1. Typing indicator clears when author posts a message in that channel.
            app.someone_typing(&eng, &peer, None, cx);
            assert!(app.typing.contains_key(&(eng.clone(), None)));
            let msg = Message {
                ts: Ts::from("1700000100.000100"),
                user: Some(peer.clone()),
                text: format!("ping <@{me}>"),
                ..Default::default()
            };
            app.message_posted(&eng, &msg, window, cx);
            assert!(
                !app.typing.contains_key(&(eng.clone(), None)),
                "posting clears sender typing indicator"
            );
            let eng_counts = app.ws.counts.get(&eng).expect("counts updated");
            assert!(eng_counts.has_unreads);
            assert_eq!(eng_counts.mention_count, 1);

            // 2. Non-broadcast thread reply does NOT bump channel unread/mention counts,
            //    while ThreadBroadcast DOES.
            let plain_reply = Message {
                ts: Ts::from("1700000105.000100"),
                thread_ts: Some(Ts::from("1700000100.000100")),
                user: Some(peer.clone()),
                text: format!("quiet reply <@{me}>"),
                ..Default::default()
            };
            app.message_posted(&eng, &plain_reply, window, cx);
            assert_eq!(app.ws.counts.get(&eng).unwrap().mention_count, 1);

            let broadcast_reply = Message {
                ts: Ts::from("1700000110.000100"),
                thread_ts: Some(Ts::from("1700000100.000100")),
                subtype: Some(slackless_core::types::MessageSubtype::ThreadBroadcast),
                user: Some(peer.clone()),
                text: format!("also to channel <@{me}>"),
                ..Default::default()
            };
            app.message_posted(&eng, &broadcast_reply, window, cx);
            assert_eq!(app.ws.counts.get(&eng).unwrap().mention_count, 2);

            // 3. Incoming DM bumps dm_count and mention_count.
            let dm_msg = Message {
                ts: Ts::from("1700000120.000100"),
                user: Some(peer.clone()),
                text: "hey".into(),
                ..Default::default()
            };
            app.message_posted(&dm, &dm_msg, window, cx);
            let dm_counts = app.ws.counts.get(&dm).expect("dm counts");
            assert_eq!(dm_counts.dm_count, 1);
            assert_eq!(dm_counts.mention_count, 1);

            // 4. Multi-workspace sync_badge aggregates the active workspace with the background
            // ones' DM counts and Activity unreads (without double-counting channel mentions).
            assert!(app.slots.len() >= 2, "the sample has several workspaces");
            app.slots[1].state.counts.insert(
                ChannelId::from("C_BG"),
                ConversationCounts {
                    id: ChannelId::from("C_BG"),
                    has_unreads: true,
                    mention_count: 3,
                    ..Default::default()
                },
            );
            app.slots[1].state.counts.insert(
                ChannelId::from("D_BG"),
                ConversationCounts {
                    id: ChannelId::from("D_BG"),
                    has_unreads: true,
                    dm_count: 3,
                    ..Default::default()
                },
            );
            app.slots[1].activity_unread = 2;

            app.sync_badge(cx);
            // Active sidebar has 1 unread DM (count=1) + bg workspace has 3 DM unreads + 2 activity = 6
            // (C_BG's 3 channel mentions are already represented in activity_unread, not double-counted).
            assert_eq!(app.badge, Some(6));
            assert_eq!(app.badge_label, Some(Some("6".to_owned())));

            // Clearing mentions while leaving channel unread + badge_on_unreads = true shows bullet.
            app.slots[1].state.counts.clear();
            app.slots[1].activity_unread = 0;
            app.mark_read(&dm, Ts::from("1700000120.000100"), cx);
            app.preferences.update(cx, |p, cx| {
                let mut s = p.settings().clone();
                s.show_dock_badge = true;
                s.badge_on_unreads = true;
                p.load_settings(s, window, cx);
            });
            app.sync_badge(cx);
            assert_eq!(app.badge, Some(0));
            assert_eq!(app.badge_label, Some(Some("\u{2022}".to_owned())));

            // Disabling show_dock_badge clears label completely.
            app.preferences.update(cx, |p, cx| {
                let mut s = p.settings().clone();
                s.show_dock_badge = false;
                p.load_settings(s, window, cx);
            });
            app.sync_badge(cx);
            assert_eq!(app.badge, Some(0));
            assert_eq!(app.badge_label, Some(None));
        });
    });
    drop(root);
}

#[gpui::test]
fn run_slash_broadcast_confirmation_and_draft_persistence_across_channels(
    cx: &mut gpui::TestAppContext,
) {
    let mut fx = fixtures::load();
    // Give C0GENERAL >= 6 members and C0RANDOM < 6 members so we test both sides of threshold.
    for ch in &mut fx.channels {
        if ch.id.as_str() == "C0GENERAL" {
            ch.num_members = Some(10);
        } else if ch.id.as_str() == "C0RANDOM" {
            ch.num_members = Some(3);
        }
    }
    let dm = fx.dms[0].id.clone();

    let (root, app, cx) = mount_test_app(fx, cx);
    cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            // 1. Slash commands: /shrug, /away, /status clear, /dnd 30m, /dnd off, invalid /dnd.
            app.select(ChannelId::from("C0RANDOM"), cx);
            let before_count = app.messages.read(cx).message_count_for_test(cx);
            let shrug = crate::slash::parse("/shrug nice").unwrap();
            app.run_slash(&shrug, None, window, cx);
            assert_eq!(
                app.messages.read(cx).message_count_for_test(cx),
                before_count + 1
            );
            assert!(
                app.messages
                    .read(cx)
                    .last_message_text_for_test(cx)
                    .unwrap()
                    .ends_with(SHRUG)
            );

            assert!(!app.ws.self_state.away);
            app.run_slash(&crate::slash::parse("/away").unwrap(), None, window, cx);
            assert!(app.ws.self_state.away);
            app.run_slash(&crate::slash::parse("/away").unwrap(), None, window, cx);
            assert!(!app.ws.self_state.away);

            app.ws.self_state.set_status(Some(crate::status::UserStatus {
                emoji: "coffee".into(),
                text: "Break".into(),
                clear_after: 0,
                pause: false,
                expiration: None,
                source: crate::status::StatusSource::Manual,
            }));
            app.run_slash(
                &crate::slash::parse("/status clear").unwrap(),
                None,
                window,
                cx,
            );
            assert!(app.ws.self_state.status.is_none());

            app.run_slash(&crate::slash::parse("/dnd 30m").unwrap(), None, window, cx);
            assert!(app.ws.self_state.paused_until.is_some());
            let prev_until = app.ws.self_state.paused_until;
            app.run_slash(
                &crate::slash::parse("/dnd invalid_arg").unwrap(),
                None,
                window,
                cx,
            );
            assert_eq!(
                app.ws.self_state.paused_until, prev_until,
                "invalid /dnd usage leaves pause state unchanged"
            );
            app.run_slash(&crate::slash::parse("/dnd off").unwrap(), None, window, cx);
            assert!(app.ws.self_state.paused_until.is_none());

            // 2. Broadcast confirmation threshold: >= 6 members prompts instead of sending immediately;
            //    < 6 members and DMs send directly.
            let broadcast = crate::composer::content_of("<!here> attention", &app.fixtures);

            app.select(ChannelId::from("C0GENERAL"), cx);
            let gen_before = app.messages.read(cx).message_count_for_test(cx);
            app.send(broadcast.clone(), window, cx);
            assert_eq!(
                app.messages.read(cx).message_count_for_test(cx),
                gen_before,
                "channel with >= 6 members must open confirmation dialog instead of sending immediately"
            );
            window.close_dialog(cx);

            app.select(ChannelId::from("C0RANDOM"), cx);
            let rand_before = app.messages.read(cx).message_count_for_test(cx);
            app.send(broadcast.clone(), window, cx);
            assert_eq!(
                app.messages.read(cx).message_count_for_test(cx),
                rand_before + 1,
                "channel with < 6 members sends directly"
            );

            app.select(dm.clone(), cx);
            let dm_before = app.messages.read(cx).message_count_for_test(cx);
            app.send(broadcast, window, cx);
            assert_eq!(
                app.messages.read(cx).message_count_for_test(cx),
                dm_before + 1,
                "DM with @here sends directly without threshold prompt"
            );

            // 3. save_draft / load_draft across channel switches.
            app.select(ChannelId::from("C0ENG"), cx);
            app.composer
                .update(cx, |c, cx| c.load_draft("draft for eng", cx));
            app.save_draft(cx);
            assert_eq!(app.drafts.read(cx).draft_count(), 1);

            app.select(ChannelId::from("C0DESIGN"), cx);
            assert_eq!(app.composer.read(cx).text(), "");
            app.composer
                .update(cx, |c, cx| c.load_draft("draft for design", cx));
            app.select(ChannelId::from("C0ENG"), cx);
            assert_eq!(app.composer.read(cx).text(), "draft for eng");
            assert_eq!(app.drafts.read(cx).draft_count(), 2);

            // Clearing draft removes it from DraftsView.
            app.composer.update(cx, |c, cx| c.load_draft("", cx));
            app.save_draft(cx);
            assert_eq!(app.drafts.read(cx).draft_count(), 1);
        });
    });
    drop(root);
}

#[gpui::test]
fn deep_links_permalinks_workspace_switch_focus_leave_and_hover_card_lifecycle(
    cx: &mut gpui::TestAppContext,
) {
    let fx = fixtures::load();
    let team_id = fx.rail_workspaces()[0].id.clone();
    let peer = fx
        .people()
        .find(|u| u.id != fx.self_user && !u.is_bot)
        .unwrap()
        .id
        .clone();
    let eng_thread_ts = fx
        .messages
        .get(&ChannelId::from("C0ENG"))
        .and_then(|msgs| msgs.iter().find(|m| m.reply_count.unwrap_or(0) > 0))
        .map(|m| m.ts.clone())
        .expect("C0ENG has thread root");

    let (root, app, cx) = mount_test_app(fx, cx);
    cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            // 1. handle_deep_link variants
            assert!(app.handle_deep_link(
                &format!("slack://channel?team={team_id}&id=C0ENG"),
                window,
                cx
            ));
            assert_eq!(app.channel, ChannelId::from("C0ENG"));

            assert!(app.handle_deep_link(
                &format!("slack://user?team={team_id}&id={peer}"),
                window,
                cx
            ));
            assert!(app.right_pane.is_profile());

            assert!(app.handle_deep_link(
                &format!("slack://open?team={team_id}&id=C0DESIGN"),
                window,
                cx
            ));
            assert_eq!(app.channel, ChannelId::from("C0DESIGN"));

            assert!(app.handle_deep_link(
                &format!("https://app.slack.com/client/{team_id}/C0ENG/thread/C0ENG-1700000001.000100?thread_ts={eng_thread_ts}"),
                window,
                cx
            ));
            assert_eq!(app.channel, ChannelId::from("C0ENG"));
            assert!(app.right_pane.is_thread());
            app.close_thread(cx);

            assert!(app.handle_deep_link(
                &format!("https://app.slack.com/client/{team_id}/C0GENERAL"),
                window,
                cx
            ));
            assert_eq!(app.channel, ChannelId::from("C0GENERAL"));

            assert!(!app.handle_deep_link("https://example.com/not-slack", window, cx));
            // An unknown channel stays in the app with a notice: handing the slack:// link to the
            // OS would open the official Slack app.
            let notices = window.notifications(cx).len();
            assert!(app.handle_deep_link(
                &format!("slack://channel?team={team_id}&id=C_NONEXISTENT"),
                window,
                cx
            ));
            assert_eq!(app.channel, ChannelId::from("C0GENERAL"));
            assert_eq!(window.notifications(cx).len(), notices + 1);

            // 2. open_link routes Slack permalinks in-app (both channel and thread links).
            app.open_link(
                LinkTarget::Url(SharedString::from(format!(
                    "https://acme.slack.com/archives/C0ENG/p17600000000654321?thread_ts={eng_thread_ts}"
                ))),
                window,
                cx,
            );
            assert_eq!(app.channel, ChannelId::from("C0ENG"));
            assert!(app.right_pane.is_thread());
            assert_eq!(
                app.thread.read(cx).open_thread(),
                Some((ChannelId::from("C0ENG"), eng_thread_ts.clone()))
            );
            app.close_thread(cx);

            // 3. switch_workspace preserves active channel & draft on round-trip.
            app.select(ChannelId::from("C0DESIGN"), cx);
            app.composer
                .update(cx, |c, cx| c.load_draft("ws0 draft", cx));
            assert!(app.slots.len() >= 2, "fixture has multiple workspaces");
            app.switch_workspace(1, window, cx);
            assert_eq!(app.workspace, 1);
            assert_eq!(app.composer.read(cx).text(), "");

            app.switch_workspace(0, window, cx);
            assert_eq!(app.workspace, 0);
            assert_eq!(app.channel, ChannelId::from("C0DESIGN"));
            assert_eq!(app.composer.read(cx).text(), "ws0 draft");

            // 4. toggle_focus toggles focus mode cleanly.
            assert!(!app.ws.self_state.focused());
            app.toggle_focus(window, cx);
            assert!(app.ws.self_state.focused());
            app.toggle_focus(window, cx);
            assert!(!app.ws.self_state.focused());

            // 5. leave scrubs channel from back/forward/recent and navigates away when active.
            app.select(ChannelId::from("C0ENG"), cx);
            app.select(ChannelId::from("C0RANDOM"), cx);
            app.leave(ChannelId::from("C0RANDOM"), window, cx);
            assert_ne!(app.channel, ChannelId::from("C0RANDOM"));
            assert!(!app.recent.contains(&ChannelId::from("C0RANDOM")));
            assert!(
                !app.back
                    .contains(&NavPlace::Channel(ChannelId::from("C0RANDOM")))
            );

            // 6. Profile hover-card dwell/grace state machine.
            let trig1 = hover_card::Trigger {
                key: SharedString::from("row-1"),
                user: peer.clone(),
                anchor: gpui::Bounds::default(),
            };
            let trig2 = hover_card::Trigger {
                key: SharedString::from("row-2"),
                user: peer.clone(),
                anchor: gpui::Bounds::default(),
            };
            app.profile_hover_entered(trig1.clone(), cx);
            assert!(app.profile_hover.trigger.is_some());
            assert!(app.profile_hover.card.is_none());

            // Stale dwell from another key is ignored; matching key opens card.
            app.hover_dwell_elapsed(&trig2.key, &peer, cx);
            assert!(app.profile_hover.card.is_none());
            app.hover_dwell_elapsed(&trig1.key, &peer, cx);
            assert!(app.profile_hover.card.as_ref() == Some(&trig1));

            // Stale leave from another key is ignored.
            app.profile_hover_left(&trig2.key, cx);
            assert!(app.profile_hover.trigger.as_ref() == Some(&trig1));

            // Leaving trigger starts grace; entering card cancels grace.
            app.profile_hover_left(&trig1.key, cx);
            assert!(app.profile_hover.trigger.is_none());
            assert!(app.profile_hover.grace.is_some());
            app.hover_card_hovered(true, cx);
            assert!(app.profile_hover.grace.is_none());
            app.hover_grace_elapsed(cx);
            assert!(
                app.profile_hover.card.is_some(),
                "grace must not close while pointer is inside card"
            );

            // Leaving card starts grace; grace elapsed closes card.
            app.hover_card_hovered(false, cx);
            assert!(app.profile_hover.grace.is_some());
            app.hover_grace_elapsed(cx);
            assert!(app.profile_hover.card.is_none());

            // close_hover_card closes immediately even if pointer was inside.
            app.profile_hover_entered(trig1.clone(), cx);
            app.hover_dwell_elapsed(&trig1.key, &peer, cx);
            app.hover_card_hovered(true, cx);
            app.close_hover_card(cx);
            assert!(app.profile_hover.card.is_none());
            assert!(!app.profile_hover.inside);
            assert!(app.profile_hover.dwell.is_none());
            assert!(app.profile_hover.grace.is_none());
        });
    });
    drop(root);
}

#[gpui::test]
fn accessibility_cross_workspace_summary_and_replay_focused_message(cx: &mut gpui::TestAppContext) {
    use gpui_kit::base::Root;
    use std::cell::RefCell;

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        theme::init(cx);
    });
    let mounted = Rc::new(RefCell::new(None));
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
    let app = mounted.borrow_mut().take().unwrap();
    cx.run_until_parked();

    cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            // Cross-workspace summary names every workspace in the fixture.
            let summary = app.announce_cross_workspace_summary(window, cx);
            assert!(
                summary.contains("workspace"),
                "expected workspace summary, got: {summary:?}"
            );

            // ReplayFocusedMessage formats the focused message using verbosity setting.
            let own_ts = app
                .messages
                .read(cx)
                .own_message_ts_for_test()
                .expect("fixture channel has a message");
            app.messages
                .update(cx, |list, cx| list.set_focused_for_test(&own_ts, cx));

            let standard = app
                .replay_focused_message(window, cx)
                .expect("focused message replays");
            assert!(
                standard.contains("at "),
                "standard replay includes timestamp: {standard:?}"
            );

            // Switch verbosity to Concise (1) and verify timestamp is omitted.
            let mut concise = app.preferences.read(cx).settings().clone();
            concise.message_verbosity = 1;
            app.preferences
                .update(cx, |prefs, cx| prefs.load_settings(concise, window, cx));
            let concise_replay = app
                .replay_focused_message(window, cx)
                .expect("concise replay succeeds");
            assert!(
                concise_replay.len() < standard.len(),
                "concise replay should omit the timestamp prefix: concise={concise_replay:?}, standard={standard:?}"
            );
            assert!(concise_replay.contains(": "));
        });
    });
    drop(root);
}

#[gpui::test]
fn wave1_and_wave2_gui_secret_guard_link_scrubber_stealth_and_stt_provider(
    cx: &mut gpui::TestAppContext,
) {
    use gpui_kit::base::Root;
    use std::cell::RefCell;

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        theme::init(cx);
    });
    let mounted = Rc::new(RefCell::new(None));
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
    let app = mounted.borrow_mut().take().unwrap();
    cx.run_until_parked();

    cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            // 1. Pre-send secret guard blocks sending a leaked token and opens confirmation modal.
            let leaked = format!(
                "API_KEY={} rotate me",
                ["xoxb", "1234567890", "abcdefghij123456"].join("-")
            );
            let before_msgs = app.messages.read(cx).message_count_for_test(cx);
            app.send(MessageContent::plain(leaked), window, cx);
            assert_eq!(
                app.messages.read(cx).message_count_for_test(cx),
                before_msgs,
                "secret guard must block send until confirmed"
            );
            window.close_dialog(cx);

            // 2. The send pipeline's tracking-parameter scrubber cleans the text it posts.
            app.send(
                MessageContent::plain(
                    "Check https://example.com/page?utm_source=slack&id=42&fbclid=abc".to_owned(),
                ),
                window,
                cx,
            );
            assert_eq!(
                app.messages
                    .read(cx)
                    .last_message_text_for_test(cx)
                    .as_deref(),
                Some("Check https://example.com/page?id=42")
            );

            // 3. Stealth mode toggle updates settings cleanly.
            app.preferences
                .update(cx, |p, cx| p.set_stealth_mode(true, cx));
            app.apply_preferences(window, cx);
            assert!(app.preferences.read(cx).settings().stealth_mode);
            app.preferences
                .update(cx, |p, cx| p.set_stealth_mode(false, cx));
            app.apply_preferences(window, cx);
            assert!(!app.preferences.read(cx).settings().stealth_mode);

            // 4. Transcription provider select switches cleanly between Slack, Parakeet v3, and Whisper Turbo.
            assert_eq!(
                app.preferences.read(cx).settings().transcription_provider(),
                slackless_core::huddle::TranscriptionProvider::SlackBuiltIn
            );
            app.preferences
                .update(cx, |p, cx| p.set_transcription_provider(1, cx));
            assert_eq!(
                app.preferences.read(cx).settings().transcription_provider(),
                slackless_core::huddle::TranscriptionProvider::ParakeetV3
            );
            app.preferences
                .update(cx, |p, cx| p.set_transcription_provider(2, cx));
            assert_eq!(
                app.preferences.read(cx).settings().transcription_provider(),
                slackless_core::huddle::TranscriptionProvider::WhisperTurbo
            );
        });
    });
    drop(root);
}

#[gpui::test]
fn modal_stack_lifecycle_inline_errors_suggestions_workflows_and_calling_apps(
    cx: &mut gpui::TestAppContext,
) {
    use gpui_kit::base::Root;
    use std::cell::RefCell;

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        theme::init(cx);
    });
    let mounted = Rc::new(RefCell::new(None));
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
    let app = mounted.borrow_mut().take().unwrap();
    cx.run_until_parked();

    cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            use gpui::WeakEntity;
            use slackless_core::api::ViewSubmitResponse;

            // 1. Open root modal V1 -> map server inline errors -> push V2 -> update V2 ->
            //    deliver modal external_select suggestions -> pop back to V1 -> push V3 -> clear all.
            let v1 = crate::blockkit::serde_json::json!({
                "id": "V1",
                "root_view_id": "V1",
                "type": "modal",
                "title": { "type": "plain_text", "text": "Create ticket" },
                "submit": { "type": "plain_text", "text": "Next" },
                "close": { "type": "plain_text", "text": "Cancel" },
                "blocks": [
                    {
                        "type": "input",
                        "block_id": "b_summary",
                        "label": { "type": "plain_text", "text": "Summary" },
                        "element": { "type": "plain_text_input", "action_id": "a_summary" }
                    }
                ]
            });
            app.open_block_modal(v1, window, cx);
            assert_eq!(app.modal_stack.read(cx).depth(), 1);
            assert_eq!(app.modal_stack.read(cx).top_view_id(), Some("V1"));

            // Server inline validation errors map onto b_summary without closing the modal.
            app.handle_modal_submit_result(
                "V1",
                Ok(ViewSubmitResponse::Errors(HashMap::from([(
                    "b_summary".to_owned(),
                    "Summary must start with a ticket prefix.".to_owned(),
                )]))),
                window,
                cx,
            );
            assert_eq!(app.modal_stack.read(cx).depth(), 1);
            let v1_kit = app.modal_stack.read(cx).top_kit().expect("V1 kit");
            assert_eq!(
                v1_kit.read(cx).block_error("b_summary"),
                Some("Summary must start with a ticket prefix.")
            );

            // views.submit response_action: "push" pushes V2 onto the stack.
            let v2 = crate::blockkit::serde_json::json!({
                "id": "V2",
                "root_view_id": "V1",
                "previous_view_id": "V1",
                "type": "modal",
                "title": { "type": "plain_text", "text": "Assign issue" },
                "submit": { "type": "plain_text", "text": "Submit" },
                "blocks": [
                    {
                        "type": "input",
                        "block_id": "b_issue",
                        "label": { "type": "plain_text", "text": "Related issue" },
                        "element": { "type": "external_select", "action_id": "a_issue" }
                    }
                ]
            });
            app.handle_modal_submit_result("V1", Ok(ViewSubmitResponse::Push(v2)), window, cx);
            assert_eq!(app.modal_stack.read(cx).depth(), 2);
            assert_eq!(app.modal_stack.read(cx).top_view_id(), Some("V2"));

            // view_updated updates V2 in place without changing stack depth.
            let v2_upd = crate::blockkit::serde_json::json!({
                "id": "V2",
                "root_view_id": "V1",
                "previous_view_id": "V1",
                "hash": "h2-updated",
                "type": "modal",
                "title": { "type": "plain_text", "text": "Assign issue (updated)" },
                "submit": { "type": "plain_text", "text": "Submit" },
                "blocks": [
                    {
                        "type": "input",
                        "block_id": "b_issue",
                        "label": { "type": "plain_text", "text": "Related issue" },
                        "element": { "type": "external_select", "action_id": "a_issue" }
                    }
                ]
            });
            app.update_block_modal(v2_upd, window, cx);
            assert_eq!(app.modal_stack.read(cx).depth(), 2);
            assert_eq!(
                app.modal_stack.read(cx).frames[1].hash.as_deref(),
                Some("h2-updated")
            );

            // Async blocks.suggestions in modal populates V2's BlockKitState (and ignores
            // prefix-colliding keys like modal-V20/...).
            app.modal_stack.update(cx, |stack, cx| {
                stack.set_suggestions(
                    "modal-V20/b_issue/a_issue",
                    vec![("Wrong".to_owned(), "W".to_owned())],
                    cx,
                );
            });
            app.request_modal_suggestions(
                slackless_core::types::BotId::from("B1"),
                "A1".to_owned(),
                None,
                "V2".to_owned(),
                crate::blockkit::SuggestRequest {
                    key: "modal-V2/b_issue/a_issue".to_owned(),
                    action_id: "a_issue".to_owned(),
                    block_id: "b_issue".to_owned(),
                    value: "ENG".to_owned(),
                    attachment: None,
                    legacy_attachment: None,
                },
                cx,
            );

            // Back navigation pops V2 and restores V1.
            app.modal_stack
                .update(cx, |stack, cx| stack.pop_back(window, cx));
            assert_eq!(app.modal_stack.read(cx).depth(), 1);
            assert_eq!(app.modal_stack.read(cx).top_view_id(), Some("V1"));

            // Push V3 then clear all modal views via response_action: "clear".
            let v3 = crate::blockkit::serde_json::json!({
                "id": "V3",
                "root_view_id": "V1",
                "previous_view_id": "V1",
                "type": "modal",
                "title": { "type": "plain_text", "text": "Confirm" },
                "blocks": []
            });
            app.open_block_modal(v3, window, cx);
            assert_eq!(app.modal_stack.read(cx).depth(), 2);
            app.handle_modal_submit_result("V3", Ok(ViewSubmitResponse::Clear), window, cx);
            assert_eq!(app.modal_stack.read(cx).depth(), 0);

            // 2. Workflow details dialog opens cleanly and releases its entity when closed.
            app.open_workflow_details(
                crate::blockkit::WorkflowDetailsRequest {
                    trigger_id: Some("Ft0DEPLOY".to_owned()),
                    url: Some("https://slack.com/shortcuts/Ft0DEPLOY/abc".to_owned()),
                    title: "Deploy production".to_owned(),
                },
                window,
                cx,
            );
            assert!(
                app.workflow_details
                    .as_ref()
                    .and_then(WeakEntity::upgrade)
                    .is_some(),
                "open WorkflowDetailsView dialog must be alive"
            );
            window.close_dialog(cx);
        });
    });
    cx.run_until_parked();
    cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            use gpui::WeakEntity;
            use slackless_core::domain::calling::CallMode;

            assert!(
                app.workflow_details
                    .as_ref()
                    .and_then(WeakEntity::upgrade)
                    .is_none(),
                "closing WorkflowDetailsView dialog must release the entity"
            );

            // 3. Third-party calling apps catalog + launcher dialog + launch flow.
            let calling_apps = app.calling_apps();
            assert!(
                calling_apps.iter().any(|a| a.id == "zoom")
                    && calling_apps.iter().any(|a| a.id == "meet")
                    && calling_apps.iter().any(|a| a.id == "teams"),
                "sample mode should expose Zoom, Google Meet, and Microsoft Teams"
            );
            app.launch_calling_app(&calling_apps[0], CallMode::Audio, "Incident", window, cx);
            app.open_calling_app_dialog(window, cx);
            window.close_dialog(cx);
        });
    });
    cx.run_until_parked();
    drop(root);
}

#[gpui::test]
fn cross_workspace_search_jump_storage_backfill_progress_and_export_engine(
    cx: &mut gpui::TestAppContext,
) {
    use gpui_kit::base::Root;
    use slackless_core::{BackfillStatus, ChannelBackfillProgress, WorkspaceBackfillProgress};
    use std::cell::RefCell;

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        theme::init(cx);
    });
    let mounted = Rc::new(RefCell::new(None));
    let slot = mounted.clone();
    let (root, cx) = cx.add_window_view(move |window, cx| {
        let fx = Arc::new(fixtures::workspace(0));
        let app = App::new(fx, CoreBridge::offline(), window, cx);
        *slot.borrow_mut() = Some(app.clone());
        Root::new(app, window, cx)
    });
    let app = mounted.borrow_mut().take().unwrap();
    cx.run_until_parked();

    cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            assert_eq!(app.workspace, 0);
            assert!(
                app.fixtures.rail_workspaces().len() >= 2,
                "fixture mode should provide at least two workspaces for cross-workspace jump test"
            );

            // 1. Cross-workspace search jump switches workspace and selects the target channel.
            let target_ws_id = app.fixtures.rail_workspaces()[1].id.clone();
            let ws1_fx = fixtures::workspace(1);
            let target_ch = ws1_fx.channels[0].id.clone();
            let target_ts = ws1_fx
                .messages
                .get(&target_ch)
                .and_then(|msgs| msgs.first())
                .map(|m| m.ts.clone())
                .unwrap_or_else(|| Ts::from("1700000001.000000"));

            app.open_message_in_workspace(&target_ws_id, target_ch.clone(), target_ts, window, cx);
            assert_eq!(app.workspace, 1);
            assert_eq!(app.channel, target_ch);

            // 2. Event::BackfillProgress updates workspace state, preferences, and storage dialog opens cleanly.
            let progress = WorkspaceBackfillProgress {
                workspace: target_ws_id.clone(),
                status: BackfillStatus::Running,
                paused: false,
                active_channel: Some(target_ch.clone()),
                total_channels: 2,
                completed_channels: 1,
                pages_fetched: 3,
                messages_stored: 120,
                threads_fetched: 2,
                replies_stored: 8,
                channels: vec![ChannelBackfillProgress {
                    channel: target_ch.clone(),
                    channel_name: Some("#general".into()),
                    status: BackfillStatus::Running,
                    pages_fetched: 3,
                    messages_stored: 120,
                    threads_fetched: 2,
                    replies_stored: 8,
                    oldest_ts: None,
                    newest_ts: None,
                    complete: false,
                    last_error: None,
                }],
            };
            app.on_core_event(&Event::BackfillProgress(progress.clone()), window, cx);
            assert_eq!(app.ws.backfill_progress.as_ref(), Some(&progress));

            app.open_storage_dialog(window, cx);
            window.close_dialog(cx);

            // 3. Searching from workspace index 1 works in both CurrentWorkspace and AllWorkspaces
            //    scopes, and jumping back to workspace 0 switches workspaces accurately.
            let ws0_id = app.fixtures.rail_workspaces()[0].id.clone();
            let ws0_fx = fixtures::workspace(0);
            let ws0_ch = ws0_fx.channels[0].id.clone();
            let ws0_ts = ws0_fx
                .messages
                .get(&ws0_ch)
                .and_then(|msgs| msgs.first())
                .map(|m| m.ts.clone())
                .unwrap_or_else(|| Ts::from("1700000001.000000"));
            let ws1_word = ws1_fx
                .messages
                .values()
                .flatten()
                .flat_map(|m| m.text.split_whitespace())
                .find(|w| w.len() >= 5 && w.chars().all(|c| c.is_ascii_alphabetic()))
                .expect("workspace 1 should contain a searchable word")
                .to_owned();

            app.run_message_search(ws1_word.clone(), cx);
            let results_entity = app.results.clone();
            assert_eq!(
                results_entity.read(cx).active_workspace_for_test(),
                target_ws_id
            );

            // 4. Fixture channel & thread export on workspace 1 uses workspace 1's ID/name and
            //    includes file transcripts in thread exports.
            let mut fx1_export = fixtures::workspace(1);
            let fid = slackless_core::types::FileId::from("F_CLIP_WS1");
            fx1_export
                .file_transcripts_mut()
                .insert(fid.clone(), "Spoken note in ws1 thread".into());
            let export_ch = fx1_export.channels[0].id.clone();
            let root_ts = Ts::from("1700999000.000100");
            fx1_export
                .messages
                .entry(export_ch.clone())
                .or_default()
                .push(Message {
                    ts: root_ts.clone(),
                    text: "Clip root".into(),
                    files: vec![File {
                        id: fid,
                        name: Some("clip.mp4".into()),
                        ..Default::default()
                    }],
                    ..Default::default()
                });
            let ch_doc = super::dialogs::storage::build_fixture_channel_export(
                &fx1_export,
                &fx1_export.rail_workspaces()[1],
                &export_ch,
                "#ch",
            );
            assert_eq!(ch_doc.workspace, target_ws_id.as_str());
            assert_eq!(
                ch_doc.workspace_name.as_deref(),
                Some(fx1_export.rail_workspaces()[1].name.as_str())
            );
            let th_doc = super::dialogs::storage::build_fixture_thread_export(
                &fx1_export,
                &fx1_export.rail_workspaces()[1],
                &export_ch,
                "#ch",
                &root_ts,
            );
            assert_eq!(th_doc.workspace, target_ws_id.as_str());
            assert_eq!(
                th_doc.messages[0].files[0].transcript.as_deref(),
                Some("Spoken note in ws1 thread")
            );

            // Jump from workspace 1 back to workspace 0 via open_message_in_workspace.
            app.open_message_in_workspace(&ws0_id, ws0_ch.clone(), ws0_ts, window, cx);
            assert_eq!(app.workspace, 0);
            assert_eq!(app.channel, ws0_ch);
        });
    });
    cx.run_until_parked();

    // Verify workspace-1 search actually produced workspace-1 hits in CurrentWorkspace scope,
    // and switching to AllWorkspaces returns hits attributed to their respective workspaces.
    cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            let ws1_id = app.fixtures.rail_workspaces()[1].id.clone();
            app.switch_workspace(1, window, cx);
            let ws1_word = app
                .fixtures
                .messages
                .values()
                .flatten()
                .flat_map(|m| m.text.split_whitespace())
                .find(|w| w.len() >= 5 && w.chars().all(|c| c.is_ascii_alphabetic()))
                .unwrap()
                .to_owned();
            app.run_message_search(ws1_word, cx);
            app.results.update(cx, |v, cx| {
                v.set_scope(crate::search::SearchScope::CurrentWorkspace, cx);
            });
            assert_eq!(app.results.read(cx).active_workspace_for_test(), ws1_id);
        });
    });
    cx.run_until_parked();
    cx.update(|_, cx| {
        app.read_with(cx, |app, cx| {
            let ws1_id = &app.fixtures.rail_workspaces()[1].id;
            let hits = app.results.read(cx).local_hits_for_test();
            assert!(
                !hits.is_empty(),
                "CurrentWorkspace search on workspace index 1 must return hits"
            );
            assert!(hits.iter().all(|h| h.workspace == *ws1_id));
        });
    });

    // Now test AllWorkspaces scope from workspace 1 with a word present in workspace 0.
    cx.update(|_, cx| {
        app.update(cx, |app, cx| {
            let ws0_fx = fixtures::workspace(0);
            let ws0_word = ws0_fx
                .messages
                .values()
                .flatten()
                .flat_map(|m| m.text.split_whitespace())
                .find(|w| w.len() >= 6 && w.chars().all(|c| c.is_ascii_alphabetic()))
                .expect("workspace 0 searchable word")
                .to_owned();
            app.run_message_search(ws0_word, cx);
            app.results.update(cx, |v, cx| {
                v.set_scope(crate::search::SearchScope::AllWorkspaces, cx);
            });
        });
    });
    cx.run_until_parked();
    cx.update(|_, cx| {
        app.read_with(cx, |app, cx| {
            let ws0_id = &app.fixtures.rail_workspaces()[0].id;
            let hits = app.results.read(cx).local_hits_for_test();
            assert!(
                hits.iter().any(|h| h.workspace == *ws0_id),
                "AllWorkspaces search from workspace 1 must find workspace 0 hits"
            );
        });
    });
    drop(root);
}

#[test]
fn duplicate_slash_candidates_broadcast_guards_locked_profile_and_settings_defaults() {
    use slackless_core::api::AppCommand;
    use slackless_core::types::{Conversation, ConversationProperties, User};

    // 1. Duplicate slash command disambiguation candidates (F-COLLAB-686)
    let commands = vec![
        AppCommand {
            name: "deploy".to_owned(),
            description: "Deploy via CI".to_owned(),
            usage: "[env]".to_owned(),
            app_name: Some("CI Bot".to_owned()),
            app_id: Some("A1".to_owned()),
        },
        AppCommand {
            name: "deploy".to_owned(),
            description: "Deploy via Release Manager".to_owned(),
            usage: "[service]".to_owned(),
            app_name: Some("ReleaseBot".to_owned()),
            app_id: Some("A2".to_owned()),
        },
        AppCommand {
            name: "shrug".to_owned(),
            description: "Custom shrug".to_owned(),
            usage: String::new(),
            app_name: Some("FunApp".to_owned()),
            app_id: Some("A3".to_owned()),
        },
    ];
    let deploy_inv = crate::slash::parse("/deploy prod").expect("parse /deploy");
    let deploy_candidates = matching_slash_candidates(&deploy_inv, &commands);
    assert_eq!(deploy_candidates.len(), 2);
    assert_eq!(deploy_candidates[0].app_id.as_deref(), Some("A1"));
    assert_eq!(deploy_candidates[1].app_id.as_deref(), Some("A2"));

    // Built-in command shadowed by an app command also surfaces both candidates.
    let shrug_inv = crate::slash::parse("/shrug hi").expect("parse /shrug");
    let shrug_candidates = matching_slash_candidates(&shrug_inv, &commands);
    assert_eq!(shrug_candidates.len(), 2);
    assert!(shrug_candidates[0].is_builtin);
    assert_eq!(shrug_candidates[1].app_id.as_deref(), Some("A3"));

    // 2. Large-channel & restricted broadcast mention guardrails (F-COLLAB-1248..1249)
    let mut small_ch = Conversation {
        id: ChannelId::from("C1"),
        name: Some("team".to_owned()),
        is_channel: true,
        ..Default::default()
    };
    assert!(
        evaluate_broadcast_guard(&BroadcastRange::Channel, &small_ch, 4, None, false, None)
            .is_none()
    );
    assert_eq!(broadcast_autocomplete_hint(&small_ch, 4), None);

    let big_guard =
        evaluate_broadcast_guard(&BroadcastRange::Channel, &small_ch, 42, None, false, None)
            .expect("large channel triggers confirmation");
    assert!(big_guard.body.contains("42 people"));
    assert_eq!(big_guard.member_count, 42);
    assert!(!big_guard.is_restricted);
    assert_eq!(
        broadcast_autocomplete_hint(&small_ch, 42).as_deref(),
        Some("42 members")
    );

    // Enterprise large channel (>= 10,000 members) warns non-admins as restricted.
    let member = User {
        is_admin: false,
        ..Default::default()
    };
    let ent_guard = evaluate_broadcast_guard(
        &BroadcastRange::Here,
        &small_ch,
        10_500,
        Some(&member),
        false,
        None,
    )
    .expect("enterprise channel triggers warning");
    assert!(ent_guard.is_restricted);
    assert!(ent_guard.restriction_note.is_some());
    assert!(mention_permission_summary(&small_ch, 10_500).contains("10500"));

    // Explicit channel restriction via properties.at_channel_restricted
    let mut props = ConversationProperties::default();
    props
        .extra
        .insert("at_channel_restricted".to_owned(), serde_json::json!(true));
    small_ch.properties = Some(props);
    let restricted_guard = evaluate_broadcast_guard(
        &BroadcastRange::Channel,
        &small_ch,
        3,
        Some(&member),
        false,
        None,
    )
    .expect("restricted channel always warns");
    assert!(restricted_guard.is_restricted);
    assert_eq!(
        broadcast_autocomplete_hint(&small_ch, 3).as_deref(),
        Some("Restricted")
    );
    assert!(
        mention_permission_summary(&small_ch, 3).contains("restricted to Channel Managers"),
        "unexpected permission summary: {}",
        mention_permission_summary(&small_ch, 3)
    );

    // 3. Locked profile fields detection (F-SHELL-005)
    let mut scim_user = User::default();
    scim_user
        .extra
        .insert("is_scim_managed".to_owned(), serde_json::json!(true));
    let locks = detect_locked_profile_fields(
        Some(&scim_user),
        &[(
            "Department".to_owned(),
            "Managed by workspace admin".to_owned(),
        )],
    );
    assert!(locks.contains_key("display_name"));
    assert!(locks.contains_key("title"));
    assert!(locks.contains_key("phone"));
    assert!(locks.contains_key("department"));

    // 4. Settings defaults & serde round-trip (F-SHELL-010, F-SHELL-164)
    let defaults = crate::preferences::Settings::default();
    assert!(!defaults.beta_updates);
    assert!(defaults.show_pronouns);
    assert_eq!(
        defaults.update_channel(),
        crate::updater::UpdateChannel::Stable
    );

    // Old JSON lacking new keys deserializes with safe defaults (show_pronouns=true, beta_updates=false)
    let migrated: crate::preferences::Settings =
        serde_json::from_str("{}").expect("empty JSON migrates");
    assert!(!migrated.beta_updates);
    assert!(migrated.show_pronouns);

    let mut beta_settings = defaults;
    beta_settings.beta_updates = true;
    beta_settings.show_pronouns = false;
    assert_eq!(
        beta_settings.update_channel(),
        crate::updater::UpdateChannel::Beta
    );
    let json = serde_json::to_string(&beta_settings).expect("serialize settings");
    let roundtrip: crate::preferences::Settings =
        serde_json::from_str(&json).expect("deserialize settings");
    assert!(roundtrip.beta_updates);
    assert!(!roundtrip.show_pronouns);
}

#[gpui::test]
fn parity_finish_gui_slash_disambiguation_profile_general_rename_and_beta_prefs(
    cx: &mut gpui::TestAppContext,
) {
    let mut fx = fixtures::load();
    fx.app_commands.push(slackless_core::api::AppCommand {
        name: "deploy".to_owned(),
        description: "Deploy via CI".to_owned(),
        usage: "[env]".to_owned(),
        app_name: Some("CI Bot".to_owned()),
        app_id: Some("A1".to_owned()),
    });
    fx.app_commands.push(slackless_core::api::AppCommand {
        name: "deploy".to_owned(),
        description: "Deploy via Release".to_owned(),
        usage: "[env]".to_owned(),
        app_name: Some("ReleaseBot".to_owned()),
        app_id: Some("A2".to_owned()),
    });
    let (root, app, cx) = mount_test_app(fx, cx);

    cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            // 1. Slash command CommandResponse (in_channel & ephemeral) + CommandFailed (F-COLLAB-684..685)
            let channel = app.channel.clone();
            let before = app.messages.read(cx).message_count_for_test(cx);
            app.on_core_event(
                &Event::CommandResponse {
                    channel: channel.clone(),
                    command: "/deploy".to_owned(),
                    response_type: Some("in_channel".to_owned()),
                    text: "Build #42 deployed".to_owned(),
                    thread_ts: None,
                },
                window,
                cx,
            );
            assert_eq!(app.messages.read(cx).message_count_for_test(cx), before + 1);
            assert_eq!(
                app.messages
                    .read(cx)
                    .last_message_text_for_test(cx)
                    .as_deref(),
                Some("Build #42 deployed")
            );

            app.on_core_event(
                &Event::CommandFailed {
                    command: "/deploy".to_owned(),
                    error: "timeout".to_owned(),
                },
                window,
                cx,
            );
            assert_eq!(app.messages.read(cx).message_count_for_test(cx), before + 2);
            let last_err = app
                .messages
                .read(cx)
                .last_message_text_for_test(cx)
                .expect("ephemeral timeout error rendered");
            assert!(
                last_err.contains("did not respond in time"),
                "expected timeout feedback, got: {last_err}"
            );

            // 2. Duplicate slash command disambiguation opens modal dialog (F-COLLAB-686)
            let inv = crate::slash::parse("/deploy prod").expect("parse /deploy");
            app.run_slash(&inv, None, window, cx);
            assert!(
                window.has_active_dialog(cx),
                "duplicate slash command must open disambiguation dialog"
            );
            window.close_dialog(cx);

            // Selecting a duplicate app with app_id=None + distinct app_name must NOT loop back
            // into the disambiguation dialog.
            let chosen_by_name = inv.with_app(None, Some("ReleaseBot".to_owned()));
            app.run_slash(&chosen_by_name, None, window, cx);
            assert!(
                !window.has_active_dialog(cx),
                "choosing an app by app_name with app_id=None must not re-open disambiguation"
            );

            // 3. ProfilePanel locked fields, automatic status source, and pronoun toggle (F-SHELL-005/010/020..021)
            let self_id = app.fixtures.self_user.clone();
            app.profile.update(cx, |p, cx| {
                p.set_user_profile(
                    self_id.clone(),
                    Some("they/them".to_owned()),
                    vec![("Department".to_owned(), "Engineering".to_owned())],
                    vec![(
                        "Department".to_owned(),
                        "Managed by SCIM / identity provider".to_owned(),
                    )],
                    cx,
                );
                p.set_show_pronouns(false, cx);
                p.open(self_id.clone(), false, cx);
            });
            assert_eq!(
                app.profile.read(cx).loaded_locked_fields(&self_id),
                vec![(
                    "Department".to_owned(),
                    "Managed by SCIM / identity provider".to_owned()
                )]
            );
            app.right_pane = RightPane::Profile { over_thread: false };

            // 4. Open #general channel details so F-COLLAB-1236 rename path renders cleanly
            if let Some(gen_ch) = app.fixtures.channels.iter().find(|c| c.is_general) {
                let gen_id = gen_ch.id.clone();
                let fx_arc = Arc::clone(&app.fixtures);
                app.details.update(cx, |d, cx| {
                    d.open(
                        fx_arc,
                        gen_id,
                        Vec::new(),
                        false,
                        crate::channel_details::DetailsTab::About,
                        cx,
                    );
                });
            }

            // 5. Preferences -> Advanced renders Beta updates toggle + prerelease badge (F-SHELL-164)
            let beta_info = crate::updater::ReleaseInfo {
                version: "2026.12.01-beta.1".to_owned(),
                html_url: "https://github.com/ankarhem/slackless/releases/tag/v2026.12.01-beta.1"
                    .to_owned(),
                asset_name: "Slackless-2026.12.01-beta.1-macos-arm64.app.tar.gz".to_owned(),
                download_url: "https://example.com/beta.tar.gz".to_owned(),
                sha256_url: None,
                notes: vec!["Beta preview build".to_owned()],
                is_prerelease: true,
            };
            app.preferences.update(cx, |prefs, cx| {
                let mut s = prefs.settings().clone();
                s.beta_updates = true;
                prefs.load_settings(s, window, cx);
                prefs.set_update_state(
                    crate::updater::UpdateState::Available(beta_info.clone()),
                    Some(beta_info),
                    cx,
                );
                prefs.show(Section::Advanced, cx);
            });
            assert!(app.preferences.read(cx).settings().beta_updates);
        });
        let _ = window.draw(cx);
    });
    drop(root);
}

#[gpui::test]
fn qa_wave1_modal_stale_submit_workspace_switch_and_viewer_shortcut_guards(
    cx: &mut gpui::TestAppContext,
) {
    use gpui_kit::base::Root;
    use slackless_core::api::ViewSubmitResponse;
    use std::cell::RefCell;

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        theme::init(cx);
    });
    let mounted = Rc::new(RefCell::new(None));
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
    let app = mounted.borrow_mut().take().unwrap();
    cx.run_until_parked();

    cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            // 1. Open a modal on workspace 0, then deliver stale submit errors for a closed view_id.
            let view = serde_json::json!({
                "id": "V_ACTIVE",
                "title": { "type": "plain_text", "text": "Active Modal" },
                "submit": { "type": "plain_text", "text": "Submit" },
                "blocks": [{
                    "type": "input",
                    "block_id": "b1",
                    "label": { "type": "plain_text", "text": "Name" },
                    "element": { "type": "plain_text_input", "action_id": "a1" }
                }]
            });
            app.modal_stack
                .update(cx, |stack, cx| stack.open_view(view, window, cx));
            assert_eq!(app.modal_stack.read(cx).depth(), 1);

            let mut stale_errs = HashMap::new();
            stale_errs.insert("b1".to_owned(), "Stale field error".to_owned());
            app.modal_stack.update(cx, |stack, cx| {
                stack.apply_submit_result(
                    "V_CLOSED",
                    Ok(ViewSubmitResponse::Errors(stale_errs)),
                    window,
                    cx,
                );
                stack.apply_submit_result(
                    "V_CLOSED",
                    Err("Stale transport failure".to_owned()),
                    window,
                    cx,
                );
            });
            let active_kit = app.modal_stack.read(cx).top_kit().expect("active kit");
            assert_eq!(
                active_kit.read(cx).block_error("b1"),
                None,
                "stale view_id validation errors must not attach to active modal"
            );
            assert_eq!(
                app.modal_stack.read(cx).frames[0].submit_error,
                None,
                "stale view_id submit error must not attach to active modal"
            );

            // 2. Switching workspaces must dismiss open modals from the outgoing workspace.
            app.switch_workspace(1, window, cx);
            assert_eq!(app.workspace, 1);
            assert_eq!(
                app.modal_stack.read(cx).depth(),
                0,
                "switch_workspace must dismiss open modal stack"
            );

            // 3. While ImageViewer is open, single-key transcript shortcuts must not fire.
            app.messages
                .update(cx, |list, cx| list.step_focus(true, cx));
            let items = Rc::new(vec![crate::image_viewer::ViewerImage {
                source: gpui::ImageSource::from(SharedString::from("https://example.com/a.png")),
                name: "a.png".into(),
                user: None,
                taken_at: None,
                download: None,
                media: crate::image_viewer::ViewerMedia::Image,
            }]);
            app.open_image_viewer(app.channel.clone(), items, 0, window, cx);
            assert!(app.image_viewer.is_some());
            app.open_remind_menu(window, cx);
            assert!(
                app.remind_menu.is_none(),
                "remind menu shortcut must be inert while ImageViewer is open"
            );
            let before_thread = app.right_pane.is_thread();
            app.focus_message(MessageAction::ReplyInThread, window, cx);
            assert_eq!(
                app.right_pane.is_thread(),
                before_thread,
                "focused-message shortcuts must be inert while ImageViewer is open"
            );
            app.close_image_viewer(window, cx);
        });
    });
    cx.run_until_parked();
    drop(root);
}

#[gpui::test]
fn app_outbox_events_inline_thread_sync_and_catchup_navigation(cx: &mut gpui::TestAppContext) {
    use gpui_kit::base::Root;
    use slackless_core::api::MessageContent;
    use slackless_core::catchup::CatchUpWindow;
    use slackless_core::outbox::OutboxPayload;
    use slackless_core::store::{OutboxItem, OutboxKind, OutboxStatus};
    use std::cell::RefCell;

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        theme::init(cx);
    });
    let mounted = Rc::new(RefCell::new(None));
    let slot = mounted.clone();
    let (root, cx) = cx.add_window_view(move |window, cx| {
        let fx = Arc::new(fixtures::workspace(0));
        let app = App::new(fx, CoreBridge::offline(), window, cx);
        *slot.borrow_mut() = Some(app.clone());
        Root::new(app, window, cx)
    });
    let app = mounted.borrow_mut().take().unwrap();
    cx.run_until_parked();

    // 1. OutboxUpdated populates channel + thread outbox state and renders cleanly.
    cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            let ws_id = app.fixtures.rail_workspaces()[0].id.clone();
            let ch = app.channel.clone();
            let item_ch = OutboxItem {
                id: 101,
                workspace_id: ws_id.clone(),
                channel_id: ch.clone(),
                thread_ts: None,
                kind: OutboxKind::Message,
                payload_json: OutboxPayload::Message {
                    content: MessageContent::plain("Queued while on a flight"),
                    client_msg_id: None,
                }
                .encode(),
                status: OutboxStatus::Pending,
                attempts: 0,
                last_error: None,
                created_at: 1_750_000_000,
                updated_at: 1_750_000_000,
            };
            let item_reply = OutboxItem {
                id: 102,
                workspace_id: ws_id,
                channel_id: ch.clone(),
                thread_ts: Some(Ts::from("1700000001.000100")),
                kind: OutboxKind::Reply,
                payload_json: OutboxPayload::Reply {
                    content: MessageContent::plain("Failed thread reply"),
                    broadcast: false,
                    client_msg_id: None,
                }
                .encode(),
                status: OutboxStatus::Failed,
                attempts: 1,
                last_error: Some("503 service unavailable".into()),
                created_at: 1_750_000_001,
                updated_at: 1_750_000_001,
            };
            app.on_core_event(&Event::OutboxUpdated(vec![item_ch, item_reply]), window, cx);
            assert_eq!(app.ws.outbox.len(), 2);
            app.open_thread(ch, Ts::from("1700000001.000100"), cx);
        });
    });
    cx.run_until_parked();

    // 2. Open Catch-Up view, switch window & scope, and jump back to a channel.
    cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            app.open_catchup(window, cx);
            assert_eq!(app.page, MainPage::CatchUp);
            assert_eq!(app.current_place(cx), NavPlace::CatchUp);
            app.catchup.update(cx, |v, cx| {
                v.select_window(CatchUpWindow::Last7d, cx);
                v.select_scope(true, cx);
            });
        });
    });
    cx.run_until_parked();

    cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            assert_eq!(app.catchup.read(cx).window(), CatchUpWindow::Last7d);
            assert!(app.catchup.read(cx).all_workspaces());
            let ws1_id = app.fixtures.rail_workspaces()[1].id.clone();
            let ws1_ch = fixtures::workspace(1).channels[0].id.clone();
            app.open_catchup_channel(&ws1_id, ws1_ch.clone(), None, window, cx);
            assert_eq!(app.workspace, 1);
            assert_eq!(app.page, MainPage::Channel);
            assert_eq!(app.channel, ws1_ch);
        });
    });
    cx.run_until_parked();
    drop(root);
}

#[gpui::test]
fn smart_notification_rules_and_daily_catchup_reminder_in_app(cx: &mut gpui::TestAppContext) {
    use slackless_core::rules::{NotificationRule, RuleAction};
    use slackless_core::types::time::days_from_civil;

    let mut fx = fixtures::load();
    let me = fx.self_user.clone();
    let peer = fx
        .people()
        .find(|u| u.id != me)
        .expect("peer user")
        .id
        .clone();
    let eng = ChannelId::from("C0ENG");
    let general = ChannelId::from("C0GENERAL");
    // Mute #general, set #engineering to Mentions-only.
    fx.notify_levels.insert(general.clone(), NotifyLevel::Muted);
    fx.notify_levels.insert(eng.clone(), NotifyLevel::Mentions);

    let (root, app, cx) = mount_test_app(fx, cx);
    let plain_msg = |user: &UserId, text: &str| Message {
        ts: Ts::from("1760000100.000100"),
        user: Some(user.clone()),
        text: text.to_owned(),
        ..Default::default()
    };

    cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            // Switch off #general and #engineering so neither is on-screen.
            app.select(ChannelId::from("C0DESIGN"), cx);
            app.preferences.update(cx, |prefs, cx| {
                let mut s = prefs.settings().clone();
                s.desktop_notifications = true;
                s.schedule_enabled = false;
                s.notify_level = 1; // Mentions only
                s.smart_notification_rules = vec![
                    NotificationRule {
                        id: "r-suppress-bot".into(),
                        name: "Suppress build noise".into(),
                        enabled: true,
                        action: RuleAction::Suppress,
                        in_channels: vec!["#engineering".into()],
                        keywords: vec!["build-noise".into()],
                        ..Default::default()
                    },
                    NotificationRule {
                        id: "r-breakthrough".into(),
                        name: "SEV-1 page".into(),
                        enabled: true,
                        action: RuleAction::BreakThroughMute,
                        keywords: vec!["sev-1".into()],
                        ..Default::default()
                    },
                    NotificationRule {
                        id: "r-priority".into(),
                        name: "Deploy highlight".into(),
                        enabled: true,
                        action: RuleAction::PriorityHighlight,
                        in_channels: vec!["#engineering".into()],
                        keywords: vec!["deploy-window".into()],
                        ..Default::default()
                    },
                ];
                prefs.load_settings(s, window, cx);
            });

            // 1. Muted #general normally silent, but SEV-1 breaks through mute AND focus mode!
            assert!(!app.should_notify(&general, &plain_msg(&peer, "normal chatter"), window, cx));
            assert!(app.should_notify(
                &general,
                &plain_msg(&peer, "SEV-1 prod outage"),
                window,
                cx
            ));
            app.ws.self_state.start_focus_with_status(
                FOCUS_UNTIL_OFF,
                false,
                crate::messages::now_secs(),
            );
            assert!(app.should_notify(
                &general,
                &plain_msg(&peer, "SEV-1 while focused"),
                window,
                cx
            ));
            app.ws.self_state.end_focus();

            // 2. Suppress silences matching messages even when mentioned!
            let mentioned_noise = plain_msg(&peer, &format!("<@{me}> build-noise nightly green"));
            assert!(!app.should_notify(&eng, &mentioned_noise, window, cx));

            // 3. Conflict resolution: BreakThroughMute beats Suppress on the same message.
            let sev1_noise = plain_msg(&peer, "build-noise SEV-1 rollback");
            assert!(app.should_notify(&eng, &sev1_noise, window, cx));

            // 4. PriorityHighlight elevates non-mention message in Mentions-only channel,
            //    while still respecting channel mute.
            assert!(app.should_notify(
                &eng,
                &plain_msg(&peer, "deploy-window starts now"),
                window,
                cx
            ));
            // Suppress beats PriorityHighlight when both match.
            assert!(!app.should_notify(
                &eng,
                &plain_msg(&peer, "build-noise deploy-window"),
                window,
                cx
            ));

            // 5. Daily Catch-Up reminder fires at most once per calendar day.
            app.preferences.update(cx, |prefs, cx| {
                let mut s = prefs.settings().clone();
                s.catchup_reminder_enabled = true;
                s.catchup_reminder_time = "09:00".to_owned();
                s.catchup_reminder_last_fired_day = None;
                prefs.load_settings(s, window, cx);
            });
            let day_26_utc = days_from_civil(2026, 11, 26) * 86_400;
            // 08:30 UTC (tz 0) -> too early, does not fire.
            app.check_daily_catchup_reminder_at(day_26_utc + 8 * 3_600 + 30 * 60, 0, window, cx);
            assert_eq!(
                app.preferences
                    .read(cx)
                    .settings()
                    .catchup_reminder_last_fired_day,
                None
            );
            // 09:05 UTC -> fires and records 2026-11-26.
            app.check_daily_catchup_reminder_at(day_26_utc + 9 * 3_600 + 5 * 60, 0, window, cx);
            assert_eq!(
                app.preferences
                    .read(cx)
                    .settings()
                    .catchup_reminder_last_fired_day
                    .as_deref(),
                Some("2026-11-26")
            );
            assert!(
                app.recent_notified_tags
                    .iter()
                    .any(|(tag, _)| tag == "catchup:2026-11-26")
            );
            // Calling again later the same day does not re-fire.
            let count_before = app.recent_notified_tags.len();
            app.check_daily_catchup_reminder_at(day_26_utc + 15 * 3_600, 0, window, cx);
            assert_eq!(app.recent_notified_tags.len(), count_before);
        });
    });
    cx.run_until_parked();
    drop(root);
}

#[gpui::test]
fn deep_link_hardening_multi_workspace_threads_files_and_unsigned_workspace(
    cx: &mut gpui::TestAppContext,
) {
    let mut fx = fixtures::load();
    let ws0_id = fx.rail_workspaces()[0].id.clone();
    let ws1_id = fx.rail_workspaces()[1].id.clone();
    let ws1_domain = fx.rail_workspaces()[1].domain.clone();
    let ws1_fx = fixtures::workspace(1);
    let ws1_ch = ws1_fx.channels[0].id.clone();

    let eng = ChannelId::from("C0ENG");
    let eng_thread_ts = fx
        .messages
        .get(&eng)
        .and_then(|msgs| msgs.iter().find(|m| m.reply_count.unwrap_or(0) > 0))
        .map(|m| m.ts.clone())
        .expect("C0ENG has thread root");
    let reply_ts = fx
        .threads
        .get(&(eng.clone(), eng_thread_ts.clone()))
        .and_then(|r| r.first())
        .map(|m| m.ts.clone())
        .unwrap_or_else(|| Ts::from("1760000000.065432"));

    // Attach a known file ID to a message in #engineering so slack://file resolves directly.
    if let Some(msgs) = fx.messages.get_mut(&eng)
        && let Some(first) = msgs.first_mut()
    {
        first.files.push(slackless_core::types::File {
            id: slackless_core::types::FileId::from("F0DEEPFILE"),
            name: Some("spec.pdf".into()),
            title: Some("Spec".into()),
            ..Default::default()
        });
    }

    let (root, app, cx) = mount_test_app(fx, cx);
    cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            // 1. slack://channel with message & thread_ts opens exact thread in target workspace.
            assert!(app.handle_deep_link(
                &format!(
                    "slack://channel?team={ws0_id}&id=C0ENG&message={reply_ts}&thread_ts={eng_thread_ts}"
                ),
                window,
                cx
            ));
            assert_eq!(app.workspace, 0);
            assert_eq!(app.channel, eng);
            assert!(app.right_pane.is_thread());
            assert_eq!(
                app.thread.read(cx).open_thread(),
                Some((eng.clone(), eng_thread_ts.clone()))
            );
            app.close_thread(cx);

            // 2. slack://file jumps to the channel containing the file when present locally.
            app.select(ChannelId::from("C0DESIGN"), cx);
            assert!(app.handle_deep_link(
                &format!("slack://file?team={ws0_id}&id=F0DEEPFILE"),
                window,
                cx
            ));
            assert_eq!(app.channel, eng);

            // 3. slack://file for an uncached file opens the Files page cleanly.
            assert!(app.handle_deep_link(
                &format!("slack://file?team={ws0_id}&id=F_UNKNOWN_REMOTE"),
                window,
                cx
            ));
            assert_eq!(app.page, MainPage::Files);

            // 4. Multi-workspace routing via slack://open switches to workspace 1.
            assert!(app.handle_deep_link(
                &format!("slack://open?team={ws1_id}&id={ws1_ch}"),
                window,
                cx
            ));
            assert_eq!(app.workspace, 1);
            assert_eq!(app.channel, ws1_ch);

            // 5. Switch back to workspace 0, then jump to workspace 1 via https://<ws1_domain>.slack.com/archives/...
            app.switch_workspace(0, window, cx);
            assert_eq!(app.workspace, 0);
            if !ws1_domain.is_empty() {
                assert!(app.handle_deep_link(
                    &format!("https://{ws1_domain}.slack.com/archives/{ws1_ch}/p1700000001234567"),
                    window,
                    cx
                ));
                assert_eq!(app.workspace, 1);
                assert_eq!(app.channel, ws1_ch);
            }

            // 6. Unsigned-in target workspace does NOT switch workspace, surfaces toast, and returns true.
            let prev_ws = app.workspace;
            let prev_ch = app.channel.clone();
            assert!(app.handle_deep_link(
                "slack://channel?team=T_NOT_SIGNED_IN&id=C999999",
                window,
                cx
            ));
            assert_eq!(app.workspace, prev_ws);
            assert_eq!(app.channel, prev_ch);

            assert!(app.handle_deep_link(
                "https://unrecognized-org.slack.com/archives/C999999/p1700000001234567",
                window,
                cx
            ));
            assert_eq!(app.workspace, prev_ws);
            assert_eq!(app.channel, prev_ch);
        });
    });
    cx.run_until_parked();
    drop(root);
}

#[gpui::test]
fn dock_bounce_matches_official_slack_rules(cx: &mut gpui::TestAppContext) {
    use std::sync::{Arc, Mutex};

    struct RecordingPlatform {
        attention: Arc<Mutex<Vec<bool>>>,
        announcements: Arc<Mutex<Vec<String>>>,
    }

    impl slackless_platform::Notifier for RecordingPlatform {
        fn notify(&self, _title: &str, _body: &str) {}
    }
    impl slackless_platform::BadgeSetter for RecordingPlatform {
        fn set_badge(&self, _label: Option<&str>) {}
    }
    impl slackless_platform::IconSetter for RecordingPlatform {
        fn set_icon(&self, _png: &[u8]) {}
    }
    impl slackless_platform::AboutPanel for RecordingPlatform {
        fn show_about(&self) {}
    }
    impl slackless_platform::FullScreenItem for RecordingPlatform {
        fn drop_system_full_screen_item(&self) {}
    }
    impl slackless_platform::SoundPlayer for RecordingPlatform {
        fn play_sound(&self, _data: &[u8]) {}
    }
    impl slackless_platform::StatusBarItem for RecordingPlatform {
        fn update_status_bar(
            &self,
            _icon_png: Option<&[u8]>,
            _state: &slackless_platform::StatusBarState,
        ) {
        }
        fn take_status_bar_action(&self) -> Option<slackless_platform::StatusBarAction> {
            None
        }
    }
    impl slackless_platform::AttentionRequester for RecordingPlatform {
        fn request_attention(&self, critical: bool) {
            self.attention.lock().unwrap().push(critical);
        }
    }
    impl slackless_platform::SpellChecker for RecordingPlatform {
        fn check_spelling(
            &self,
            _text: &str,
            _language: Option<&str>,
        ) -> Vec<slackless_platform::Misspelling> {
            Vec::new()
        }
        fn spelling_guesses(&self, _word: &str, _language: Option<&str>) -> Vec<String> {
            Vec::new()
        }
        fn learn_word(&self, _word: &str) {}
    }
    impl slackless_platform::ShellOpener for RecordingPlatform {
        fn open_file(&self, _path: &std::path::Path) -> Result<(), String> {
            Ok(())
        }
        fn reveal_in_file_manager(&self, _path: &std::path::Path) -> Result<(), String> {
            Ok(())
        }
        fn open_url_in_browser(
            &self,
            _url: &str,
            _browser: slackless_platform::BrowserApp,
        ) -> bool {
            false
        }
    }
    impl slackless_platform::LaunchAtLogin for RecordingPlatform {
        fn set_launch_at_login(&self, _enabled: bool) {}
    }
    impl slackless_platform::CalendarProvider for RecordingPlatform {
        fn is_calendar_busy(&self) -> Option<bool> {
            None
        }
    }
    impl slackless_platform::SpeechAnnouncer for RecordingPlatform {
        fn announce(&self, text: &str) {
            self.announcements.lock().unwrap().push(text.to_owned());
        }
    }

    let mut fx = fixtures::load();
    let dm = fx.dms[0].id.clone();
    let eng = ChannelId::from("C0ENG");
    let general = ChannelId::from("C0GENERAL");
    let design = ChannelId::from("C0DESIGN");
    let me = fx.self_user.clone();
    let peer = fx
        .people()
        .find(|u| u.id != me && !u.is_bot)
        .expect("peer user")
        .id
        .clone();
    fx.notify_levels
        .insert(eng.clone(), NotifyLevel::Everything);

    let attention = Arc::new(Mutex::new(Vec::new()));
    let announcements = Arc::new(Mutex::new(Vec::new()));
    let (root, app, cx) = mount_test_app(fx, cx);
    cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            app.os = Rc::new(RecordingPlatform {
                attention: attention.clone(),
                announcements: announcements.clone(),
            });
            app.window_active = false;
            // Park on #design so #engineering, #general, and DMs are off-screen.
            app.select(design.clone(), cx);
            app.preferences.update(cx, |prefs, cx| {
                let mut s = prefs.settings().clone();
                s.desktop_notifications = true;
                s.schedule_enabled = false;
                s.bounce_dock = true;
                s.bounce_dock_once = false;
                s.notify_huddle_invites = true;
                s.announce_incoming = false;
                s.follow_all_threads_channels = vec![general.as_str().to_owned()];
                prefs.load_settings(s, window, cx);
            });

            let mk_msg = |ts: &str, text: &str| Message {
                ts: Ts::from(ts),
                user: Some(peer.clone()),
                text: text.to_owned(),
                ..Default::default()
            };

            // 1. Default (continuous / indefinite): DM bounces with critical = true; no spoken
            //    announcement while `announce_incoming` is false.
            app.message_posted(&dm, &mk_msg("1760000100.000001", "hey there"), window, cx);
            assert_eq!(*attention.lock().unwrap(), vec![true]);
            assert!(announcements.lock().unwrap().is_empty());

            // Enabling `announce_incoming` routes spoken notifications through `self.os`.
            app.preferences.update(cx, |prefs, cx| {
                let mut s = prefs.settings().clone();
                s.announce_incoming = true;
                prefs.load_settings(s, window, cx);
            });
            app.message_posted(
                &dm,
                &mk_msg("1760000100.000009", "spoken alert"),
                window,
                cx,
            );
            assert_eq!(announcements.lock().unwrap().len(), 1);
            assert!(
                announcements.lock().unwrap()[0].contains("spoken alert"),
                "announcement must include message body: {:?}",
                announcements.lock().unwrap()
            );
            attention.lock().unwrap().pop();
            app.preferences.update(cx, |prefs, cx| {
                let mut s = prefs.settings().clone();
                s.announce_incoming = false;
                prefs.load_settings(s, window, cx);
            });

            // 2. Duplicate message tag within 60s does not double-bounce.
            app.message_posted(&dm, &mk_msg("1760000100.000001", "hey there"), window, cx);
            assert_eq!(*attention.lock().unwrap(), vec![true]);

            // 3. Regular channel message in an "All new messages" channel bounces too (not only DMs/mentions).
            app.message_posted(
                &eng,
                &mk_msg("1760000100.000002", "plain channel update"),
                window,
                cx,
            );
            assert_eq!(*attention.lock().unwrap(), vec![true, true]);

            // 4. Thread reply in a followed-threads channel bounces too.
            let mut reply = mk_msg("1760000100.000003", "following up on thread");
            reply.thread_ts = Some(Ts::from("1760000000.000001"));
            app.message_posted(&general, &reply, window, cx);
            assert_eq!(*attention.lock().unwrap(), vec![true, true, true]);

            // 5. Incoming huddle invite bounces.
            app.on_huddle_core_event(
                0,
                &slackless_core::HuddleEvent::Invite {
                    channel: dm.clone(),
                    inviter: peer.clone(),
                    call_id: "R0BOUNCE".to_owned(),
                },
                window,
                cx,
            );
            assert_eq!(*attention.lock().unwrap(), vec![true, true, true, true]);

            // 6. "Only bounce it once" switches to InformationalRequest (critical = false).
            attention.lock().unwrap().clear();
            app.preferences.update(cx, |prefs, cx| {
                let mut s = prefs.settings().clone();
                s.bounce_dock_once = true;
                prefs.load_settings(s, window, cx);
            });
            app.message_posted(&dm, &mk_msg("1760000100.000004", "single hop"), window, cx);
            assert_eq!(*attention.lock().unwrap(), vec![false]);

            // 7. Unchecking "Bounce Slack's icon..." disables dock bounce completely.
            attention.lock().unwrap().clear();
            app.preferences.update(cx, |prefs, cx| {
                let mut s = prefs.settings().clone();
                s.bounce_dock = false;
                prefs.load_settings(s, window, cx);
            });
            app.message_posted(&dm, &mk_msg("1760000100.000005", "silent dock"), window, cx);
            assert!(attention.lock().unwrap().is_empty());

            // 8. DND/Focus suppresses bounce unless a breakthrough notification fires.
            app.preferences.update(cx, |prefs, cx| {
                let mut s = prefs.settings().clone();
                s.bounce_dock = true;
                s.bounce_dock_once = false;
                s.urgent_dm_override = true;
                prefs.load_settings(s, window, cx);
            });
            app.ws.self_state.paused_until = Some(i64::MAX);
            app.system_notification("reminder:1", "Reminder", "Check PR", cx);
            assert!(attention.lock().unwrap().is_empty());

            // Urgent DM breaks through DND and bounces continuously.
            app.message_posted(
                &dm,
                &mk_msg("1760000100.000006", "[URGENT] prod outage"),
                window,
                cx,
            );
            assert_eq!(*attention.lock().unwrap(), vec![true]);
        });
    });
    cx.run_until_parked();
    drop(root);
}

#[gpui::test]
fn cmd_k_quick_switcher_keyboard_navigation_and_switch_channel(cx: &mut gpui::TestAppContext) {
    let fx = crate::fixtures::load();
    let initial_channel = fx.channels[0].id.clone();
    assert!(
        fx.channels.len() >= 2,
        "sample fixtures must include at least 2 channels"
    );
    let (root, app, cx) = mount_test_app(fx, cx);
    cx.update(|window, cx| {
        let _ = window.draw(cx);
    });

    // Open Secondary+K switcher through the real App handler (including deferred focus) and draw.
    let quick_switch = cx.update(|_, cx| crate::shortcuts::primary_key(cx, "k"));
    cx.simulate_keystrokes(&quick_switch);
    cx.run_until_parked();
    cx.update(|window, cx| {
        assert!(
            window.has_active_dialog(cx),
            "secondary-k must open switcher dialog"
        );
        let _ = window.draw(cx);
    });

    // Arrow Down / Up must navigate rows (not be swallowed by TextareaState or BrowseUp/Down),
    // and Enter must switch to the highlighted conversation and close the dialog.
    cx.simulate_keystrokes("down");
    cx.simulate_keystrokes("down");
    cx.simulate_keystrokes("up");
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    cx.update(|window, cx| {
        assert!(
            !window.has_active_dialog(cx),
            "Enter must close the switcher dialog"
        );
        assert_ne!(
            app.read(cx).channel,
            initial_channel,
            "Down then Enter must navigate away from the initial channel"
        );
    });

    // Opening Secondary+K again and pressing Escape must dismiss the dialog cleanly.
    cx.simulate_keystrokes(&quick_switch);
    cx.run_until_parked();
    cx.update(|window, cx| {
        assert!(window.has_active_dialog(cx));
        let _ = window.draw(cx);
    });
    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    cx.update(|window, cx| {
        assert!(
            !window.has_active_dialog(cx),
            "Escape must dismiss the switcher dialog"
        );
    });

    drop(root);
}

/// Hopping straight from one huddle to another must not leave Pop Out on the old huddle's
/// window: the next Pop Out opens one for the new huddle.
#[gpui::test]
fn huddle_pop_out_follows_a_hop_to_another_huddle(cx: &mut gpui::TestAppContext) {
    let (_root, app, cx) = mount_test_app(fixtures::load(), cx);
    let pop_out = |cx: &mut gpui::VisualTestContext| {
        cx.update(|window, cx| app.update(cx, |app, cx| app.pop_out_huddle(window, cx)));
        cx.run_until_parked();
        cx.update(|_, cx| match app.read(cx).huddle_popout {
            WindowSlot::Open(handle) => Some(handle),
            _ => None,
        })
    };
    let channel = cx
        .update(|_, cx| {
            huddle_state::fixture_huddle(&app.read(cx).fixtures).map(|h| h.channel.clone())
        })
        .expect("the sample workspace has a huddle");
    cx.update(|window, cx| app.update(cx, |app, cx| app.start_huddle_in(channel, window, cx)));
    cx.run_until_parked();
    let first = pop_out(cx).expect("Pop Out opens the huddle's window");
    cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            let hop = slackless_core::huddle::HuddleSessionSnapshot {
                phase: slackless_core::huddle::HuddlePhase::Connected,
                channel: ChannelId::from("C0HOPPED"),
                call_id: "R0HOPPED".to_owned(),
                ..Default::default()
            };
            app.mount_huddle_dock(app.workspace, hop, window, cx);
        })
    });
    cx.run_until_parked();
    let second = pop_out(cx).expect("Pop Out opens a window after the hop");
    assert_ne!(
        first, second,
        "Pop Out after a hop must open the new huddle's window"
    );
}

/// A window the slot test opens, named after its request.
struct SlotMarker(&'static str);

impl gpui::Render for SlotMarker {
    fn render(&mut self, _: &mut Window, _: &mut gpui::Context<Self>) -> impl gpui::IntoElement {
        gpui::div()
    }
}

/// Opens a [`SlotMarker`] the way the app's openers open their windows.
fn open_slot_marker(
    name: &'static str,
    cx: &mut gpui::App,
) -> gpui::Task<anyhow::Result<gpui::AnyWindowHandle>> {
    let opening = cx.open_window(gpui::WindowOptions::default(), move |_, cx| {
        cx.new(|_| SlotMarker(name))
    });
    cx.spawn(async move |_| Ok(opening.await?.into()))
}

/// The open marker windows, by name.
fn slot_markers(cx: &gpui::App) -> Vec<(gpui::WindowHandle<SlotMarker>, &'static str)> {
    cx.windows()
        .into_iter()
        .filter_map(|window| window.downcast::<SlotMarker>())
        .filter_map(|window| Some((window, window.read(cx).ok()?.0)))
        .collect()
}

#[derive(Clone, Copy)]
enum SlotStep {
    /// Ask for the window named this.
    Request(&'static str),
    /// Ask for a window that fails to open.
    Refuse,
    /// The owner forgets its window (the huddle ended).
    Clear,
    /// The user closes every open window.
    UserCloses,
    /// GPUI runs: pending windows are built and the slot's tasks finish.
    Park,
}

/// A single-window slot keeps exactly the window of its latest live request, whatever order
/// requests, failed opens, clears and the user closing the window come in.
#[gpui::test]
fn window_slot_keeps_only_the_latest_requests_window(cx: &mut gpui::TestAppContext) {
    use SlotStep::*;
    let (_root, app, cx) = mount_test_app(fixtures::load(), cx);
    let cases: [(&str, &[SlotStep], Option<&str>); 7] = [
        (
            "a request while one is opening waits for it",
            &[Request("a"), Request("b"), Park],
            Some("a"),
        ),
        (
            "a request while one is open reuses it",
            &[Request("a"), Park, Request("b"), Park],
            Some("a"),
        ),
        (
            "a window built after its slot was cleared is closed",
            &[Request("a"), Clear, Park],
            None,
        ),
        (
            "a request after a clear keeps only the newer window",
            &[Request("a"), Clear, Request("b"), Park],
            Some("b"),
        ),
        (
            "an older request failing leaves the newer one",
            &[Refuse, Clear, Request("b"), Park],
            Some("b"),
        ),
        (
            "a failed request frees the slot",
            &[Refuse, Park, Request("b"), Park],
            Some("b"),
        ),
        (
            "a window the user closed opens again",
            &[Request("a"), Park, UserCloses, Park, Request("b"), Park],
            Some("b"),
        ),
    ];
    for (case, steps, expected) in cases {
        for step in steps {
            match *step {
                Request(name) => cx.update(|window, cx| {
                    app.update(cx, |app, cx| {
                        app.show_window_slot(
                            "test",
                            |app| &mut app.prefs_window,
                            window,
                            cx,
                            move |_, _, cx| Some(open_slot_marker(name, cx)),
                        )
                    })
                }),
                Refuse => cx.update(|window, cx| {
                    app.update(cx, |app, cx| {
                        app.show_window_slot(
                            "test",
                            |app| &mut app.prefs_window,
                            window,
                            cx,
                            |_, _, _| Some(gpui::Task::ready(Err(anyhow::anyhow!("refused")))),
                        )
                    })
                }),
                Clear => cx
                    .update(|_, cx| app.update(cx, |app, _| app.prefs_window = WindowSlot::Closed)),
                UserCloses => cx.update(|_, cx| {
                    for (marker, _) in slot_markers(cx) {
                        let _ = marker.update(cx, |_, window, _| window.remove_window());
                    }
                }),
                Park => cx.run_until_parked(),
            }
        }
        let open: Vec<&str> =
            cx.update(|_, cx| slot_markers(cx).into_iter().map(|(_, name)| name).collect());
        let kept = cx.update(|_, cx| match app.read(cx).prefs_window {
            WindowSlot::Open(handle) => handle
                .downcast::<SlotMarker>()
                .and_then(|handle| Some(handle.read(cx).ok()?.0)),
            WindowSlot::Opening(_) => Some("<still opening>"),
            WindowSlot::Closed => None,
        });
        assert_eq!(open, Vec::from_iter(expected), "{case}: open windows");
        assert_eq!(kept, expected, "{case}: the slot");
        cx.update(|_, cx| {
            app.update(cx, |app, _| app.prefs_window = WindowSlot::Closed);
            for (marker, _) in slot_markers(cx) {
                let _ = marker.update(cx, |_, window, _| window.remove_window());
            }
        });
        cx.run_until_parked();
    }
}

#[gpui::test]
fn drafts_status_picker_emoji_gifs_and_activity_views_render_and_emit_events(
    cx: &mut gpui::TestAppContext,
) {
    use crate::activity::{ActivityEvent, ActivityFeed};
    use crate::drafts::{DraftsEvent, DraftsTab, DraftsView, Entry as DraftEntry};
    use crate::emoji::{EmojiPicker, EmojiPickerEvent, PickerTab};
    use crate::status::{StatusEvent, StatusPicker};
    use gpui::Modifiers;
    use slackless_core::api::GifItem;
    use std::cell::RefCell;
    use std::rc::Rc;

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });
    let mut fx = crate::fixtures::load();
    fx.sample = false;
    let ch0 = fx.channels[0].id.clone();
    let fx = Arc::new(fx);

    // 1. DraftsView: Drafts/Scheduled/Sent tabs render rows & empty states; clicking delete,
    //    Send now, Cancel, and row emits Deleted, SendNow, CancelScheduled, Open.
    let d_events: Rc<RefCell<Vec<&'static str>>> = Rc::new(RefCell::new(Vec::new()));
    let d_sub = d_events.clone();
    let d_slot: Rc<RefCell<Option<Entity<DraftsView>>>> = Rc::new(RefCell::new(None));
    let d_in = d_slot.clone();
    let d_win = cx.open_window(
        gpui::size(gpui::px(760.), gpui::px(560.)),
        move |window, cx| {
            let view = DraftsView::new(cx);
            cx.subscribe(&view, move |_, _, ev: &DraftsEvent, _| {
                let tag = match ev {
                    DraftsEvent::Open { .. } => "open",
                    DraftsEvent::SendNow(_) => "send_now",
                    DraftsEvent::EditScheduled(_) => "edit_sched",
                    DraftsEvent::RescheduleScheduled(_) => "reschedule_sched",
                    DraftsEvent::CancelScheduled(_) => "cancel_sched",
                    DraftsEvent::Deleted { .. } => "deleted",
                    DraftsEvent::Close => "close",
                };
                d_sub.borrow_mut().push(tag);
            })
            .detach();
            *d_in.borrow_mut() = Some(view.clone());
            gpui_kit::component::Root::new(view, window, cx)
        },
    );
    let drafts = d_slot.borrow_mut().take().unwrap();
    let mut vcx_d = gpui_kit::VisualTestContext::from_window(d_win.into(), cx);
    let mk_entry = |id: Option<&str>, text: &str, at: u64| DraftEntry {
        id: id.map(str::to_owned),
        workspace: 0,
        channel: ch0.clone(),
        thread_ts: None,
        label: "#general".into(),
        text: text.into(),
        at,
    };
    vcx_d.update(|window, cx| {
        drafts.update(cx, |v, cx| {
            v.set_draft(mk_entry(None, "wip message", 1_700_000_000), cx);
            v.schedule(mk_entry(Some("Q1"), "later send", 2_000_000_000), cx);
            v.schedule(mk_entry(Some("Q2"), "cancel me", 2_000_000_100), cx);
            v.record_sent(mk_entry(None, "sent hello", 1_700_000_000), cx);
            v.show(DraftsTab::Drafts, cx);
        });
        let _ = window.draw(cx);
    });
    let row_pt = vcx_d
        .debug_bounds("drafts-row-0")
        .expect("draft row")
        .center();
    vcx_d.simulate_click(row_pt, Modifiers::default());
    let del_pt = vcx_d
        .debug_bounds("draft-delete-0")
        .expect("draft delete")
        .center();
    vcx_d.simulate_click(del_pt, Modifiers::default());
    vcx_d.run_until_parked();
    vcx_d.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(vcx_d_draft_empty(&drafts, cx));
        drafts.update(cx, |v, cx| v.show(DraftsTab::Scheduled, cx));
        let _ = window.draw(cx);
    });
    let send_pt = vcx_d
        .debug_bounds("scheduled-send-0")
        .expect("send now")
        .center();
    vcx_d.simulate_click(send_pt, Modifiers::default());
    vcx_d.run_until_parked();
    vcx_d.update(|window, cx| {
        let _ = window.draw(cx);
    });
    let cancel_pt = vcx_d
        .debug_bounds("scheduled-cancel-0")
        .expect("cancel sched")
        .center();
    vcx_d.simulate_click(cancel_pt, Modifiers::default());
    vcx_d.run_until_parked();
    vcx_d.update(|window, cx| {
        let _ = window.draw(cx);
        drafts.update(cx, |v, cx| v.show(DraftsTab::Sent, cx));
        let _ = window.draw(cx);
    });
    for expected in ["open", "deleted", "send_now", "cancel_sched"] {
        assert!(
            d_events.borrow().contains(&expected),
            "DraftsView must emit {expected}, got {:?}",
            d_events.borrow()
        );
    }

    // 2. StatusPicker: recent & workspace suggestion click fills status, Save emits StatusEvent::Save.
    let s_events: Rc<RefCell<Vec<&'static str>>> = Rc::new(RefCell::new(Vec::new()));
    let s_sub = s_events.clone();
    let s_slot: Rc<RefCell<Option<Entity<StatusPicker>>>> = Rc::new(RefCell::new(None));
    let s_in = s_slot.clone();
    let s_fx = fx.clone();
    let s_win = cx.open_window(
        gpui::size(gpui::px(560.), gpui::px(640.)),
        move |window, cx| {
            let picker = StatusPicker::new(s_fx, window, cx);
            cx.subscribe(&picker, move |_, _, ev: &StatusEvent, _| {
                let tag = match ev {
                    StatusEvent::Save(_) => "save",
                    StatusEvent::Schedule(_) => "schedule",
                    StatusEvent::RemoveScheduled(_) => "rm_sched",
                    StatusEvent::Cancel => "cancel",
                };
                s_sub.borrow_mut().push(tag);
            })
            .detach();
            *s_in.borrow_mut() = Some(picker.clone());
            gpui_kit::component::Root::new(picker, window, cx)
        },
    );
    let sp = s_slot.borrow_mut().take().unwrap();
    let mut vcx_s = gpui_kit::VisualTestContext::from_window(s_win.into(), cx);
    vcx_s.update(|window, cx| {
        sp.update(cx, |p, cx| {
            p.edit(None, "Acme".into(), window, cx);
        });
        let _ = window.draw(cx);
    });
    let sug_pt = vcx_s
        .debug_bounds("status-suggestion-0")
        .expect("workspace status suggestion row")
        .center();
    vcx_s.simulate_click(sug_pt, Modifiers::default());
    vcx_s.run_until_parked();
    vcx_s.update(|window, cx| {
        let _ = window.draw(cx);
    });
    assert!(
        vcx_s.debug_bounds("status-suggestion-0").is_none(),
        "clicking a status suggestion must populate status text and replace suggestions with details"
    );

    // 3. EmojiPicker + GIFs tab: switch to GIFs, render loading -> results -> empty -> preset query banner -> click emits RunGiphy.
    let e_events: Rc<RefCell<Vec<&'static str>>> = Rc::new(RefCell::new(Vec::new()));
    let e_sub = e_events.clone();
    let e_slot: Rc<RefCell<Option<Entity<EmojiPicker>>>> = Rc::new(RefCell::new(None));
    let e_in = e_slot.clone();
    let fx_e = fx.clone();
    let e_win = cx.open_window(
        gpui::size(gpui::px(420.), gpui::px(540.)),
        move |window, cx| {
            let picker = EmojiPicker::new(fx_e, window, cx);
            cx.subscribe(&picker, move |_, _, ev: &EmojiPickerEvent, _| {
                let tag = match ev {
                    EmojiPickerEvent::Pick(_) => "pick",
                    EmojiPickerEvent::PickGif(_) => "pick_gif",
                    EmojiPickerEvent::SearchGifs(_) => "search_gifs",
                    EmojiPickerEvent::RunGiphy(_) => "run_giphy",
                    EmojiPickerEvent::ToneChanged(_) => "tone",
                };
                e_sub.borrow_mut().push(tag);
            })
            .detach();
            *e_in.borrow_mut() = Some(picker.clone());
            gpui_kit::component::Root::new(picker, window, cx)
        },
    );
    let ep = e_slot.borrow_mut().take().unwrap();
    let mut vcx_e = gpui_kit::VisualTestContext::from_window(e_win.into(), cx);
    vcx_e.update(|window, cx| {
        ep.update(cx, |p, cx| {
            p.open_tab(PickerTab::Gifs, true, window, cx);
        });
        let _ = window.draw(cx);
    });
    vcx_e.run_until_parked();
    assert!(
        e_events.borrow().contains(&"search_gifs"),
        "opening GIFs tab in live mode must emit SearchGifs"
    );
    vcx_e.update(|window, cx| {
        ep.update(cx, |p, cx| {
            p.set_gif_results(
                "",
                vec![GifItem {
                    id: "G1".into(),
                    title: "Party Parrot".into(),
                    url: "https://media.giphy.invalid/g1.gif".into(),
                    preview_url: "https://media.giphy.invalid/g1-prev.gif".into(),
                    still_url: "https://media.giphy.invalid/g1-still.png".into(),
                }],
                cx,
            );
        });
        let _ = window.draw(cx);
        ep.update(cx, |p, cx| {
            p.set_gif_results("", Vec::new(), cx);
        });
        let _ = window.draw(cx);
    });
    assert!(
        vcx_e.debug_bounds("gif-grid-empty").is_some(),
        "empty live GIF search must render gif-grid-empty"
    );

    // 4. ActivityView: step selection, open_selected emits Open, unread count updates cleanly.
    let a_events: Rc<RefCell<Vec<&'static str>>> = Rc::new(RefCell::new(Vec::new()));
    let a_sub = a_events.clone();
    let a_slot: Rc<RefCell<Option<Entity<ActivityFeed>>>> = Rc::new(RefCell::new(None));
    let a_in = a_slot.clone();
    let sample_fx = Arc::new(crate::fixtures::load());
    let a_win = cx.open_window(
        gpui::size(gpui::px(760.), gpui::px(600.)),
        move |window, cx| {
            let view = ActivityFeed::new(sample_fx, cx);
            cx.subscribe(&view, move |_, _, ev: &ActivityEvent, _| {
                let tag = match ev {
                    ActivityEvent::Open { .. } => "open",
                    ActivityEvent::Mark { .. } => "mark",
                    ActivityEvent::Archive { .. } => "archive",
                    ActivityEvent::Retry => "retry",
                    ActivityEvent::Refresh => "refresh",
                    ActivityEvent::LoadMore { .. } => "load_more",
                    ActivityEvent::ToggleSetting(_) => "toggle_setting",
                    ActivityEvent::OpenNotificationSettings => "open_notification_settings",
                    ActivityEvent::ViewsChanged => "views",
                    ActivityEvent::SaveForLater { .. } => "save_for_later",
                    ActivityEvent::CopyLink { .. } => "copy_link",
                    ActivityEvent::OpenInNewWindow { .. } => "open_in_new_window",
                };
                a_sub.borrow_mut().push(tag);
            })
            .detach();
            *a_in.borrow_mut() = Some(view.clone());
            gpui_kit::component::Root::new(view, window, cx)
        },
    );
    let act = a_slot.borrow_mut().take().unwrap();
    let mut vcx_a = gpui_kit::VisualTestContext::from_window(a_win.into(), cx);
    vcx_a.update(|window, cx| {
        let _ = window.draw(cx);
        act.update(cx, |v, cx| {
            v.step(true, cx);
            v.open_selected(cx);
        });
        let _ = window.draw(cx);
    });
    vcx_a.run_until_parked();
    assert!(
        a_events.borrow().contains(&"open"),
        "ActivityView::open_selected must emit ActivityEvent::Open"
    );
}

fn vcx_d_draft_empty(drafts: &Entity<crate::drafts::DraftsView>, cx: &gpui::App) -> bool {
    drafts.read(cx).draft_count() == 0
}

#[gpui::test]
fn apply_demo_routes_every_sample_demo_state_to_its_expected_surface(
    cx: &mut gpui::TestAppContext,
) {
    use gpui_kit::component::WindowExt as _;

    // Table-driven smoke+assertion check of every safe SLACKLESS_GUI_DEMO state in demo.rs.
    enum Expect {
        Dialog,
        PrefsSection(crate::preferences::Section),
        Page(MainPage),
        RightPane(&'static str),
        Tab(ConversationTab),
        Picker,
        UserMenu,
        Channel(&'static str),
        AnyRendered,
    }
    let cases: &[(&str, Expect)] = &[
        ("blockkit", Expect::Channel("C0ENG")),
        ("emoji", Expect::Picker),
        (
            "prefs",
            Expect::PrefsSection(crate::preferences::Section::Appearance),
        ),
        (
            "prefs:nav",
            Expect::PrefsSection(crate::preferences::Section::Navigation),
        ),
        (
            "prefs:advanced",
            Expect::PrefsSection(crate::preferences::Section::Advanced),
        ),
        ("stealth", Expect::AnyRendered),
        ("scheduled", Expect::AnyRendered),
        ("secret-guard", Expect::Dialog),
        ("revisions", Expect::Dialog),
        ("transcript", Expect::Dialog),
        ("profile", Expect::RightPane("profile")),
        ("self-profile", Expect::RightPane("profile")),
        ("status", Expect::Dialog),
        ("switcher", Expect::Dialog),
        ("menu", Expect::UserMenu),
        ("shortcuts", Expect::Dialog),
        ("drafts", Expect::Page(MainPage::Drafts)),
        ("side", Expect::AnyRendered),
        ("slash", Expect::AnyRendered),
        ("later", Expect::Page(MainPage::Later)),
        ("pins", Expect::RightPane("pins")),
        ("activity", Expect::Page(MainPage::Activity)),
        ("unreads", Expect::Page(MainPage::Unreads)),
        ("files", Expect::Page(MainPage::Files)),
        ("files:canvases", Expect::Page(MainPage::Files)),
        ("files:lists", Expect::Page(MainPage::Files)),
        ("threads", Expect::Page(MainPage::Threads)),
        ("huddles", Expect::Page(MainPage::Huddles)),
        ("directory", Expect::Page(MainPage::Directory)),
        ("tools", Expect::Page(MainPage::Tools)),
        ("cleanup", Expect::Dialog),
        ("compose", Expect::Page(MainPage::Compose)),
        ("details", Expect::Dialog),
        ("wsmenu", Expect::AnyRendered),
        ("typing", Expect::AnyRendered),
        ("message", Expect::AnyRendered),
        ("browser", Expect::Dialog),
        ("canvas", Expect::Tab(ConversationTab::Canvas)),
        ("list", Expect::Tab(ConversationTab::List)),
        ("search:deploy", Expect::Page(MainPage::Search)),
    ];

    let (root, app, cx) = mount_test_app(crate::fixtures::load(), cx);
    for (demo_name, expected) in cases {
        cx.update(|window, cx| {
            // Reset overlays/dialogs/pages before each demo case.
            if window.has_active_dialog(cx) {
                window.close_dialog(cx);
            }
            app.update(cx, |a, cx| {
                if a.workspace != 0 {
                    a.switch_workspace(0, window, cx);
                }
                a.user_menu_open = false;
                a.picker = None;
                a.set_right_pane(RightPane::None, cx);
                a.select_tab(ConversationTab::Messages, cx);
                let results = a.results.clone();
                super::demo::apply_demo(demo_name, &results, window, cx);
            });
            let _ = window.draw(cx);
        });
        cx.run_until_parked();
        cx.update(|window, cx| {
            let _ = window.draw(cx);
            let a = app.read(cx);
            match expected {
                Expect::Dialog => {
                    assert!(
                        window.has_active_dialog(cx),
                        "demo `{demo_name}` must open a dialog"
                    );
                }
                Expect::PrefsSection(sec) => {
                    assert_eq!(
                        a.preferences.read(cx).active_section(),
                        *sec,
                        "demo `{demo_name}` must focus Preferences section {sec:?}"
                    );
                }
                Expect::Page(p) => {
                    assert_eq!(a.page, *p, "demo `{demo_name}` must navigate to {p:?}");
                }
                Expect::RightPane("profile") => {
                    assert!(
                        matches!(a.right_pane, RightPane::Profile { .. }),
                        "demo `{demo_name}` must open Profile right pane"
                    );
                }
                Expect::RightPane("pins") => {
                    assert!(
                        matches!(a.right_pane, RightPane::Pins),
                        "demo `{demo_name}` must open Pins right pane"
                    );
                }
                Expect::RightPane(_) => {}
                Expect::Tab(tab) => {
                    assert_eq!(a.tab, *tab, "demo `{demo_name}` must select tab {tab:?}");
                }
                Expect::Picker => {
                    assert!(
                        a.picker.is_some(),
                        "demo `{demo_name}` must open emoji picker"
                    );
                }
                Expect::UserMenu => {
                    assert!(a.user_menu_open, "demo `{demo_name}` must open user menu");
                }
                Expect::Channel(ch) => {
                    assert_eq!(
                        a.channel.as_str(),
                        *ch,
                        "demo `{demo_name}` must select {ch}"
                    );
                }
                Expect::AnyRendered => {
                    assert!(!a.channel.as_str().is_empty());
                }
            }
        });
    }
    drop(root);
}

#[gpui::test]
fn status_picker_emoji_grid_clear_after_and_schedule_buttons_emit_events(
    cx: &mut gpui::TestAppContext,
) {
    use crate::status::{StatusEvent, StatusPicker};
    use gpui::Modifiers;
    use std::cell::RefCell;

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });
    let events: Rc<RefCell<Vec<&'static str>>> = Rc::new(RefCell::new(Vec::new()));
    let ev_sub = events.clone();
    let slot = Rc::new(RefCell::new(None));
    let slot_in = slot.clone();
    let fx = Arc::new(crate::fixtures::load());
    let win = cx.open_window(
        gpui::size(gpui::px(520.), gpui::px(760.)),
        move |window, cx| {
            let picker = StatusPicker::new(fx, window, cx);
            cx.subscribe(&picker, move |_, _, ev: &StatusEvent, _| {
                let tag = match ev {
                    StatusEvent::Save(_) => "save",
                    StatusEvent::Schedule(_) => "schedule",
                    StatusEvent::Cancel => "cancel",
                    StatusEvent::RemoveScheduled(_) => "remove_sched",
                };
                ev_sub.borrow_mut().push(tag);
            })
            .detach();
            *slot_in.borrow_mut() = Some(picker.clone());
            gpui_kit::base::Root::new(picker, window, cx)
        },
    );
    let picker = slot.borrow_mut().take().expect("StatusPicker");
    let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);

    // 1. Open emoji grid -> pick emoji 0 -> type text -> click schedule tomorrow & next week -> click Save.
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    let em_pt = vcx
        .debug_bounds("status-emoji")
        .expect("status-emoji")
        .center();
    vcx.simulate_click(em_pt, Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    let ch0 = vcx
        .debug_bounds("status-emoji-choice-0")
        .expect("status-emoji-choice-0")
        .center();
    vcx.simulate_click(ch0, Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        picker.update(cx, |p, cx| {
            p.edit(
                Some(&crate::status::UserStatus {
                    emoji: "rocket".into(),
                    text: "Deep focus".into(),
                    clear_after: 0,
                    expiration: None,
                    pause: true,
                    source: Default::default(),
                }),
                "Acme".into(),
                window,
                cx,
            );
        });
        let _ = window.draw(cx);
    });
    for sel in [
        "status-sched-1h",
        "status-sched-tomorrow",
        "status-sched-next-week",
    ] {
        let pt = vcx.debug_bounds(sel).expect(sel).center();
        vcx.simulate_click(pt, Modifiers::default());
        vcx.run_until_parked();
    }
    let save_pt = vcx
        .debug_bounds("status-save")
        .expect("status-save")
        .center();
    vcx.simulate_click(save_pt, Modifiers::default());
    let clr_pt = vcx
        .debug_bounds("status-clear")
        .expect("status-clear")
        .center();
    vcx.simulate_click(clr_pt, Modifiers::default());
    let can_pt = vcx
        .debug_bounds("status-cancel")
        .expect("status-cancel")
        .center();
    vcx.simulate_click(can_pt, Modifiers::default());
    vcx.run_until_parked();

    let recorded = events.borrow();
    assert_eq!(
        recorded.iter().filter(|&&e| e == "schedule").count(),
        3,
        "all 3 schedule buttons must emit StatusEvent::Schedule: {recorded:?}"
    );
    assert!(recorded.contains(&"save"));
    assert!(recorded.contains(&"cancel"));
}

#[test]
fn syntax_detect_and_highlight_preserves_byte_lengths_and_detects_all_languages() {
    use crate::syntax::{Lang, TokenKind, highlight, token_color};
    use gpui_kit::gpui::hsla;

    let cases: &[(Option<&str>, Option<&str>, &str, Lang)] = &[
        (
            Some("rs"),
            None,
            "pub fn add(a: i32) -> i32 { // hi\n a + 42 }",
            Lang::Rust,
        ),
        (
            Some("py"),
            None,
            "def greet(name):\n    # comment\n    return \"hi\"",
            Lang::Python,
        ),
        (
            Some("ts"),
            None,
            "export const x: number = 123; // note",
            Lang::Js,
        ),
        (
            Some("go"),
            None,
            "package main\nfunc main() { fmt.Println(\"ok\") }",
            Lang::Go,
        ),
        (Some("json"), None, "{\"ok\": true, \"n\": 42}", Lang::Json),
        (
            Some("yaml"),
            None,
            "service: api # note\nreplicas: 3",
            Lang::Yaml,
        ),
        (
            Some("toml"),
            None,
            "[package]\nname = \"app\"\nedition = \"2024\"",
            Lang::Toml,
        ),
        (
            Some("sql"),
            None,
            "SELECT id, name FROM users WHERE active = 1; -- ok",
            Lang::Sql,
        ),
        (
            Some("sh"),
            None,
            "#!/bin/bash\nexport FOO=\"bar\"\necho $FOO",
            Lang::Shell,
        ),
        (
            Some("html"),
            None,
            "<div class=\"card\"><!-- note -->Hi</div>",
            Lang::Xml,
        ),
        (
            Some("css"),
            None,
            ".btn { color: #ff00aa; margin: 8px; /* pad */ }",
            Lang::Css,
        ),
        (
            Some("diff"),
            None,
            "@@ -1,2 +1,2 @@\n-old\n+new",
            Lang::Diff,
        ),
        (
            Some("md"),
            None,
            "# Heading\n- **bold** and `code`",
            Lang::Markdown,
        ),
        (
            None,
            Some("Dockerfile"),
            "FROM rust:1.85\nRUN cargo build --release",
            Lang::Docker,
        ),
        (
            Some("hcl"),
            None,
            "resource \"aws_s3_bucket\" \"b\" { count = 2 }",
            Lang::Hcl,
        ),
        (
            Some("graphql"),
            None,
            "query GetUser($id: ID!) { user(id: $id) { name } }",
            Lang::Graphql,
        ),
        (
            Some("log"),
            None,
            "2026-12-15T10:00:00Z ERROR failed status=500",
            Lang::Log,
        ),
        (
            None,
            Some(".env"),
            "API_KEY=secret\n# comment\nPORT=8080",
            Lang::Ini,
        ),
        (
            Some("proto"),
            None,
            "syntax = \"proto3\";\nmessage Ping { int32 id = 1; }",
            Lang::Proto,
        ),
        (
            Some("http"),
            None,
            "GET /api/health HTTP/1.1\nHost: example.com",
            Lang::Http,
        ),
        (
            None,
            Some("Makefile"),
            "build:\n\tcargo build --release",
            Lang::Makefile,
        ),
        (
            Some("nix"),
            None,
            "{ pkgs }: let x = 1; in pkgs.hello",
            Lang::Nix,
        ),
        (
            Some("ps1"),
            None,
            "function Test-Ok { Write-Host \"ok\" }",
            Lang::PowerShell,
        ),
        (
            Some("php"),
            None,
            "<?php function hi($x) { return $x + 1; } ?>",
            Lang::Php,
        ),
        (
            Some("lua"),
            None,
            "local function f(x) return x + 1 end -- hi",
            Lang::Lua,
        ),
        (
            Some("ex"),
            None,
            "defmodule M do def run(x), do: x + 1 end",
            Lang::Elixir,
        ),
        (
            Some("scala"),
            None,
            "object App { val n: Int = 7 }",
            Lang::Scala,
        ),
        (
            Some("zig"),
            None,
            "const std = @import(\"std\"); pub fn main() void {}",
            Lang::Zig,
        ),
        (
            None,
            Some("nginx.conf"),
            "server { listen 80; root /var/www; # ok\n}",
            Lang::Nginx,
        ),
        (
            Some("cs"),
            None,
            "public class A { public int X => 1; }",
            Lang::CSharp,
        ),
        (
            Some("cpp"),
            None,
            "#include <vector>\nint main() { return 0; }",
            Lang::Cpp,
        ),
        (
            Some("java"),
            None,
            "public final class App { int n = 3; }",
            Lang::Java,
        ),
        (
            Some("kt"),
            None,
            "data class User(val id: Int)",
            Lang::Kotlin,
        ),
        (
            Some("swift"),
            None,
            "struct Point { let x: Double = 1.0 }",
            Lang::Swift,
        ),
        (
            None,
            Some("Gemfile"),
            "source 'https://rubygems.org'\ngem 'rack'",
            Lang::Ruby,
        ),
        (
            Some("unknown_ext"),
            None,
            "just plain text here",
            Lang::Plain,
        ),
    ];

    for &(hint, filename, code, expected) in cases {
        let detected = Lang::detect(hint, filename, code);
        assert_eq!(
            detected, expected,
            "detect({hint:?}, {filename:?}) mismatch"
        );
        let spans = highlight(detected, code);
        let total: usize = spans.iter().map(|(len, _)| *len).sum();
        assert_eq!(
            total,
            code.len(),
            "highlight({detected:?}) byte sum must equal input length"
        );
        if detected != Lang::Plain {
            assert!(
                spans.iter().any(|(_, k)| *k != TokenKind::Plain),
                "highlight({detected:?}) must emit at least one semantic token for `{code}`"
            );
        }
    }

    let fg = hsla(0., 0., 0.9, 1.);
    for dark in [false, true] {
        for kind in [
            TokenKind::Plain,
            TokenKind::Keyword,
            TokenKind::String,
            TokenKind::Number,
            TokenKind::Comment,
            TokenKind::Tag,
            TokenKind::Attr,
            TokenKind::Type,
            TokenKind::DiffAdd,
            TokenKind::DiffDel,
            TokenKind::DiffHunk,
        ] {
            let color = token_color(kind, dark, fg);
            assert!(
                color.a > 0.0,
                "token_color({kind:?}, dark={dark}) must be visible"
            );
        }
    }
}

#[gpui::test]
fn theme_presets_slack_theme_strings_and_huddle_stage_tokens_work(cx: &mut gpui::TestAppContext) {
    use crate::theme::{
        Palette, SlackTheme, activate_with, format_hex_rgb, format_slack_theme_string,
        huddle_stage_tokens, list_choice_color, palette_from_prefs, parse_hex_rgb,
        parse_slack_theme_string,
    };
    use gpui_kit::component::ActiveTheme as _;

    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::theme::init(cx);

        assert_eq!(parse_hex_rgb("#1A2B3C"), Some(0x1A2B3C));
        assert_eq!(format_hex_rgb(0x1A2B3C), "#1A2B3C");
        assert_eq!(parse_hex_rgb("not-hex"), None);

        let parsed = parse_slack_theme_string("#3F0E40,#350D36,#1164A3,#FFFFFF,#350D36,#FFFFFF,#2BAC76,#CD2553")
            .expect("8-color Slack theme string");
        assert_eq!(parsed, (0x3F0E40, 0x1164A3));
        assert!(parse_slack_theme_string("bad").is_none());

        for palette in Palette::NAMED {
            assert!(!palette.name().is_empty());
            for dark in [false, true] {
                let s = format_slack_theme_string(palette, dark);
                assert!(parse_slack_theme_string(&s).is_some(), "round-trip failed for {}", palette.name());
                let (sb, ac) = palette.swatch(dark);
                assert!(sb.a > 0.0 && ac.a > 0.0);
            }
        }

        assert!(palette_from_prefs(&serde_json::json!({"sidebar_theme": "aubergine"})).is_some());
        assert!(palette_from_prefs(&serde_json::json!({
            "sidebar_theme": "custom_theme",
            "sidebar_theme_custom_values": "#112233,#112233,#445566,#FFFFFF,#112233,#FFFFFF,#2BAC76,#CD2553"
        })).is_some());

        activate_with(
            SlackTheme::Dark,
            Palette::CustomHex {
                sidebar: 0x1E293B,
                accent: 0x38BDF8,
            },
            false,
            false,
            false,
            cx,
        );
        let theme = cx.theme().clone();
        for has_image in [false, true] {
            let tok = huddle_stage_tokens(has_image, &theme);
            assert!(tok.stage_solid.a > 0.0 && tok.tile_bg.a > 0.0);
        }
        for color_name in ["red", "orange", "yellow", "green", "blue", "purple", "pink", "gray", "unknown"] {
            assert!(list_choice_color(color_name, &theme).a > 0.0);
        }
    });
}

/// A dialog opened while writing a message keeps the typing inside it, and escaping it hands the
/// keyboard back to the composer: what the user types next lands in the draft.
#[gpui::test]
fn escaping_a_dialog_returns_typing_to_the_composer(cx: &mut gpui::TestAppContext) {
    type Open = fn(&gpui::Entity<App>, &mut gpui::Window, &mut gpui::App);
    let dialogs: [(&str, Open); 4] = [
        ("add a bookmark", |app, window, cx| {
            app.update(cx, |app, cx| app.open_link_dialog(window, cx))
        }),
        ("create a user group", |app, window, cx| {
            app.update(cx, |app, cx| app.open_create_usergroup_dialog(window, cx))
        }),
        ("create a section", |app, window, cx| {
            let sidebar = app.read(cx).sidebar.clone();
            sidebar.update(cx, |sidebar, cx| sidebar.open_section_dialog(window, cx));
        }),
        ("channel details", |app, window, cx| {
            app.update(cx, |app, cx| {
                let channel = app.channel.clone();
                app.open_channel_details(
                    &channel,
                    crate::channel_details::DetailsTab::About,
                    window,
                    cx,
                );
            })
        }),
    ];
    for (case, open) in dialogs {
        let (_root, app, cx) = mount_test_app(crate::fixtures::load(), cx);
        let draft = |cx: &mut gpui::VisualTestContext| {
            cx.update(|_, cx| app.read(cx).composer.read(cx).text())
        };
        cx.update(|window, cx| {
            let composer = app.read(cx).composer.clone();
            composer.update(cx, |composer, cx| composer.focus_input(window, cx));
        });
        cx.simulate_input("abc");
        cx.update(|window, cx| open(&app, window, cx));
        cx.run_until_parked();
        assert!(
            cx.update(|window, cx| window.has_active_dialog(cx)),
            "{case}: opens"
        );
        cx.simulate_input("x");
        assert_eq!(draft(cx), "abc", "{case}: the dialog keeps the typing");

        cx.simulate_keystrokes("escape");
        // The kit hands focus back once the dialog's exit animation has run.
        cx.executor()
            .advance_clock(std::time::Duration::from_secs(1));
        cx.run_until_parked();
        assert!(
            !cx.update(|window, cx| window.has_active_dialog(cx)),
            "{case}: Escape closes it"
        );
        cx.simulate_input("Z");
        assert_eq!(draft(cx), "abcZ", "{case}: typing is back in the draft");
    }
}

/// Focus mode's look follows focus mode, including a timed one running out on the poll.
#[gpui::test]
fn a_timed_focus_ending_turns_the_focus_look_off(cx: &mut gpui::TestAppContext) {
    let (_root, app, cx) = mount_test_app(crate::fixtures::load(), cx);
    let look = |cx: &mut gpui::VisualTestContext| app.read_with(cx, |app, _| app.applied_theme.4);
    cx.update(|_, cx| app.update(cx, |app, cx| app.set_focus(Some(0), cx)));
    assert!(look(cx), "focus mode turns the look on");
    cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            app.ws.self_state.focus_until = Some(crate::messages::now_secs() - 1);
            app.expire_focus(window, cx);
        })
    });
    assert!(!look(cx), "its end turns the look off");
}

/// Every workspace reads what Slack's snooze holds once the app starts, whatever its websocket
/// reported before the app was listening.
#[test]
fn a_workspace_reads_slacks_snooze_at_launch() {
    let mut ws = WorkspaceState::default().with_self(None);
    let (out, _) = ws.self_state.tick(false, 1_800_000_000, 0);
    assert!(out.contains(&Outgoing::ReadDnd));
}

/// Repeated RTM `Connecting` dial attempts during an outage must keep both active and background
/// workspaces offline (never flashing "Reconnected") until `Connected` actually lands.
#[gpui::test]
fn connection_connecting_during_outage_preserves_offline_until_connected(
    cx: &mut gpui::TestAppContext,
) {
    use slackless_core::rtm::ConnectionState;

    let (_root, app, cx) = mount_test_app(crate::fixtures::load(), cx);
    let reconnecting = |attempt| ConnectionState::Reconnecting {
        attempt,
        delay: Duration::from_secs(5),
        reason: "network unreachable".into(),
    };
    let connected = ConnectionState::Connected {
        fast_reconnect: false,
    };

    cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            // Active workspace: Connected -> Reconnecting -> Connecting -> Reconnecting -> Connected.
            app.on_core_event(&Event::Connection(connected.clone()), window, cx);
            assert!(!app.is_connection_offline());

            app.on_core_event(&Event::Connection(reconnecting(1)), window, cx);
            assert!(app.is_connection_offline());

            app.on_core_event(&Event::Connection(ConnectionState::Connecting), window, cx);
            assert!(
                app.is_connection_offline(),
                "Connecting dial during outage must keep active workspace offline"
            );
            assert!(matches!(
                app.ws.connection,
                Some(ConnectionState::Reconnecting { attempt: 1, .. })
            ));

            app.on_core_event(&Event::Connection(reconnecting(2)), window, cx);
            assert!(app.is_connection_offline());
            assert!(matches!(
                app.ws.connection,
                Some(ConnectionState::Reconnecting { attempt: 2, .. })
            ));

            app.on_core_event(&Event::Connection(connected.clone()), window, cx);
            assert!(!app.is_connection_offline());

            // Disconnected -> Connecting must also stay offline.
            app.on_core_event(
                &Event::Connection(ConnectionState::Disconnected {
                    reason: "auth".into(),
                }),
                window,
                cx,
            );
            assert!(app.is_connection_offline());
            app.on_core_event(&Event::Connection(ConnectionState::Connecting), window, cx);
            assert!(app.is_connection_offline());

            // Background workspace (slot 1): same offline preservation across Connecting retries.
            if app.slots.len() > 1 {
                app.on_workspace_event(1, &Event::Connection(connected.clone()), window, cx);
                app.on_workspace_event(1, &Event::Connection(reconnecting(1)), window, cx);
                app.on_workspace_event(
                    1,
                    &Event::Connection(ConnectionState::Connecting),
                    window,
                    cx,
                );
                assert!(
                    matches!(
                        app.slots[1].state.connection,
                        Some(ConnectionState::Reconnecting { attempt: 1, .. })
                    ),
                    "Connecting dial during outage must keep background workspace offline"
                );
                app.on_workspace_event(1, &Event::Connection(connected), window, cx);
                assert!(matches!(
                    app.slots[1].state.connection,
                    Some(ConnectionState::Connected { .. })
                ));
            }
        });
    });
}

/// Leaving `Files`, `To-dos`, or `Agents & tools` by switching the rail to `Home` or `DMs`
/// returns the main pane to the conversation transcript instead of leaving it stuck.
#[gpui::test]
fn leaving_rail_pages_via_home_or_dms_returns_to_channel(cx: &mut gpui::TestAppContext) {
    let (_root, app, cx) = mount_test_app(crate::fixtures::load(), cx);

    // 1. Files -> Home
    cx.update(|_, cx| app.update(cx, |app, cx| app.open_files(cx)));
    assert_eq!(app.read_with(cx, |a, _| a.page), MainPage::Files);
    cx.update(|_, cx| {
        let sb = app.read(cx).sidebar.clone();
        sb.update(cx, |s, cx| s.show_nav(NavItem::Home, cx));
    });
    cx.run_until_parked();
    assert_eq!(app.read_with(cx, |a, _| a.page), MainPage::Channel);

    // 2. To-dos -> DMs
    cx.update(|_, cx| app.update(cx, |app, cx| app.open_later(cx)));
    assert_eq!(app.read_with(cx, |a, _| a.page), MainPage::Later);
    cx.update(|_, cx| {
        let sb = app.read(cx).sidebar.clone();
        sb.update(cx, |s, cx| s.show_nav(NavItem::Dms, cx));
    });
    cx.run_until_parked();
    assert_eq!(app.read_with(cx, |a, _| a.page), MainPage::Channel);

    // 3. Agents & tools -> Home
    cx.update(|_, cx| app.update(cx, |app, cx| app.open_tools(cx)));
    assert_eq!(app.read_with(cx, |a, _| a.page), MainPage::Tools);
    cx.update(|_, cx| {
        let sb = app.read(cx).sidebar.clone();
        sb.update(cx, |s, cx| s.show_nav(NavItem::Home, cx));
    });
    cx.run_until_parked();
    assert_eq!(app.read_with(cx, |a, _| a.page), MainPage::Channel);
}

/// Catch-Up uses its own window title, `save_for_later` syncs saved state to `ThreadPanel`,
/// `sync_thread_bar` builds the Slack Connect bar for the thread's own channel even when viewing a
/// different channel, and `"Leave channel"` is gated on joined, non-general, non-archived channels.
#[gpui::test]
fn catchup_title_save_for_later_sync_thread_connect_bar_and_leave_guard(
    cx: &mut gpui::TestAppContext,
) {
    let (_root, app, cx) = mount_test_app(crate::fixtures::load(), cx);

    // 1. `can_leave_channel` guard.
    let base = Conversation {
        id: ChannelId::from("C0TEST"),
        name: Some("eng".into()),
        is_channel: true,
        is_member: true,
        ..Default::default()
    };
    assert!(!chrome::can_leave_channel(None));
    assert!(chrome::can_leave_channel(Some(&base)));
    assert!(!chrome::can_leave_channel(Some(&Conversation {
        is_member: false,
        ..base.clone()
    })));
    assert!(!chrome::can_leave_channel(Some(&Conversation {
        is_general: true,
        ..base.clone()
    })));
    assert!(!chrome::can_leave_channel(Some(&Conversation {
        is_archived: true,
        ..base
    })));

    cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            // 2. MainPage::CatchUp titles the window "Catch up - ..." instead of the prior channel.
            app.open_catchup(window, cx);
            assert!(
                app.window_title.starts_with("Catch up - "),
                "CatchUp window title must start with 'Catch up - ', got {:?}",
                app.window_title
            );

            // 3. save_for_later syncs saved state immediately to ThreadPanel.
            let ch = app.channel.clone();
            let ts = Ts::from("1760099999.000100");
            app.save_for_later(
                &crate::later::SaveRequest {
                    channel: ch.clone(),
                    ts: ts.clone(),
                    author: "Alice".into(),
                    text: "remember this".into(),
                    saved: true,
                    due: None,
                },
                cx,
            );
            assert!(
                app.thread.read(cx).is_saved_for_test(&ts),
                "save_for_later must sync saved state to ThreadPanel"
            );

            // 4. Slack Connect warning bar is built for an externally shared thread's OWN channel
            //    even while `self.channel` is a non-Connect channel.
            if let Some(ext) = app
                .fixtures
                .channels
                .iter()
                .find(|c| c.is_ext_shared)
                .map(|c| c.id.clone())
                && let Some(normal) = app
                    .fixtures
                    .channels
                    .iter()
                    .find(|c| !c.is_ext_shared)
                    .map(|c| c.id.clone())
            {
                app.select(normal, cx);
                assert!(app.connect_bar(cx).is_none());
                let orgs = app.external_orgs_for(&ext);
                assert!(
                    app.connect_bar_for(&ext, &orgs, cx).is_some(),
                    "Slack Connect bar must be built for the thread's own external channel"
                );
            }
        });
    });
}

/// Regression tests for:
/// 1. UnreadsView keystroke interceptor must NOT swallow modified keystrokes (`Shift+Esc` ->
///    `MarkAllRead`, `Alt+Down` -> `NextConversation`).
/// 2. `SearchEvent::Open` with `thread_ts: Some(root)` opens the thread panel at `root`.
/// 3. `DraftsEvent::Open` with `thread_ts: Some(root)` opens the thread panel, and sending a
///    thread reply records it in `DraftsView` with its `thread_ts`.
#[gpui::test]
fn unreads_modified_shortcuts_and_search_drafts_thread_routing(cx: &mut gpui::TestAppContext) {
    let mut fx = crate::fixtures::load();
    // Ensure at least two non-selected, non-muted conversations remain unread across step 1's
    // `Alt+Down` so step 2's `Shift+Esc` (`MarkAllRead`) is distinguishable from single-group `Esc`.
    fx.messages
        .entry(ChannelId::from("C0ENG"))
        .or_default()
        .push(Message {
            ts: Ts::from("1999999999.000100"),
            user: Some(UserId::from("U0ALICE")),
            text: "fresh unread engineering update".into(),
            ..Default::default()
        });
    let (_root, app, cx) = mount_test_app(fx, cx);

    // 1. On MainPage::Unreads, Alt+Down must reach NextConversation (leaving Unreads for Channel)
    //    instead of being swallowed by UnreadsView::handle_key("down").
    let initial_unreads = cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            app.open_unreads(window, cx);
            app.focus.focus(window, cx);
        });
        let _ = window.draw(cx);
        let unreads = app.read(cx).sidebar.read(cx).unread_ids();
        assert_eq!(app.read(cx).page, MainPage::Unreads);
        assert!(
            unreads.len() >= 2,
            "sample fixture must have at least 2 unread conversations, got {:?}",
            unreads
        );
        unreads
    });
    cx.simulate_keystrokes("alt-down");
    cx.run_until_parked();
    cx.update(|_, cx| {
        assert_eq!(
            app.read(cx).page,
            MainPage::Channel,
            "Alt+Down on Unreads must invoke NextConversation rather than being swallowed"
        );
    });

    // 2. On MainPage::Unreads, Shift+Esc must reach MarkAllRead (marking EVERY conversation read)
    //    instead of being swallowed by UnreadsView::handle_key("escape") (which marks only one).
    cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            app.preferences.update(cx, |prefs, cx| {
                let mut settings = prefs.settings().clone();
                settings.confirm_mark_all = false;
                prefs.load_settings(settings, window, cx);
            });
            app.open_unreads(window, cx);
            app.focus.focus(window, cx);
        });
        let _ = window.draw(cx);
    });
    cx.simulate_keystrokes("shift-escape");
    cx.run_until_parked();
    cx.update(|_, cx| {
        let remaining = app.read(cx).sidebar.read(cx).unread_ids();
        assert!(
            remaining.is_empty(),
            "Shift+Esc on Unreads must trigger MarkAllRead (started with {} unreads, {} left)",
            initial_unreads.len(),
            remaining.len()
        );
    });

    // 3. SearchEvent::Open for a thread reply opens the thread panel on the root message.
    let (thread_ch, root_ts, reply_ts) = cx.update(|_, cx| {
        let fx = &app.read(cx).fixtures;
        let ch = ChannelId::from("C0ENG");
        let root = fx
            .messages
            .get(&ch)
            .and_then(|msgs| msgs.iter().find(|m| m.reply_count.unwrap_or(0) > 0))
            .map(|m| m.ts.clone())
            .expect("C0ENG has a thread root");
        let reply = fx
            .threads
            .get(&(ch.clone(), root.clone()))
            .and_then(|replies| replies.first())
            .map(|m| m.ts.clone())
            .unwrap_or_else(|| Ts::from("1760000000.065432"));
        (ch, root, reply)
    });
    cx.update(|_, cx| {
        let results = app.read(cx).results.clone();
        results.update(cx, |_, cx| {
            cx.emit(crate::search::SearchEvent::Open {
                channel: thread_ch.clone(),
                thread_ts: Some(root_ts.clone()),
                ts: reply_ts.clone(),
            });
        });
    });
    cx.run_until_parked();
    cx.update(|_, cx| {
        let a = app.read(cx);
        assert_eq!(a.channel, thread_ch);
        assert!(
            a.right_pane.is_thread(),
            "SearchEvent::Open on a thread reply must open the thread panel"
        );
        assert_eq!(
            a.thread.read(cx).open_thread(),
            Some((thread_ch.clone(), root_ts.clone()))
        );
    });

    // 4. DraftsEvent::Open carrying thread_ts reopens the thread panel, and sending a thread reply
    //    records it in DraftsView's Sent tab with its thread_ts preserved.
    cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            app.close_thread(cx);
            assert!(!app.right_pane.is_thread());
            let ok = app.submit(
                messaging::OutgoingMessage {
                    workspace: app.workspace,
                    channel: thread_ch.clone(),
                    thread_ts: Some(root_ts.clone()),
                    broadcast: false,
                    content: composer::content_of("thread reply recorded", &app.fixtures),
                    files: None,
                    origin: messaging::OutgoingOrigin::ThreadPanel,
                },
                window,
                cx,
            );
            assert!(ok);
        });
        let drafts = app.read(cx).drafts.clone();
        drafts.update(cx, |_, cx| {
            cx.emit(crate::drafts::DraftsEvent::Open {
                workspace: 0,
                channel: thread_ch.clone(),
                thread_ts: Some(root_ts.clone()),
            });
        });
    });
    cx.run_until_parked();
    cx.update(|_, cx| {
        let a = app.read(cx);
        assert!(
            a.right_pane.is_thread(),
            "DraftsEvent::Open with thread_ts must open the thread panel"
        );
        assert_eq!(
            a.thread.read(cx).open_thread(),
            Some((thread_ch.clone(), root_ts.clone()))
        );
    });
}

#[gpui::test]
fn hidden_channel_notifies_and_visible_channel_suppresses_plain_and_thread_broadcast(
    cx: &mut gpui::TestAppContext,
) {
    let mut fx = fixtures::load();
    let me = fx.self_user.clone();
    let peer = fx
        .people()
        .find(|u| u.id != me && !u.is_bot)
        .expect("peer user")
        .id
        .clone();
    let eng = ChannelId::from("C0ENG");
    fx.notify_levels
        .insert(eng.clone(), NotifyLevel::Everything);

    let (root, app, cx) = mount_test_app(fx, cx);
    cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            app.preferences.update(cx, |p, cx| {
                let mut s = p.settings().clone();
                s.desktop_notifications = true;
                s.schedule_enabled = false;
                s.notify_level = 0;
                s.thread_replies = true;
                p.load_settings(s, window, cx);
            });
            app.select(eng.clone(), cx);

            let plain = Message {
                ts: Ts::from("1700000200.000100"),
                user: Some(peer.clone()),
                text: "hello channel".to_owned(),
                ..Default::default()
            };
            let broadcast_reply = Message {
                ts: Ts::from("1700000201.000100"),
                thread_ts: Some(Ts::from("1700000100.000100")),
                parent_user_id: Some(me.clone()),
                subtype: Some(slackless_core::types::MessageSubtype::ThreadBroadcast),
                user: Some(peer.clone()),
                text: "broadcast to channel".to_owned(),
                ..Default::default()
            };

            // 1. Viewing MainPage::Channel on C0ENG with an active window suppresses both
            //    plain messages and ThreadBroadcast replies.
            assert_eq!(app.page, MainPage::Channel);
            assert_eq!(app.channel, eng);
            assert!(
                !app.should_notify_with_window_active(&eng, &plain, true, cx),
                "visible active channel must suppress plain message"
            );
            assert!(
                !app.should_notify_with_window_active(&eng, &broadcast_reply, true, cx),
                "visible active channel must suppress ThreadBroadcast reply"
            );

            // 2. When the window is inactive, even the open MainPage::Channel notifies.
            assert!(
                app.should_notify_with_window_active(&eng, &plain, false, cx),
                "inactive window must notify for plain message in open channel"
            );
            assert!(
                app.should_notify_with_window_active(&eng, &broadcast_reply, false, cx),
                "inactive window must notify for ThreadBroadcast in open channel"
            );

            // 3. Navigating to full-column pages leaves self.channel == C0ENG hidden behind
            //    another page: active-window notifications must NOT be suppressed.
            for page in [
                MainPage::CatchUp,
                MainPage::Threads,
                MainPage::Later,
                MainPage::Search,
            ] {
                app.page = page;
                assert_eq!(app.channel, eng);
                assert!(
                    app.should_notify_with_window_active(&eng, &plain, true, cx),
                    "hidden channel behind {page:?} must still notify"
                );
                assert!(
                    app.should_notify_with_window_active(&eng, &broadcast_reply, true, cx),
                    "ThreadBroadcast for hidden channel behind {page:?} must still notify"
                );
            }

            // 4. Returning to MainPage::Channel restores active-window suppression for both.
            app.page = MainPage::Channel;
            assert!(!app.should_notify_with_window_active(&eng, &plain, true, cx));
            assert!(!app.should_notify_with_window_active(&eng, &broadcast_reply, true, cx));
        });
    });
    drop(root);
}

#[gpui::test]
fn active_workspace_file_only_message_notification_falls_back_to_file_title_name_or_default(
    cx: &mut gpui::TestAppContext,
) {
    use std::sync::Mutex;

    struct NotifyRecorder {
        delivered: Arc<Mutex<Vec<(String, String)>>>,
    }
    impl slackless_platform::Notifier for NotifyRecorder {
        fn notify(&self, title: &str, body: &str) {
            self.delivered
                .lock()
                .expect("recorder lock")
                .push((title.to_owned(), body.to_owned()));
        }
    }
    impl slackless_platform::BadgeSetter for NotifyRecorder {
        fn set_badge(&self, _label: Option<&str>) {}
    }
    impl slackless_platform::IconSetter for NotifyRecorder {
        fn set_icon(&self, _png: &[u8]) {}
    }
    impl slackless_platform::AboutPanel for NotifyRecorder {
        fn show_about(&self) {}
    }
    impl slackless_platform::FullScreenItem for NotifyRecorder {
        fn drop_system_full_screen_item(&self) {}
    }
    impl slackless_platform::SoundPlayer for NotifyRecorder {
        fn play_sound(&self, _data: &[u8]) {}
    }
    impl slackless_platform::StatusBarItem for NotifyRecorder {
        fn update_status_bar(
            &self,
            _icon_png: Option<&[u8]>,
            _state: &slackless_platform::StatusBarState,
        ) {
        }
        fn take_status_bar_action(&self) -> Option<slackless_platform::StatusBarAction> {
            None
        }
    }
    impl slackless_platform::AttentionRequester for NotifyRecorder {
        fn request_attention(&self, _critical: bool) {}
    }
    impl slackless_platform::SpellChecker for NotifyRecorder {
        fn check_spelling(
            &self,
            _text: &str,
            _language: Option<&str>,
        ) -> Vec<slackless_platform::Misspelling> {
            Vec::new()
        }
        fn spelling_guesses(&self, _word: &str, _language: Option<&str>) -> Vec<String> {
            Vec::new()
        }
        fn learn_word(&self, _word: &str) {}
    }
    impl slackless_platform::ShellOpener for NotifyRecorder {
        fn open_file(&self, _path: &std::path::Path) -> Result<(), String> {
            Ok(())
        }
        fn reveal_in_file_manager(&self, _path: &std::path::Path) -> Result<(), String> {
            Ok(())
        }
        fn open_url_in_browser(
            &self,
            _url: &str,
            _browser: slackless_platform::BrowserApp,
        ) -> bool {
            false
        }
    }
    impl slackless_platform::LaunchAtLogin for NotifyRecorder {
        fn set_launch_at_login(&self, _enabled: bool) {}
    }
    impl slackless_platform::CalendarProvider for NotifyRecorder {
        fn is_calendar_busy(&self) -> Option<bool> {
            None
        }
    }
    impl slackless_platform::SpeechAnnouncer for NotifyRecorder {
        fn announce(&self, _text: &str) {}
    }

    let mut fx = fixtures::load();
    let me = fx.self_user.clone();
    let peer = fx
        .people()
        .find(|u| u.id != me && !u.is_bot)
        .expect("peer user")
        .id
        .clone();
    let eng = ChannelId::from("C0ENG");
    fx.notify_levels
        .insert(eng.clone(), NotifyLevel::Everything);

    let delivered = Arc::new(Mutex::new(Vec::new()));
    let (root, app, cx) = mount_test_app(fx, cx);
    cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            app.os = Rc::new(NotifyRecorder {
                delivered: Arc::clone(&delivered),
            });
            app.preferences.update(cx, |p, cx| {
                let mut s = p.settings().clone();
                s.desktop_notifications = true;
                s.show_preview = true;
                s.schedule_enabled = false;
                s.notify_level = 0;
                p.load_settings(s, window, cx);
            });
            app.select(ChannelId::from("C0DESIGN"), cx);

            let msg_with_title = Message {
                ts: Ts::from("1700000300.000100"),
                user: Some(peer.clone()),
                text: String::new(),
                files: vec![File {
                    id: slackless_core::types::FileId::from("F0Q4"),
                    title: Some("Q4.pdf".to_owned()),
                    name: Some("q4_raw.pdf".to_owned()),
                    ..Default::default()
                }],
                ..Default::default()
            };
            app.message_posted(&eng, &msg_with_title, window, cx);

            let msg_with_name = Message {
                ts: Ts::from("1700000301.000100"),
                user: Some(peer.clone()),
                text: "   ".to_owned(),
                files: vec![File {
                    id: slackless_core::types::FileId::from("F0NAME"),
                    title: None,
                    name: Some("notes.txt".to_owned()),
                    ..Default::default()
                }],
                ..Default::default()
            };
            app.message_posted(&eng, &msg_with_name, window, cx);

            let msg_unnamed_file = Message {
                ts: Ts::from("1700000302.000100"),
                user: Some(peer.clone()),
                text: String::new(),
                files: vec![File {
                    id: slackless_core::types::FileId::from("F0ANON"),
                    title: None,
                    name: None,
                    ..Default::default()
                }],
                ..Default::default()
            };
            app.message_posted(&eng, &msg_unnamed_file, window, cx);

            let msg_empty = Message {
                ts: Ts::from("1700000303.000100"),
                user: Some(peer.clone()),
                text: String::new(),
                files: Vec::new(),
                ..Default::default()
            };
            app.message_posted(&eng, &msg_empty, window, cx);
        });
    });

    let records = delivered.lock().expect("recorder lock");
    assert_eq!(records.len(), 4);
    assert!(
        records[0].1.contains("Q4.pdf"),
        "file-only notification must include file title, got {:?}",
        records[0].1
    );
    assert!(
        records[1].1.contains("notes.txt"),
        "file-only notification must fall back to file name, got {:?}",
        records[1].1
    );
    assert!(
        records[2].1.contains("Shared a file"),
        "unnamed file-only notification must fall back to 'Shared a file', got {:?}",
        records[2].1
    );
    assert!(
        records[3].1.contains("New message"),
        "empty text + no files notification must fall back to 'New message', got {:?}",
        records[3].1
    );
    drop(root);
}

#[gpui::test]
fn update_check_guards_stale_gen_and_downloading_and_dismiss_syncs_preferences(
    cx: &mut gpui::TestAppContext,
) {
    use crate::updater::{ReleaseInfo, UpdateState};

    let sample_release = |ver: &str| ReleaseInfo {
        version: ver.to_owned(),
        html_url: format!("https://github.com/ankarhem/slackless/releases/tag/v{ver}"),
        asset_name: "slackless.tar.gz".to_owned(),
        download_url: "https://example.com/slackless.tar.gz".to_owned(),
        sha256_url: None,
        notes: vec!["Fix bugs".to_owned()],
        is_prerelease: false,
    };

    let (root, app, cx) = mount_test_app(fixtures::load(), cx);

    // 1. Stale generation and Downloading state both reject incoming check outcomes.
    cx.update(|_, cx| {
        app.update(cx, |app, cx| {
            let gen1 = app.next_update_check_gen(cx);
            let gen2 = app.next_update_check_gen(cx);
            app.update_state = UpdateState::Checking;
            app.sync_update_ui(cx);

            assert!(
                !app.apply_update_check_outcome(gen1, false, Ok(None), cx),
                "stale generation must not overwrite newer manual check"
            );
            assert!(matches!(app.update_state, UpdateState::Checking));

            assert!(
                app.apply_update_check_outcome(gen2, true, Ok(Some(sample_release("9.9.9"))), cx),
                "current generation must apply Available release"
            );
            assert!(matches!(app.update_state, UpdateState::Available(_)));

            let gen3 = app.next_update_check_gen(cx);
            app.update_state = UpdateState::Downloading("9.9.9".to_owned());
            app.sync_update_ui(cx);
            assert!(
                !app.apply_update_check_outcome(gen3, false, Ok(None), cx),
                "check outcome arriving during Downloading must be ignored"
            );
            assert!(
                !app.apply_update_check_outcome(gen3, true, Err("network".to_owned()), cx),
                "error outcome arriving during Downloading must be ignored"
            );
            assert!(matches!(app.update_state, UpdateState::Downloading(_)));
        });
    });

    // 2. Dismissing Error banner syncs Preferences to Idle (adv-upd-check, not adv-upd-retry).
    cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            app.available_update = None;
            app.update_state = UpdateState::Error("offline".to_owned());
            app.sync_update_ui(cx);
        });
        let _ = window.draw(cx);
    });
    let close_err = cx
        .debug_bounds("update-banner-close-err")
        .expect("error banner close button")
        .center();
    cx.simulate_click(close_err, gpui::Modifiers::default());
    cx.run_until_parked();
    cx.update(|window, cx| {
        assert!(matches!(app.read(cx).update_state, UpdateState::Idle));
        let prefs = app.read(cx).preferences.clone();
        prefs.update(cx, |p, cx| p.show(Section::Advanced, cx));
        window.open_dialog(cx, move |dialog, _, _| {
            dialog.w(px(720.)).child(prefs.clone())
        });
        let _ = window.draw(cx);
    });
    assert!(
        cx.debug_bounds("adv-upd-retry").is_none(),
        "Preferences must no longer render Error state after dismissing error banner"
    );
    assert!(
        cx.debug_bounds("adv-upd-check").is_some(),
        "Preferences must sync to Idle after dismissing error banner"
    );
    cx.update(|window, cx| window.close_dialog(cx));

    // 3. Dismissing Available banner syncs Preferences to Idle with cached available_update
    //    (renders adv-upd-download-cached instead of adv-upd-download).
    cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            let rel = sample_release("9.9.9");
            app.available_update = Some(rel.clone());
            app.update_state = UpdateState::Available(rel);
            app.sync_update_ui(cx);
        });
        let _ = window.draw(cx);
    });
    let dismiss_avail = cx
        .debug_bounds("update-banner-dismiss")
        .expect("available banner dismiss button")
        .center();
    cx.simulate_click(dismiss_avail, gpui::Modifiers::default());
    cx.run_until_parked();
    cx.update(|window, cx| {
        assert!(matches!(app.read(cx).update_state, UpdateState::Idle));
        assert_eq!(app.read(cx).update_dismissed.as_deref(), Some("9.9.9"));
        let prefs = app.read(cx).preferences.clone();
        prefs.update(cx, |p, cx| p.show(Section::Advanced, cx));
        window.open_dialog(cx, move |dialog, _, _| {
            dialog.w(px(720.)).child(prefs.clone())
        });
        let _ = window.draw(cx);
    });
    assert!(
        cx.debug_bounds("adv-upd-download").is_none(),
        "Preferences must leave Available state after dismissing available banner"
    );
    assert!(
        cx.debug_bounds("adv-upd-download-cached").is_some(),
        "Preferences must sync to Idle (with cached release) after dismissing available banner"
    );
    drop(root);
}

#[gpui::test]
fn calling_app_launch_and_disconnect_preserve_app_id(cx: &mut gpui::TestAppContext) {
    use slackless_core::domain::calling::{CallMode, CallingApp};
    use std::sync::Mutex;

    let team_id = slackless_core::types::TeamId::from("T0CALL");
    let mut store = slackless_core::store::Store::open_in_memory().expect("in-memory store");
    store
        .upsert_team(
            &team_id,
            &Team {
                id: team_id.clone(),
                name: "CallCo".to_owned(),
                ..Default::default()
            },
        )
        .expect("upsert team");
    store
        .upsert_conversation(
            &team_id,
            &Conversation {
                id: ChannelId::from("C0ENG"),
                name: Some("eng".to_owned()),
                is_channel: true,
                is_member: true,
                ..Default::default()
            },
        )
        .expect("upsert channel");
    let shared: SharedStore = Arc::new(Mutex::new(store));
    let session = slackless_core::auth::Session {
        team_id,
        user_id: UserId::from("U0ME"),
        workspace_url: "https://callco.slack.com".to_owned(),
        xoxc_token: "xoxc-test".to_owned(),
        d_cookie: "xoxd-test".to_owned(),
    };
    let (bridge, core) = cx.update(|cx| CoreBridge::test_harness(session, shared, cx));
    let fx = bridge.snapshot(&HashMap::new()).expect("snapshot");
    let (root, app, cx) = mount_app(fx, vec![bridge], cx);
    let _ = core.drain_commands();

    // 1. launch_calling_app preserves app_id on MessagingCommand::RunCommand.
    let zoom = CallingApp {
        id: "zoom".to_owned(),
        name: "Zoom".to_owned(),
        command: "/zoom".to_owned(),
        app_id: Some("A0ZOOMAPP".to_owned()),
        supports_audio_only: true,
        logout_command: None,
    };
    cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            app.launch_calling_app(&zoom, CallMode::Video, "Sprint", window, cx);
        });
    });
    let cmds = core.drain_commands();
    assert!(
        cmds.iter().any(|c| matches!(
            c,
            Command::Messaging(MessagingCommand::RunCommand {
                command,
                args,
                app_id,
                ..
            }) if command == "/zoom" && args == "Sprint" && app_id.as_deref() == Some("A0ZOOMAPP")
        )),
        "launch_calling_app must forward app_id Some(\"A0ZOOMAPP\"), got: {cmds:?}"
    );

    // 2. CallingAppLauncher disconnect button preserves selected.app_id through run_slash.
    let teams = CallingApp {
        id: "teams".to_owned(),
        name: "Microsoft Teams".to_owned(),
        command: "/teams-calls".to_owned(),
        app_id: Some("A0TEAMSAPP".to_owned()),
        supports_audio_only: true,
        logout_command: Some("/teams-calls logout".to_owned()),
    };
    cx.update(|window, cx| {
        let launcher =
            dialogs::workflow::CallingAppLauncher::new(app.downgrade(), vec![teams], window, cx);
        window.open_dialog(cx, move |dialog, _, _| {
            dialog
                .title("Start a call")
                .w(px(460.))
                .child(launcher.clone())
        });
        let _ = window.draw(cx);
    });
    let logout_pt = cx
        .debug_bounds("call-app-logout")
        .expect("call-app-logout button")
        .center();
    cx.simulate_click(logout_pt, gpui::Modifiers::default());
    cx.run_until_parked();
    let cmds = core.drain_commands();
    assert!(
        cmds.iter().any(|c| matches!(
            c,
            Command::Messaging(MessagingCommand::RunCommand {
                command,
                args,
                app_id,
                ..
            }) if command == "/teams-calls"
                && args == "logout"
                && app_id.as_deref() == Some("A0TEAMSAPP")
        )),
        "CallingAppLauncher disconnect must forward app_id Some(\"A0TEAMSAPP\"), got: {cmds:?}"
    );
    drop(root);
}

#[gpui::test]
fn compact_storage_guards_duplicate_runs_and_suppresses_stale_workspace_toast(
    cx: &mut gpui::TestAppContext,
) {
    let (bridge_a, _store_a) = memory_workspace("T0ALPHA", &["C0A"], &[]);
    let (bridge_b, _store_b) = memory_workspace("T0BETA", &["C0B"], &[]);
    let mut fx = bridge_a.snapshot(&HashMap::new()).expect("snapshot A");
    fx.set_rail_workspaces(vec![
        bridge_a.team_summary().expect("team A"),
        bridge_b.team_summary().expect("team B"),
    ]);
    let (root, app, cx) = mount_app(fx, vec![bridge_a, bridge_b], cx);

    // 1. Duplicate compact_storage calls while in flight are ignored: only one toast fires,
    //    and the in-flight flag clears once compaction completes.
    let before_toasts = cx.update(|window, cx| window.notifications(cx).len());
    cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            app.compact_storage(window, cx);
            assert!(
                app.ws.compacting_storage,
                "first compact_storage call must mark compaction in flight"
            );
            app.compact_storage(window, cx);
            assert!(app.ws.compacting_storage);
        });
    });
    cx.run_until_parked();
    cx.update(|window, cx| {
        assert!(
            !app.read(cx).ws.compacting_storage,
            "compacting_storage must clear after completion"
        );
        assert_eq!(
            window.notifications(cx).len(),
            before_toasts + 1,
            "duplicate compact_storage call must not run a second VACUUM or toast twice"
        );
    });

    // 2. Completing a compaction for a workspace that is no longer active clears that workspace's
    //    parked in-flight flag and suppresses the toast on the newly active workspace.
    let toasts_before_switch = cx.update(|window, cx| window.notifications(cx).len());
    cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            app.ws.compacting_storage = true;
            app.switch_workspace(1, window, cx);
            assert_eq!(
                app.bridge.team_id(),
                Some(&slackless_core::types::TeamId::from("T0BETA"))
            );
            assert!(
                app.slots[0].state.compacting_storage,
                "T0ALPHA in-flight flag must be preserved while parked"
            );
            assert!(
                !app.ws.compacting_storage,
                "T0BETA must not inherit T0ALPHA's in-flight flag"
            );

            // Stale Ok completion for T0ALPHA clears T0ALPHA's flag and suppresses toast.
            app.finish_compact_storage(
                &slackless_core::types::TeamId::from("T0ALPHA"),
                Ok(4096),
                window,
                cx,
            );
            assert!(
                !app.slots[0].state.compacting_storage,
                "stale Ok completion must still clear T0ALPHA's parked in-flight flag"
            );

            // Stale Err completion for T0ALPHA also clears flag and suppresses toast.
            app.slots[0].state.compacting_storage = true;
            app.finish_compact_storage(
                &slackless_core::types::TeamId::from("T0ALPHA"),
                Err("locked".to_owned()),
                window,
                cx,
            );
            assert!(
                !app.slots[0].state.compacting_storage,
                "stale Err completion must still clear T0ALPHA's parked in-flight flag"
            );
        });
    });
    cx.run_until_parked();
    assert_eq!(
        cx.update(|window, cx| window.notifications(cx).len()),
        toasts_before_switch,
        "stale workspace compaction completion must not toast on the active workspace"
    );
    drop(root);
}

#[gpui::test]
fn huddle_invite_notification_routes_newly_seen_active_huddle_channel(
    cx: &mut gpui::TestAppContext,
) {
    let (bridge_a, _store_a) = memory_workspace("T0ALPHA", &["C0A"], &[]);
    let (bridge_b, _store_b) = memory_workspace("T0BETA", &["C0B"], &[]);
    let mut fx = bridge_a.snapshot(&HashMap::new()).expect("snapshot A");
    fx.set_rail_workspaces(vec![
        bridge_a.team_summary().expect("team A"),
        bridge_b.team_summary().expect("team B"),
    ]);
    let (root, app, cx) = mount_app(fx, vec![bridge_a, bridge_b], cx);

    let new_dm_b = ChannelId::from("D0NEWB");
    let unseen_dm_b = ChannelId::from("D0UNSEEN");
    let new_dm_a = ChannelId::from("D0NEWA");
    let ghost_dm = ChannelId::from("D0GHOST");

    cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            // Populate active_huddles on background workspace 1 for a newly seen DM absent
            // from fixtures and counts.
            app.slots[1]
                .state
                .active_huddles
                .insert(new_dm_b.clone(), vec![UserId::from("U0ALICE")]);

            // 1. Workspace-scoped tag switches to workspace 1 and selects the new active-huddle DM.
            let scoped_active =
                parse_notification_target("huddle-invite:1:D0NEWB:R0CALL1").expect("scoped tag");
            app.route_notification_target(scoped_active, window, cx);
            assert_eq!(app.workspace, 1);
            assert_eq!(
                app.channel, new_dm_b,
                "workspace-scoped HuddleInvite must select newly seen active_huddles channel"
            );

            // 2. Workspace-scoped tag also selects a brand-new DM not yet in fixtures/counts/active_huddles.
            let scoped_unseen =
                parse_notification_target("huddle-invite:1:D0UNSEEN:R0CALL2").expect("unseen tag");
            app.route_notification_target(scoped_unseen, window, cx);
            assert_eq!(app.workspace, 1);
            assert_eq!(
                app.channel, unseen_dm_b,
                "workspace-scoped HuddleInvite must navigate directly after switching workspace"
            );

            // 3. Switch back to workspace 0; legacy tag (workspace: None) locates D0NEWB via
            //    slot.state.active_huddles and selects it via ws.active_huddles.
            app.switch_workspace(0, window, cx);
            assert_eq!(app.workspace, 0);
            assert!(app.slots[1].state.active_huddles.contains_key(&new_dm_b));
            let legacy_bg =
                parse_notification_target("huddle-invite:D0NEWB:R0CALL1").expect("legacy bg tag");
            app.route_notification_target(legacy_bg, window, cx);
            assert_eq!(
                app.workspace, 1,
                "legacy HuddleInvite must find owner workspace via slot.state.active_huddles"
            );
            assert_eq!(
                app.channel, new_dm_b,
                "legacy HuddleInvite must select channel present in ws.active_huddles"
            );

            // 4. Legacy tag for a newly seen active_huddles channel on the active workspace selects it.
            app.switch_workspace(0, window, cx);
            app.ws
                .active_huddles
                .insert(new_dm_a.clone(), vec![UserId::from("U0BOB")]);
            let legacy_active =
                parse_notification_target("huddle-invite:D0NEWA:R0CALL3").expect("legacy fg tag");
            app.route_notification_target(legacy_active, window, cx);
            assert_eq!(app.workspace, 0);
            assert_eq!(
                app.channel, new_dm_a,
                "legacy HuddleInvite must select active workspace channel present only in active_huddles"
            );

            // 5. Legacy tag for an unknown channel not in any workspace's fixtures/counts/active_huddles
            //    must not switch workspace or clobber the open channel.
            let legacy_ghost =
                parse_notification_target("huddle-invite:D0GHOST:R0CALL4").expect("ghost tag");
            app.route_notification_target(legacy_ghost, window, cx);
            assert_eq!(app.workspace, 0);
            assert_eq!(
                app.channel, new_dm_a,
                "legacy HuddleInvite for unknown channel {ghost_dm} must not navigate"
            );
        });
    });
    drop(root);
}
