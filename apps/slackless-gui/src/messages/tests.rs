use super::render::*;
use super::rows::membership_run;
use gpui_kit::gpui::TextLayout;
use slackless_core::domain::mrkdwn::parse_mrkdwn_spans;
use std::cell::RefCell;

use gpui_kit::base::TextSelection;
use gpui_kit::gpui::{
    Entity, Font, Hsla, Modifiers, MouseButton, Render, TestAppContext, VisualTestContext, Window,
    point, px,
};

use super::*;

// The paragraphs recent frames painted, with their layouts, so tests can find where
// rendered text sits (gpui-base's own tests read this off its private window state).
thread_local! {
    static PAINTED: RefCell<Vec<(SharedString, TextLayout)>> = const { RefCell::new(Vec::new()) };
}

pub(super) fn record_painted_paragraph(text: &SharedString, layout: &TextLayout) {
    PAINTED.with(|painted| painted.borrow_mut().push((text.clone(), layout.clone())));
}

/// The middle of the character at `index` of the painted `text` (matching either a full
/// paragraph or a `\n`-delimited line inside a multi-line painted paragraph, such as a chunked
/// snippet card).
fn painted_position(text: &str, index: usize, window: &Window, cx: &App) -> Point<Pixels> {
    let (base_offset, layout) = PAINTED
        .with(|painted| {
            let borrowed = painted.borrow();
            borrowed
                .iter()
                .rev()
                .find(|(painted, _)| painted.as_ref() == text)
                .map(|(_, layout)| (0usize, layout.clone()))
                .or_else(|| {
                    borrowed.iter().rev().find_map(|(painted, layout)| {
                        let mut offset = 0usize;
                        for line in painted.split('\n') {
                            if line == text {
                                return Some((offset, layout.clone()));
                            }
                            offset += line.len() + 1;
                        }
                        None
                    })
                })
        })
        .unwrap_or_else(|| panic!("{text:?} was not painted"));
    let position = layout
        .position_for_index(base_offset + index)
        .unwrap_or_else(|| panic!("{text:?} has no character {index}"));
    let _ = (window, cx);
    point(position.x + px(1.), position.y + layout.line_height() / 2.)
}

fn selected_text(cx: &mut VisualTestContext) -> String {
    cx.update(|window, cx| {
        let _ = window.draw(cx);
        TextSelection::selected_text(window, cx)
    })
}

fn press_at(
    text: &str,
    index: usize,
    click_count: usize,
    cx: &mut VisualTestContext,
) -> Point<Pixels> {
    let position = cx.update(|window, cx| painted_position(text, index, window, cx));
    cx.simulate_event(gpui_kit::gpui::MouseDownEvent {
        position,
        modifiers: Modifiers::default(),
        button: MouseButton::Left,
        click_count,
        first_mouse: false,
    });
    position
}

fn drag_to(text: &str, index: usize, cx: &mut VisualTestContext) -> Point<Pixels> {
    let position = cx.update(|window, cx| painted_position(text, index, window, cx));
    cx.simulate_event(gpui_kit::gpui::MouseMoveEvent {
        position,
        pressed_button: Some(MouseButton::Left),
        modifiers: Modifiers::default(),
    });
    position
}

fn release_at(position: Point<Pixels>, click_count: usize, cx: &mut VisualTestContext) {
    cx.simulate_event(gpui_kit::gpui::MouseUpEvent {
        position,
        modifiers: Modifiers::default(),
        button: MouseButton::Left,
        click_count,
    });
}

/// A transcript of one channel, mounted like the app does (the kit's root mounts the
/// selection layer; the harness stands in for it), recording routed links.
struct TranscriptHarness {
    links: Rc<RefCell<Vec<LinkTarget>>>,
    events: Rc<RefCell<Vec<&'static str>>>,
    list: Entity<MessageList>,
    _subscription: Subscription,
}

impl TranscriptHarness {
    fn open(channel: &str, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let fixtures = Arc::new(crate::fixtures::load());
        let list = MessageList::new(fixtures, ChannelId::from(channel), window, cx);
        let links = Rc::new(RefCell::new(Vec::new()));
        let events = Rc::new(RefCell::new(Vec::new()));
        let subscription = {
            let links = links.clone();
            let events = events.clone();
            cx.subscribe(&list, move |_, _, event: &MessageListEvent, _| {
                if let MessageListEvent::OpenLink(target) = event {
                    links.borrow_mut().push(target.clone());
                }
                events.borrow_mut().push(match event {
                    MessageListEvent::OpenThread { .. } => "open-thread",
                    MessageListEvent::Changed { change, .. } => match change {
                        MessageChange::Pin { .. } => "pin-changed",
                        _ => "changed",
                    },
                    MessageListEvent::Later(_) => "later",
                    MessageListEvent::PickReaction { .. } => "pick-reaction",
                    MessageListEvent::NeedOlder { .. } => "need-older",
                    MessageListEvent::NeedHistorySince { .. } => "need-since",
                    _ => "event",
                });
            })
        };
        Self {
            links,
            events,
            list,
            _subscription: subscription,
        }
    }
}

impl Render for TranscriptHarness {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .size_full()
            .child(gpui_kit::base::TextSelectionLayer)
            .child(self.list.clone())
    }
}

/// The channel's transcript window, drawn once, then `run` with its harness and test
/// context (`add_window_view` lends the context only for the borrow). The window's
/// root is the kit's base [`gpui_kit::base::Root`], exactly as `open_window` mounts it,
/// so the toast layer behind [`crate::actions::notify`] exists.
fn with_transcript<R>(
    channel: &str,
    cx: &mut TestAppContext,
    run: impl FnOnce(Entity<TranscriptHarness>, &mut VisualTestContext) -> R,
) -> R {
    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });
    let harness = Rc::new(RefCell::new(None));
    let (root, cx) = cx.add_window_view(|window, cx| {
        let view = cx.new(|cx| TranscriptHarness::open(channel, window, cx));
        *harness.borrow_mut() = Some(view.clone());
        gpui_kit::base::Root::new(view, window, cx)
    });
    let harness = harness.borrow_mut().take().unwrap();
    cx.run_until_parked();
    cx.update(|window, cx| {
        let _ = window.draw(cx);
        let _ = window.draw(cx);
    });
    let result = run(harness, cx);
    drop(root);
    result
}

#[test]
fn message_order_separates_messages_and_their_paragraphs() {
    let first = message_order(&Ts::new("1000000.001100"));
    let second = message_order(&Ts::new("1000000.002200"));
    assert!(first < second);
    // A message owns room for several blocks' worth of paragraphs.
    assert!(first + THEME_ORDER_STRIDE * 4 < second);
}

/// A run of joins (or leaves) ends at midnight, so the next day's first join opens its own
/// line under the date divider instead of being counted into the day before's.
#[test]
fn membership_runs_end_at_day_boundaries() {
    let membership = |subtype: &MessageSubtype, ts: &str| Message {
        subtype: Some(subtype.clone()),
        ts: Ts::from(ts),
        ..Default::default()
    };
    let (join, leave) = (MessageSubtype::ChannelJoin, MessageSubtype::ChannelLeave);
    assert!(membership_run(
        &membership(&join, "1000.000001"),
        &membership(&join, "1000.000002")
    ));
    assert!(
        !membership_run(
            &membership(&join, "1000.000001"),
            &membership(&join, "173800.000001")
        ),
        "a run does not cross into the next day"
    );
    assert!(
        !membership_run(
            &membership(&join, "1000.000001"),
            &membership(&leave, "1000.000002")
        ),
        "joins and leaves are separate runs"
    );
}

/// Scrolling a long transcript up to its top asks for the next older page exactly once,
/// however many scroll events it takes to get there.
#[gpui::test]
fn scrolling_up_to_the_top_asks_once_for_older_history(cx: &mut TestAppContext) {
    let history = (0..120)
        .map(|i| Message {
            ts: Ts::new(format!("1900000000.{:06}", 100 + i)),
            user: Some(UserId::from("U0BOB")),
            text: format!("Message {i}"),
            ..Default::default()
        })
        .collect::<Vec<_>>();
    with_transcript("C0RANDOM", cx, |harness, cx| {
        harness.update(cx, |harness, cx| {
            harness.list.update(cx, |list, cx| {
                list.set_history(ChannelId::from("C0RANDOM"), history, cx);
            });
        });
        cx.run_until_parked();
        let asked = |cx: &mut VisualTestContext| {
            harness.read_with(cx, |harness, _| {
                let events = harness.events.borrow();
                events
                    .iter()
                    .filter(|event| **event == "need-older")
                    .count()
            })
        };
        let middle = cx.update(|window, cx| {
            let _ = window.draw(cx);
            let size = window.viewport_size();
            point(size.width / 2., size.height / 2.)
        });
        assert_eq!(asked(cx), 0, "the live tail must not ask for older history");
        for _ in 0..40 {
            cx.simulate_event(gpui_kit::gpui::ScrollEvent {
                position: middle,
                delta: gpui_kit::gpui::ScrollDelta::Pixels(point(px(0.), px(250.))),
                ..Default::default()
            });
            cx.update(|window, cx| {
                let _ = window.draw(cx);
            });
            cx.run_until_parked();
        }
        assert_eq!(
            asked(cx),
            1,
            "reaching the top must ask for older history once"
        );
    });
}

/// A jump past the loaded history asks for it once: the top of the list must not ask for the
/// same older page while that request is on its way, and asks for the next page once it lands.
#[gpui::test]
fn a_jump_past_loaded_history_asks_for_it_once(cx: &mut TestAppContext) {
    let message = |i: u32| Message {
        ts: Ts::new(format!("1900000000.{:06}", 100 + i)),
        user: Some(UserId::from("U0BOB")),
        text: format!("Message {i}"),
        ..Default::default()
    };
    type JumpPastHistory = fn(&mut MessageList, &mut Context<MessageList>);
    let jumps: [(&str, JumpPastHistory); 2] = [
        ("reveal an unloaded message", |list, cx| {
            list.reveal(&Ts::new("1800000000.000100"), cx)
        }),
        ("jump to the beginning", |list, cx| {
            list.jump(Jump::Beginning, cx)
        }),
    ];
    // A channel the sample fixtures hold no messages for, so only the history below is loaded.
    for (case, jump) in jumps {
        with_transcript("C0JUMPS", cx, |harness, cx| {
            harness.update(cx, |harness, cx| {
                harness.list.update(cx, |list, cx| {
                    list.set_history(
                        ChannelId::from("C0JUMPS"),
                        (60..120).map(message).collect(),
                        cx,
                    );
                });
            });
            cx.run_until_parked();
            let asked = |kind: &str, cx: &mut VisualTestContext| {
                harness.read_with(cx, |harness, _| {
                    harness
                        .events
                        .borrow()
                        .iter()
                        .filter(|event| **event == kind)
                        .count()
                })
            };
            harness.update(cx, |harness, cx| harness.list.update(cx, jump));
            for _ in 0..3 {
                cx.update(|window, cx| {
                    let _ = window.draw(cx);
                });
                cx.run_until_parked();
            }
            assert_eq!(
                asked("need-since", cx),
                1,
                "{case}: one history-since request"
            );
            assert_eq!(
                asked("need-older", cx),
                0,
                "{case}: no second request for the same page"
            );
            // A refresh that changes nothing keeps the request.
            harness.update(cx, |harness, cx| {
                harness.list.update(cx, |list, cx| {
                    list.set_history(
                        ChannelId::from("C0JUMPS"),
                        (60..120).map(message).collect(),
                        cx,
                    );
                });
            });
            for _ in 0..3 {
                cx.update(|window, cx| {
                    let _ = window.draw(cx);
                });
                cx.run_until_parked();
            }
            assert_eq!(
                asked("need-older", cx),
                0,
                "{case}: an unchanged refresh keeps the request"
            );

            harness.update(cx, |harness, cx| {
                harness.list.update(cx, |list, cx| {
                    list.prepend_history(
                        ChannelId::from("C0JUMPS"),
                        (0..60).map(message).collect(),
                        cx,
                    );
                });
            });
            let middle = cx.update(|window, cx| {
                let _ = window.draw(cx);
                let size = window.viewport_size();
                point(size.width / 2., size.height / 2.)
            });
            for _ in 0..40 {
                cx.simulate_event(gpui_kit::gpui::ScrollEvent {
                    position: middle,
                    delta: gpui_kit::gpui::ScrollDelta::Pixels(point(px(0.), px(250.))),
                    ..Default::default()
                });
                cx.update(|window, cx| {
                    let _ = window.draw(cx);
                });
                cx.run_until_parked();
            }
            assert_eq!(
                asked("need-older", cx),
                1,
                "{case}: the next page is asked for once it is due"
            );
        });
    }
}

/// A jump or reveal replaces one still waiting for its history: that history landing finishes
/// nothing, the waiting reveal's target is never highlighted later, and a replacement that
/// needs no history leaves the top of the list free to ask for older history again.
#[gpui::test]
fn a_newer_jump_replaces_one_still_waiting_for_history(cx: &mut TestAppContext) {
    /// Steps on the list; returns the jump whose history then lands.
    type Steps = fn(&mut MessageList, &mut Context<MessageList>) -> u64;
    let message = |i: u32| Message {
        ts: Ts::new(format!("1900000000.{:06}", 100 + i)),
        user: Some(UserId::from("U0BOB")),
        text: format!("Message {i}"),
        ..Default::default()
    };
    // (case, steps, highlighted after the history lands, a jump still waiting, the top of the
    // list may ask for older history)
    let cases: [(&str, Steps, Option<&str>, bool, bool); 3] = [
        (
            "an older jump's history lands while a newer one waits",
            |list, cx| {
                list.reveal(&Ts::new("1800000000.000100"), cx);
                let older = list.jump_id;
                list.jump(Jump::Beginning, cx);
                older
            },
            None,
            true,
            false,
        ),
        (
            "a reveal of a loaded message, then a jump that needs history",
            |list, cx| {
                list.reveal(&Ts::new("1800000000.000100"), cx);
                list.reveal(&Ts::new("1900000000.000130"), cx);
                list.jump(Jump::Beginning, cx);
                list.jump_id
            },
            Some("1900000000.000130"),
            false,
            false,
        ),
        (
            "a waiting reveal, then a jump to the most recent",
            |list, cx| {
                list.reveal(&Ts::new("1800000000.000100"), cx);
                list.jump(Jump::Recent, cx);
                list.jump_id
            },
            None,
            false,
            true,
        ),
    ];
    for (case, steps, highlighted, waiting, asks_again) in cases {
        with_transcript("C0JUMPS", cx, |harness, cx| {
            harness.update(cx, |harness, cx| {
                harness.list.update(cx, |list, cx| {
                    list.set_history(
                        ChannelId::from("C0JUMPS"),
                        (0..60).map(message).collect(),
                        cx,
                    );
                    let landing = steps(list, cx);
                    list.finish_jump(landing, JumpFinish::Reached, cx);
                    assert_eq!(
                        list.data.read(cx).highlighted,
                        highlighted.map(Ts::new),
                        "{case}: highlighted"
                    );
                    assert_eq!(list.pending_jump.is_some(), waiting, "{case}: waiting");
                    assert_eq!(
                        list.requested_older.is_none(),
                        asks_again,
                        "{case}: asks for older history again"
                    );
                });
            });
        });
    }
}

/// A run of joins reads as its first line: the joins folded into it keep their rows (and
/// scroll positions) but take no space, so a run of three sits as tight as a single join.
#[gpui::test]
fn folded_join_rows_take_no_space(cx: &mut TestAppContext) {
    let post = |ts: &str, user: &str, text: &str| Message {
        ts: Ts::from(ts),
        user: Some(UserId::from(user)),
        text: text.into(),
        ..Default::default()
    };
    let join = |ts: &str, user: &str| Message {
        subtype: Some(MessageSubtype::ChannelJoin),
        ..post(ts, user, "has joined the channel")
    };
    with_transcript("C0RANDOM", cx, |harness, cx| {
        harness.update(cx, |harness, cx| {
            harness.list.update(cx, |list, cx| {
                for message in [
                    post("1900000000.000100", "U0BOB", "Above the long run."),
                    join("1900000000.000200", "U0J1"),
                    join("1900000000.000300", "U0J2"),
                    join("1900000000.000400", "U0J3"),
                    post("1900000000.000500", "U0CARA", "Below the long run."),
                    post("1900000000.000600", "U0BOB", "Above the short run."),
                    join("1900000000.000700", "U0J4"),
                    post("1900000000.000800", "U0CARA", "Below the short run."),
                ] {
                    list.append(ChannelId::from("C0RANDOM"), message, cx);
                }
            });
        });
        cx.update(|window, cx| {
            let _ = window.draw(cx);
            let _ = window.draw(cx);
        });
        let y = |text: &str, cx: &mut VisualTestContext| {
            cx.update(|window, cx| painted_position(text, 0, window, cx).y)
        };
        let long = y("Below the long run.", cx) - y("Above the long run.", cx);
        let short = y("Below the short run.", cx) - y("Above the short run.", cx);
        assert_eq!(long, short, "the run's two folded joins leave no gap");
    });
}

#[gpui::test]
fn drag_selects_across_paragraphs_and_messages(cx: &mut TestAppContext) {
    // The deploy report: a rich-text section followed by a code block, then the latency
    // message's own paragraph.
    let section = "Deploy of api v2.4 is green on staging: dashboard";
    let code = "cargo deploy --service api --env staging";
    let next = "I'm seeing elevated p99 latency on /search since the deploy. Thread for details.";
    with_transcript("C0ENG", cx, |harness, cx| {
        // The transcript opens tail-anchored on the huge release report; scroll onto
        // the deploy report the test drags across.
        harness.update(cx, |harness, cx| {
            harness
                .list
                .update(cx, |list, cx| list.jump(Jump::Beginning, cx));
        });
        cx.update(|window, cx| {
            let _ = window.draw(cx);
            let _ = window.draw(cx);
        });
        assert_eq!(selected_text(cx), "");
        assert!(!PAINTED.with(|painted| painted.borrow().is_empty()));

        // Within one message: from the section into its code block.
        press_at(section, 7, 1, cx);
        let end = drag_to(code, code.len() - 8, cx);
        release_at(end, 1, cx);
        assert_eq!(
            selected_text(cx),
            format!("{}\n{}", &section[7..], &code[..code.len() - 8]),
            "a drag joins the message's paragraphs with a newline"
        );

        // Across messages: from the code block into the next message's paragraph.
        press_at(code, 6, 1, cx);
        let end = drag_to(next, 12, cx);
        release_at(end, 1, cx);
        assert_eq!(
            selected_text(cx),
            format!("{}\n{}", &code[6..], &next[..12]),
            "a drag spans messages in reading order"
        );
        drop(harness);
    });
}

#[test]
fn mrkdwn_fences_split_pre_blocks_out_of_the_text() {
    // Sentry's alert section: the whole text is one fence.
    assert_eq!(
        mrkdwn_fences("```undefined is not an object```"),
        vec![(true, "undefined is not an object")]
    );
    assert_eq!(
        mrkdwn_fences("Run:\n```\ncargo test\n```\nthen ship"),
        vec![(false, "Run:"), (true, "cargo test"), (false, "then ship")]
    );
    assert_eq!(mrkdwn_fences("a ``` b"), vec![(false, "a ``` b")]);
}

#[gpui::test]
fn blank_lines_render_as_a_short_paragraph_break(cx: &mut TestAppContext) {
    // Slack's blank line is an 8px `c-mrkdwn__br` block, not an empty text line
    // (measured on the official client: line pitch ~22.5px, blank-line pitch ~30px,
    // CSS height 8px). The fixture's "\n\n" sits inside one run, so splitting at the
    // break must slice runs and keep styling on both sides.
    let first = "Rollout notes:";
    let second = "Stage one is done, stage two next.";
    with_transcript("C0ENG", cx, |_, _| {
        // The blank-line message is the channel's last, so the tail-anchored transcript
        // paints it without jumping.
        let (across_break, line_height) = PAINTED.with(|painted| {
            let painted = painted.borrow();
            let find = |text: &str| {
                painted
                    .iter()
                    .rev()
                    .find(|(painted, _)| painted.as_ref() == text)
                    .map(|(_, layout)| layout.clone())
                    .unwrap_or_else(|| panic!("{text:?} was not painted"))
            };
            let first = find(first);
            let second = find(second);
            let line_height = first.line_height();
            let across_break =
                second.position_for_index(0).unwrap().y - first.position_for_index(0).unwrap().y;
            (across_break, line_height)
        });
        assert_eq!(
            across_break - (line_height + px(8.)),
            px(0.),
            "a blank line is Slack's short 8px break, not an empty text line"
        );
    });
}

#[gpui::test]
fn double_click_selects_the_word_under_the_cursor(cx: &mut TestAppContext) {
    let line = "Count me in.";
    with_transcript("C0RANDOM", cx, |_, cx| {
        let word = line.find("me").expect("the word is in the line");
        let at = press_at(line, word + 1, 2, cx);
        release_at(at, 2, cx);
        assert_eq!(selected_text(cx), "me");
    });
}

#[gpui::test]
fn clicking_a_mention_routes_to_the_profile(cx: &mut TestAppContext) {
    let fixtures = crate::fixtures::load();
    let line = format!(
        "@{} anyone up for lunch at the ramen place?",
        fixtures.mention_name(&UserId::from("U0ME"))
    );
    with_transcript("C0RANDOM", cx, |harness, cx| {
        let at = press_at(&line, 1, 1, cx);
        release_at(at, 1, cx);
        assert_eq!(
            harness.update(cx, |harness, _| harness.links.borrow().clone()),
            vec![LinkTarget::Profile(UserId::from("U0ME"))],
            "the @mention chip opens that user's profile"
        );
        // The click that opened the link left no selection behind.
        assert_eq!(selected_text(cx), "");
    });
}

/// The transcript reads mrkdwn as Slack (and core's parser) does: a marker styles only when a
/// closing one ends a word later on the line, so unbalanced markers stay literal.
#[gpui::test]
fn unbalanced_markers_render_literally(cx: &mut TestAppContext) {
    let rows = [
        (
            "1900000000.000100",
            "*nix and *BSD systems",
            "*nix and *BSD systems",
        ),
        (
            "1900000000.000200",
            "set _foo to my_var",
            "set _foo to my_var",
        ),
        ("1900000000.000300", "a *bold* claim", "a bold claim"),
    ];
    with_transcript("C0RANDOM", cx, |harness, cx| {
        harness.update(cx, |harness, cx| {
            harness.list.update(cx, |list, cx| {
                for (ts, text, _) in rows {
                    let message = Message {
                        ts: Ts::from(ts),
                        user: Some(UserId::from("U0BOB")),
                        text: text.into(),
                        ..Default::default()
                    };
                    list.append(ChannelId::from("C0RANDOM"), message, cx);
                }
            });
        });
        cx.update(|window, cx| {
            let _ = window.draw(cx);
            let _ = window.draw(cx);
        });
        for (_, text, shown) in rows {
            let painted = PAINTED.with(|painted| {
                painted
                    .borrow()
                    .iter()
                    .any(|(painted, _)| painted.as_ref() == shown)
            });
            assert!(painted, "{text:?} paints as {shown:?}");
        }
    });
}

#[gpui::test]
fn a_drag_over_a_link_selects_without_activating_it(cx: &mut TestAppContext) {
    // "dashboard" links to the grafana URL; dragging across it must select its text
    // without routing the link.
    let section = "Deploy of api v2.4 is green on staging: dashboard";
    with_transcript("C0ENG", cx, |harness, cx| {
        harness.update(cx, |harness, cx| {
            harness
                .list
                .update(cx, |list, cx| list.jump(Jump::Beginning, cx));
        });
        cx.update(|window, cx| {
            let _ = window.draw(cx);
            let _ = window.draw(cx);
        });
        press_at(section, 40, 1, cx);
        let end = drag_to(section, section.len(), cx);
        release_at(end, 1, cx);
        assert_eq!(selected_text(cx), &section[40..]);
        assert_eq!(
            harness.update(cx, |harness, _| harness.links.borrow().clone()),
            Vec::<LinkTarget>::new(),
            "a drag that selects text does not open the link it crossed"
        );
    });
}

#[gpui::test]
fn dragging_or_double_clicking_inside_a_url_does_not_open_it_while_clean_click_does(
    cx: &mut TestAppContext,
) {
    // "dashboard" is a single URL link spanning indices 40..49.
    let section = "Deploy of api v2.4 is green on staging: dashboard";
    with_transcript("C0ENG", cx, |harness, cx| {
        harness.update(cx, |harness, cx| {
            harness
                .list
                .update(cx, |list, cx| list.jump(Jump::Beginning, cx));
        });
        cx.update(|window, cx| {
            let _ = window.draw(cx);
            let _ = window.draw(cx);
        });

        // 1. Drag-selecting strictly inside the URL span must NOT fire OpenLink.
        press_at(section, 40, 1, cx);
        let end = drag_to(section, 46, cx);
        release_at(end, 1, cx);
        assert_eq!(selected_text(cx), &section[40..46]);
        assert!(
            harness.update(cx, |harness, _| harness.links.borrow().is_empty()),
            "drag-selecting inside a URL must not activate the link"
        );

        // 2. Double-clicking inside the URL span must NOT fire OpenLink.
        let at = press_at(section, 43, 2, cx);
        release_at(at, 2, cx);
        assert!(
            harness.update(cx, |harness, _| harness.links.borrow().is_empty()),
            "double-clicking inside a URL must not activate the link"
        );

        // 3. A clean single click inside the URL span DOES fire OpenLink.
        let at = press_at(section, 43, 1, cx);
        release_at(at, 1, cx);
        let opened = harness.update(cx, |harness, _| harness.links.borrow().clone());
        assert!(
            matches!(opened.as_slice(), [LinkTarget::Url(_)]),
            "clean click inside a URL must open the link, got {opened:?}"
        );
    });
}

/// The ts of the first C0ENG message whose text contains `needle`.
fn message_ts(harness: &Entity<TranscriptHarness>, cx: &mut VisualTestContext, needle: &str) -> Ts {
    harness.update(cx, |harness, cx| {
        harness
            .list
            .read(cx)
            .data
            .read(cx)
            .messages
            .iter()
            .find(|message| message.text.contains(needle))
            .map(|message| message.ts.clone())
            .unwrap_or_else(|| panic!("no fixture message contains {needle:?}"))
    })
}

#[gpui::test]
fn one_key_actions_reach_the_shared_handler_and_respect_the_ownership_rule(
    cx: &mut TestAppContext,
) {
    with_transcript("C0ENG", cx, |harness, cx| {
        let (own, other) = harness.update(cx, |harness, cx| {
            let list = harness.list.read(cx);
            let own = list
                .data
                .read(cx)
                .messages
                .iter()
                .find(|message| message.text.contains("Merged the reconnect"))
                .map(|message| message.ts.clone())
                .unwrap();
            let other = list
                .data
                .read(cx)
                .messages
                .iter()
                .find(|message| message.text.starts_with("Deploy of"))
                .map(|message| message.ts.clone())
                .unwrap();
            (own, other)
        });

        cx.update(|window, cx| {
            let list = harness.read(cx).list.clone();
            list.update(cx, |list, cx| {
                // Without a focused message (the draw may have left the synthetic
                // pointer on some row) the shortcuts are inert.
                list.data.update(cx, |data, _| data.active = None);
                list.focus_action(MessageAction::Edit, window, cx);
                assert!(list.data.read(cx).editing.is_none());

                // Someone else's message: Edit is not offered, so E does nothing.
                list.set_focused(&other, cx);
                assert_eq!(list.focused(cx).as_ref(), Some(&other));
                list.focus_action(MessageAction::Edit, window, cx);
                assert!(list.data.read(cx).editing.is_none());

                // Your own message: E edits it in place, loading its rich_text into the
                // WYSIWYG edit composer, and Esc cancels.
                list.set_focused(&own, cx);
                list.focus_action(MessageAction::Edit, window, cx);
                assert_eq!(list.data.read(cx).editing.as_ref(), Some(&own));
                let loaded = list.data.read(cx).edit_composer.read(cx).text();
                assert!(
                    loaded.contains("Merged the reconnect"),
                    "edit composer loaded the message text: {loaded:?}"
                );
            });
        });
        cx.run_until_parked();
        cx.update(|window, cx| {
            let _ = window.draw(cx);
            let _ = window.draw(cx);
        });
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        cx.update(|_, cx| {
            let list = harness.read(cx).list.read(cx);
            assert!(
                list.data.read(cx).editing.is_none(),
                "Esc cancels inline WYSIWYG editing"
            );
        });
    });
}

#[gpui::test]
fn one_key_reply_and_pin_emit_the_transcript_events(cx: &mut TestAppContext) {
    with_transcript("C0ENG", cx, |harness, cx| {
        let own = message_ts(&harness, cx, "Merged the reconnect");

        cx.update(|window, cx| {
            let list = harness.read(cx).list.clone();
            list.update(cx, |list, cx| {
                list.set_focused(&own, cx);
                list.focus_action(MessageAction::ReplyInThread, window, cx);
                list.focus_action(MessageAction::TogglePin, window, cx);

                // The pin landed on the message's `pinned_to`.
                let channel = list.channel.clone();
                let pinned = list
                    .messages
                    .get(&channel)
                    .unwrap()
                    .iter()
                    .find(|message| message.ts == own)
                    .map(|message| message.pinned_to.contains(&channel));
                assert_eq!(pinned, Some(true));
            });
        });
        assert_eq!(
            harness.update(cx, |harness, _| harness.events.borrow().clone()),
            ["open-thread", "pin-changed"],
        );

        // P again unpins, and the change is reported the same way.
        cx.update(|window, cx| {
            let list = harness.read(cx).list.clone();
            list.update(cx, |list, cx| {
                list.focus_action(MessageAction::TogglePin, window, cx);
                let channel = list.channel.clone();
                let pinned = list
                    .messages
                    .get(&channel)
                    .unwrap()
                    .iter()
                    .find(|message| message.ts == own)
                    .map(|message| message.pinned_to.contains(&channel));
                assert_eq!(pinned, Some(false));
            });
        });
        assert_eq!(
            harness.update(cx, |harness, _| harness.events.borrow().clone()),
            ["open-thread", "pin-changed", "pin-changed"],
        );
    });
}

/// Dismissing an "Only visible to you" message drops its row from the virtual list with it,
/// as a delete does, and reports nothing to the store.
#[gpui::test]
fn dismissing_an_ephemeral_message_drops_its_row_from_the_virtual_list(cx: &mut TestAppContext) {
    with_transcript("C0ENG", cx, |harness, cx| {
        cx.update(|window, cx| {
            let list = harness.read(cx).list.clone();
            list.update(cx, |list, cx| {
                let before = list.data.read(cx).messages.len();
                assert_eq!(list.scroller.read(cx).item_count(), before);
                let ts = list.data.read(cx).messages[0].ts.clone();
                list.run_action(&ts, MessageAction::DismissEphemeral, window, cx);
                assert_eq!(list.data.read(cx).messages.len(), before - 1);
                assert_eq!(
                    list.scroller.read(cx).item_count(),
                    before - 1,
                    "the dismissed message's row left the list with it"
                );
            });
        });
        assert!(
            !harness.update(cx, |harness, _| harness
                .events
                .borrow()
                .contains(&"changed")),
            "dismissing is local: nothing is reported to the store"
        );
    });
}

#[gpui::test]
fn initial_unread_scroll_fires_once_and_ignores_backfill_refreshes(cx: &mut TestAppContext) {
    with_transcript("D0ALICE", cx, |harness, cx| {
        cx.update(|_, cx| {
            let list = harness.read(cx).list.clone();
            let channel = ChannelId::from("D0ALICE");
            list.update(cx, |list, cx| {
                list.set_conversation(channel.clone(), cx);
                assert!(
                    list.scroll_to_unread_once(cx),
                    "first open of unread channel should jump once"
                );
                assert!(
                    !list.scroll_to_unread_once(cx),
                    "subsequent StoreChanged/backfill loads must not jump back to unread"
                );
                // Prepending older history via set_history must preserve the window (not reset
                // to tail or re-arm unread jump).
                let mut expanded = vec![
                    Message {
                        ts: Ts::from("1000.000001"),
                        text: "older 1".into(),
                        ..Default::default()
                    },
                    Message {
                        ts: Ts::from("1000.000002"),
                        text: "older 2".into(),
                        ..Default::default()
                    },
                ];
                let before_len = list.data.read(cx).messages.len();
                expanded.extend(
                    list.data
                        .read(cx)
                        .messages
                        .iter()
                        .map(|m| Message::clone(m)),
                );
                list.set_history(channel, expanded, cx);
                assert_eq!(list.data.read(cx).messages.len(), before_len + 2);
                assert!(!list.scroller.read(cx).is_following_tail());
                assert!(
                    !list.scroll_to_unread_once(cx),
                    "prepended backfill page must not re-arm unread jump"
                );
            });
        });
    });
}

/// The "New" divider sits above the first message past the read cursor that someone else wrote
/// (posting marks a conversation read in Slack, so your own messages are never new); nothing
/// unread shows none, and marking a message unread puts it above that message.
#[gpui::test]
fn new_divider_marks_the_first_unread_message_from_someone_else(cx: &mut TestAppContext) {
    with_transcript("D0ALICE", cx, |harness, cx| {
        let list = cx.update(|_, cx| harness.read(cx).list.clone());
        let ts: Vec<Ts> = cx.update(|_, cx| {
            (list.read(cx).data.read(cx).messages.iter())
                .map(|m| m.ts.clone())
                .collect()
        });
        assert_eq!(ts.len(), 3, "Alice, you, Alice");
        let first_unread = |cx: &mut VisualTestContext| {
            cx.update(|window, cx| {
                let _ = window.draw(cx);
                list.read(cx).data.read(cx).first_unread_ix
            })
        };

        cx.update(|_, cx| list.update(cx, |l, cx| l.set_last_read(Some(ts[0].clone()), cx)));
        assert_eq!(first_unread(cx), Some(2), "your own reply is never new");
        assert!(cx.debug_bounds("new-divider").is_some());

        cx.update(|_, cx| list.update(cx, |l, cx| l.set_last_read(Some(ts[2].clone()), cx)));
        assert_eq!(first_unread(cx), None);
        assert!(
            cx.debug_bounds("new-divider").is_none(),
            "nothing unread, no divider"
        );

        cx.update(|_, cx| list.update(cx, |l, cx| l.mark_unread(&ts[0], cx)));
        assert_eq!(
            first_unread(cx),
            Some(0),
            "the marked message is the first new one"
        );
        assert!(cx.debug_bounds("new-divider").is_some());
    });
}

/// `Cmd+J` with nothing unread changes nothing, so a "Jump to date" still loading keeps its
/// place; with an unread message it starts a jump to it.
#[gpui::test]
fn jump_to_unread_with_nothing_unread_leaves_a_running_jump_alone(cx: &mut TestAppContext) {
    with_transcript("D0ALICE", cx, |harness, cx| {
        let list = cx.update(|_, cx| harness.read(cx).list.clone());
        let ts: Vec<Ts> = cx.update(|_, cx| {
            (list.read(cx).data.read(cx).messages.iter())
                .map(|m| m.ts.clone())
                .collect()
        });
        for (read_up_to, jumps) in [(&ts[2], false), (&ts[0], true)] {
            let moved = cx.update(|window, cx| {
                list.update(cx, |l, cx| l.set_last_read(Some(read_up_to.clone()), cx));
                let _ = window.draw(cx);
                list.update(cx, |l, cx| {
                    let running = l.jump_id;
                    l.jump_to_unread(cx);
                    !l.is_current_jump(running)
                })
            });
            assert_eq!(moved, jumps, "read up to {read_up_to:?}");
        }
    });
}

/// A message with replies shows Slack's reply bar and clicking it opens the thread; a message
/// without replies shows none.
#[gpui::test]
fn the_reply_bar_shows_under_messages_with_replies_and_opens_the_thread(cx: &mut TestAppContext) {
    with_transcript("C0ENG", cx, |harness, cx| {
        let eng = ChannelId::from("C0ENG");
        cx.update(|window, cx| {
            let list = harness.read(cx).list.clone();
            list.update(cx, |l, cx| {
                for (ts, reply_count) in [
                    ("1700009950.000100", Some(3)),
                    ("1700009951.000100", Some(0)),
                ] {
                    let message = Message {
                        ts: Ts::from(ts),
                        user: Some(UserId::from("U0ALICE")),
                        text: "topic".into(),
                        reply_count,
                        ..Default::default()
                    };
                    l.append(eng.clone(), message, cx);
                }
            });
            let _ = window.draw(cx);
        });
        assert!(
            cx.debug_bounds("replies-1700009951.000100").is_none(),
            "no replies, no bar"
        );
        let bar = cx
            .debug_bounds("replies-1700009950.000100")
            .expect("the reply bar renders")
            .center();
        cx.simulate_click(bar, Modifiers::default());
        cx.run_until_parked();
        assert!(harness.update(cx, |harness, _| {
            harness.events.borrow().contains(&"open-thread")
        }));
    });
}

/// Like Slack, a deleted message leaves no row unless Preferences show deleted messages.
#[gpui::test]
fn a_deleted_message_shows_only_when_preferences_ask_for_it(cx: &mut TestAppContext) {
    with_transcript("C0ENG", cx, |harness, cx| {
        let mut ghost = Message {
            ts: Ts::from("1700009960.000100"),
            user: Some(UserId::from("U0ALICE")),
            text: "gone".into(),
            ..Default::default()
        };
        ghost.extra.insert(
            crate::bridge::DELETED_EXTRA_KEY.to_owned(),
            serde_json::Value::Bool(true),
        );
        cx.update(|window, cx| {
            let list = harness.read(cx).list.clone();
            list.update(cx, |l, cx| l.append(ChannelId::from("C0ENG"), ghost, cx));
            let _ = window.draw(cx);
        });
        assert!(cx.debug_bounds("deleted-1700009960.000100").is_none());
        cx.update(|window, cx| {
            crate::preferences::set_display_prefs(
                &crate::preferences::Settings {
                    show_deleted_messages: true,
                    ..Default::default()
                },
                cx,
            );
            let _ = window.draw(cx);
        });
        assert!(cx.debug_bounds("deleted-1700009960.000100").is_some());
    });
}

/// A hidden deleted message leaves no trace in the rows around it: the next day's first
/// visible message still opens that day under its divider.
#[gpui::test]
fn a_hidden_deleted_message_leaves_the_next_day_its_divider(cx: &mut TestAppContext) {
    with_transcript("C0ENG", cx, |harness, cx| {
        let message = |ts: &str| Message {
            ts: Ts::from(ts),
            user: Some(UserId::from("U0ALICE")),
            text: "hello".into(),
            ..Default::default()
        };
        let mut ghost = message("1800086400.000100");
        ghost.extra.insert(
            crate::bridge::DELETED_EXTRA_KEY.to_owned(),
            serde_json::Value::Bool(true),
        );
        cx.update(|window, cx| {
            let list = harness.read(cx).list.clone();
            list.update(cx, |l, cx| {
                for m in [
                    message("1800000000.000100"),
                    ghost,
                    message("1800086460.000100"),
                ] {
                    l.append(ChannelId::from("C0ENG"), m, cx);
                }
            });
            let _ = window.draw(cx);
        });
        assert!(cx.debug_bounds("day-1800086400.000100").is_none());
        assert!(
            cx.debug_bounds("day-1800086460.000100").is_some(),
            "the day's first visible message opens it"
        );
    });
}

#[gpui::test]
fn recent_channel_history_cache_avoids_blank_flash_on_switch(cx: &mut TestAppContext) {
    with_transcript("C0ENG", cx, |harness, cx| {
        cx.update(|_, cx| {
            let list = harness.read(cx).list.clone();
            let c1 = ChannelId::from("C_LIVE_1");
            let c2 = ChannelId::from("C_LIVE_2");
            list.update(cx, |list, cx| {
                // Simulate live mode (`sample = false`) so LRU eviction runs.
                let mut live = crate::fixtures::load();
                live.sample = false;
                list.set_fixtures(Arc::new(live), cx);

                let m1 = Message {
                    ts: Ts::from("1700000001.000100"),
                    text: "channel 1 msg".into(),
                    ..Default::default()
                };
                let m2 = Message {
                    ts: Ts::from("1700000002.000100"),
                    text: "channel 2 msg".into(),
                    ..Default::default()
                };
                list.set_conversation(c1.clone(), cx);
                list.set_history(c1.clone(), vec![m1.clone()], cx);
                list.set_conversation(c2.clone(), cx);
                list.set_history(c2.clone(), vec![m2.clone()], cx);

                // Switching back to c1 immediately populates data.messages on frame 0.
                list.set_conversation(c1.clone(), cx);
                assert_eq!(list.data.read(cx).messages.len(), 1);
                assert_eq!(list.data.read(cx).messages[0].ts, m1.ts);
                assert_eq!(
                    list.message_by_ts(&c2, &m2.ts, cx).map(|m| m.text),
                    Some("channel 2 msg".to_owned())
                );

                // Speculative `warm_history` populates an inactive channel silently without
                // disturbing the active channel, and switching to it hits frame 0 immediately.
                let c3 = ChannelId::from("C_PREFETCH_3");
                let m3 = Message {
                    ts: Ts::from("1700000003.000100"),
                    text: "prefetched msg".into(),
                    ..Default::default()
                };
                assert!(!list.has_cached(&c3));
                list.warm_history(c3.clone(), vec![m3.clone()]);
                assert!(list.has_cached(&c3));
                assert_eq!(list.data.read(cx).messages[0].ts, m1.ts);

                // Warming an already-cached or active channel does not overwrite existing entries.
                let stale = Message {
                    ts: Ts::from("1700000099.000100"),
                    text: "stale".into(),
                    ..Default::default()
                };
                list.warm_history(c1.clone(), vec![stale.clone()]);
                list.warm_history(c3.clone(), vec![stale]);
                assert_eq!(list.data.read(cx).messages[0].ts, m1.ts);

                list.set_conversation(c3, cx);
                assert_eq!(list.data.read(cx).messages.len(), 1);
                assert_eq!(list.data.read(cx).messages[0].ts, m3.ts);
            });
        });
    });
}

#[gpui::test]
fn history_refreshes_and_older_pages_keep_the_visible_order_and_share_messages(
    cx: &mut TestAppContext,
) {
    with_transcript("C0ENG", cx, |harness, cx| {
        cx.update(|_, cx| {
            let list = harness.read(cx).list.clone();
            let channel = ChannelId::from("C_LIVE_PAGES");
            let message = |secs: u32, text: &str| Message {
                ts: Ts::from(format!("17000000{secs:02}.000000")),
                text: text.into(),
                ..Default::default()
            };
            let hidden = |secs: u32| Message {
                hidden: true,
                ..message(secs, "metadata event")
            };
            let visible = |list: &MessageList, cx: &App| -> Vec<String> {
                let data = list.data.read(cx);
                data.messages.iter().map(|m| m.text.clone()).collect()
            };
            list.update(cx, |list, cx| {
                let mut live = crate::fixtures::load();
                live.sample = false;
                list.set_fixtures(Arc::new(live), cx);
                list.set_conversation(channel.clone(), cx);
                list.set_history(
                    channel.clone(),
                    vec![
                        message(20, "two"),
                        hidden(30),
                        message(40, "four"),
                        message(50, "five"),
                    ],
                    cx,
                );
                assert_eq!(visible(list, cx), ["two", "four", "five"]);

                // An out-of-order older page: duplicate timestamps within the page are deduped,
                // while an existing row whose verified copy differs (`two` -> `two again`) is
                // replaced in place.
                list.prepend_history(
                    channel.clone(),
                    vec![
                        message(10, "one"),
                        message(0, "zero"),
                        message(20, "two again"),
                        message(10, "one again"),
                        hidden(5),
                    ],
                    cx,
                );
                assert_eq!(
                    visible(list, cx),
                    ["zero", "one", "two again", "four", "five"]
                );

                // A page overlapping the loaded window interleaves without reordering it.
                list.prepend_history(
                    channel.clone(),
                    vec![message(60, "six"), message(35, "three and a half")],
                    cx,
                );
                assert_eq!(
                    visible(list, cx),
                    [
                        "zero",
                        "one",
                        "two again",
                        "three and a half",
                        "four",
                        "five",
                        "six"
                    ]
                );

                // A refreshed newest window replaces the loaded messages from its oldest one on
                // and keeps the older pages; an unchanged message keeps its shared allocation.
                let five = list.data.read(cx).messages[5].clone();
                let window = || {
                    vec![
                        message(40, "four (edited)"),
                        message(50, "five"),
                        message(70, "seven"),
                    ]
                };
                list.set_history(channel.clone(), window(), cx);
                assert_eq!(
                    visible(list, cx),
                    [
                        "zero",
                        "one",
                        "two again",
                        "three and a half",
                        "four (edited)",
                        "five",
                        "seven"
                    ]
                );
                assert!(Rc::ptr_eq(&list.data.read(cx).messages[5], &five));

                // Re-reading the same window is a no-op, and the transcript holds the very
                // messages the history cache holds rather than copies.
                let shown = list.data.read(cx).messages.clone();
                list.set_history(channel.clone(), window(), cx);
                let data = list.data.read(cx);
                assert_eq!(data.messages.len(), shown.len());
                assert!(
                    data.messages
                        .iter()
                        .zip(&shown)
                        .all(|(a, b)| Rc::ptr_eq(a, b))
                );
                let cached: Vec<_> = list.messages[&channel]
                    .iter()
                    .filter(|m| !m.hidden)
                    .collect();
                assert_eq!(cached.len(), data.messages.len());
                assert!(
                    cached
                        .iter()
                        .zip(&data.messages)
                        .all(|(a, b)| Rc::ptr_eq(a, b))
                );
            });
        });
    });
}

#[gpui::test]
fn triple_click_is_bounded_inside_inline_code_and_fenced_code_blocks(cx: &mut TestAppContext) {
    let inline_line = "Check order.customerType: \"Organization\" please";
    let fenced_code = "fn main() {\n    println!(\"hello\");\n}";
    let inline_msg = Message {
        ts: Ts::from("1700000010.000100"),
        user: Some(UserId::from("U0ALICE")),
        text: "Check `order.customerType: \"Organization\"` please".into(),
        ..Default::default()
    };
    let fenced_msg = Message {
        ts: Ts::from("1700000011.000100"),
        user: Some(UserId::from("U0ALICE")),
        text: format!("```\n{fenced_code}\n```"),
        ..Default::default()
    };
    with_transcript("C0ENG", cx, |harness, cx| {
        harness.update(cx, |harness, cx| {
            let channel = ChannelId::from("C0CODE_CLICK");
            harness.list.update(cx, |list, cx| {
                list.set_conversation(channel.clone(), cx);
                list.set_history(channel, vec![inline_msg, fenced_msg], cx);
            });
        });
        cx.update(|window, cx| {
            let _ = window.draw(cx);
            let _ = window.draw(cx);
        });

        // Double-click inside multi-word inline code selects only the word under it: the whole
        // dotted identifier, as UAX #29 (and Slack) read it, still inside the pill.
        let word_ix = inline_line.find("customerType").unwrap() + 2;
        let at = press_at(inline_line, word_ix, 2, cx);
        release_at(at, 2, cx);
        assert_eq!(selected_text(cx), "order.customerType");

        // Triple-click inside inline code selects ONLY the inline code span, not the whole line.
        let at = press_at(inline_line, word_ix, 3, cx);
        release_at(at, 3, cx);
        assert_eq!(selected_text(cx), "order.customerType: \"Organization\"");

        // Triple-click on normal prose on the same line still selects the entire line.
        let prose_ix = inline_line.find("please").unwrap() + 1;
        let at = press_at(inline_line, prose_ix, 3, cx);
        release_at(at, 3, cx);
        assert_eq!(selected_text(cx), inline_line);

        // Double-click inside a multi-line fenced code block selects that word.
        let println_ix = fenced_code.find("println").unwrap() + 2;
        let at = press_at(fenced_code, println_ix, 2, cx);
        release_at(at, 2, cx);
        assert_eq!(selected_text(cx), "println");

        // Triple-click on any line of a multi-line fenced code block selects the ENTIRE block.
        let at = press_at(fenced_code, println_ix, 3, cx);
        release_at(at, 3, cx);
        assert_eq!(selected_text(cx), fenced_code);

        // Clicking elsewhere clears the bounded local selection cleanly.
        let at = press_at(inline_line, 0, 1, cx);
        release_at(at, 1, cx);
        assert_eq!(selected_text(cx), "");
    });
}

#[gpui::test]
fn snippet_card_lines_are_selectable_without_line_numbers(cx: &mut TestAppContext) {
    let line1 = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>";
    let line3 = "<plist version=\"1.0\">";
    let line5 = "    <key>ANSIBlackColor</key>";
    with_transcript("C0DESIGN", cx, |harness, cx| {
        cx.update(|window, cx| {
            let _ = window.draw(cx);
            let _ = window.draw(cx);
        });

        // Drag across lines 1..3 of the Chalk_Custom.terminal snippet: code is selected cleanly
        // with NO line numbers (`1`, `2`, `3`) mixed into the copied text.
        press_at(line1, 0, 1, cx);
        let end = drag_to(line3, line3.len(), cx);
        release_at(end, 1, cx);
        let dragged = selected_text(cx);
        assert!(
            dragged.starts_with(line1) && dragged.ends_with(line3),
            "drag across snippet lines should select code text cleanly, got: {dragged:?}"
        );
        assert!(
            !dragged.contains("\n2 ") && !dragged.contains("\n3 "),
            "line numbers must not be included in selected snippet text: {dragged:?}"
        );

        // Double-click selects a single identifier inside the snippet.
        let key_ix = line5.find("ANSIBlackColor").unwrap() + 3;
        let at = press_at(line5, key_ix, 2, cx);
        release_at(at, 2, cx);
        assert_eq!(selected_text(cx), "ANSIBlackColor");

        // Triple-click selects the entire snippet line.
        let at = press_at(line1, 5, 3, cx);
        release_at(at, 3, cx);
        assert_eq!(selected_text(cx), line1);

        drop(harness);
    });
}

#[gpui::test]
fn video_transcript_text_is_selectable(cx: &mut TestAppContext) {
    let transcript = "Shipping video transcripts with selectable text";
    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });

    let file = slackless_core::types::File {
        id: slackless_core::types::FileId::from("F0VIDTR"),
        name: Some("walkthrough.mp4".into()),
        mimetype: Some("video/mp4".into()),
        filetype: Some("mp4".into()),
        original_w: Some(1280),
        original_h: Some(720),
        url_private: Some("https://files.slack.com/pri/walkthrough.mp4".into()),
        ..Default::default()
    };
    let msg = slackless_core::types::Message {
        ts: slackless_core::types::Ts::from("1700000000.000100"),
        files: vec![file.clone()],
        ..Default::default()
    };
    let fixtures =
        crate::fixtures::load().with_file_transcript(file.id.clone(), transcript.to_owned());

    struct Host {
        fixtures: crate::fixtures::Fixtures,
        msg: slackless_core::types::Message,
    }
    impl Render for Host {
        fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            gpui_kit::component::v_flex()
                .size_full()
                .p_4()
                .children(crate::files::attachments(
                    &self.fixtures,
                    &self.msg,
                    None,
                    cx,
                ))
                .child(gpui_kit::base::TextSelectionLayer)
        }
    }

    let (_view, cx) = cx.add_window_view(|_, cx| {
        crate::files::set_clip_transcript_expanded(file.id.clone(), true, cx);
        Host { fixtures, msg }
    });
    cx.update(|window, cx| {
        let _ = window.draw(cx);
        let _ = window.draw(cx);
    });

    // Double-click selects a word inside the expanded video transcript.
    let word_ix = transcript.find("selectable").unwrap() + 2;
    let at = press_at(transcript, word_ix, 2, cx);
    release_at(at, 2, cx);
    assert_eq!(selected_text(cx), "selectable");

    // Drag selects a range across the transcript text.
    let start = transcript.find("video").unwrap();
    let end_ix = transcript.find("with").unwrap() + "with".len();
    press_at(transcript, start, 1, cx);
    let end = drag_to(transcript, end_ix, cx);
    release_at(end, 1, cx);
    assert_eq!(selected_text(cx), "video transcripts with");
}

fn test_run_theme() -> RunTheme {
    let fg = Hsla::default();
    RunTheme {
        base_font: Font::default(),
        mono_font: Font::default(),
        code_font: Font::default(),
        foreground: fg,
        muted: fg,
        border: fg,
        link: fg,
        mention: (fg, fg),
        self_mention: (fg, fg),
        unresolved_mention_wash: fg,
        link_wash: fg,
        code_bg: fg,
        code_fg: fg,
        selection: fg,
        order: None,
        links: None,
        underline_links: false,
        dark: true,
        paragraphs: std::cell::Cell::new(0),
        key: SharedString::from("unit"),
    }
}

#[test]
fn jumbomoji_elements_accepts_one_to_five_standard_and_custom_and_rejects_others() {
    let mut fixtures = crate::fixtures::load();
    fixtures.custom_emoji.insert(
        "partyparrot".into(),
        crate::fixtures::EmojiImage::Url("https://example.com/parrot.gif".into()),
    );

    // 1..=5 emojis (including custom and whitespace) succeed.
    assert_eq!(jumbomoji_elements(":smile:", &fixtures).unwrap().len(), 1);
    assert_eq!(
        jumbomoji_elements("  :smile: :partyparrot: :rocket:  ", &fixtures)
            .unwrap()
            .len(),
        3
    );
    assert_eq!(
        jumbomoji_elements(":smile::smile::smile::smile::smile:", &fixtures)
            .unwrap()
            .len(),
        5
    );
    // A skin tone is part of its emoji, not a second one.
    assert_eq!(
        jumbomoji_elements(":+1::skin-tone-2:", &fixtures)
            .unwrap()
            .len(),
        1
    );

    // >5 emojis, empty, mixed text, or unknown shortcodes return None.
    assert!(
        jumbomoji_elements(":smile: :smile: :smile: :smile: :smile: :smile:", &fixtures).is_none()
    );
    assert!(jumbomoji_elements("", &fixtures).is_none());
    assert!(jumbomoji_elements("   ", &fixtures).is_none());
    assert!(jumbomoji_elements("hi :smile:", &fixtures).is_none());
    assert!(jumbomoji_elements(":smile:!", &fixtures).is_none());
    assert!(jumbomoji_elements(":definitely_not_a_real_emoji_xyz:", &fixtures).is_none());
    assert!(jumbomoji_elements("::", &fixtures).is_none());
}

/// One modeled mrkdwn line, flattened for assertions: its text, its links as `(label,
/// target)`, and its runs as `(text, style)` with plain runs left out.
struct Flat {
    text: String,
    links: Vec<(String, LinkTarget)>,
    runs: Vec<(String, RunStyle)>,
}

fn flat(text: &str, opts: TextOpts) -> Flat {
    let fixtures = crate::fixtures::load();
    let segments = line_segments(&parse_mrkdwn_spans(text), &fixtures, opts, false);
    let [
        Segment::Text {
            pieces,
            lead,
            trail,
        },
    ] = segments.as_slice()
    else {
        panic!("one text segment")
    };
    assert!(!lead && !trail, "a lone paragraph keeps its edge breaks");
    let [piece] = pieces.as_slice() else {
        panic!("one blank-line-free piece")
    };
    let text = piece.text.to_string();
    let links = piece
        .links
        .iter()
        .map(|(range, target)| (text[range.clone()].to_owned(), target.clone()))
        .collect();
    let mut at = 0;
    let runs = piece
        .runs
        .iter()
        .filter_map(|&(len, style)| {
            let run = text[at..at + len].to_owned();
            at += len;
            (style != RunStyle::plain()).then_some((run, style))
        })
        .collect();
    assert_eq!(at, text.len(), "runs cover the text");
    Flat { text, links, runs }
}

fn plain() -> TextOpts {
    TextOpts {
        emoji_text: false,
        verbatim: false,
    }
}

fn code_style() -> RunStyle {
    RunStyle::plain().with_flags(RunFlags {
        code: true,
        ..DEFAULT_FLAGS
    })
}

/// A line's model, as the transcript paints it: references named through the workspace and
/// routing to their targets, links styled as Slack draws them, bare URLs auto-linked under
/// linkify's boundary rules (not in verbatim text or inline code), markers literal unless
/// they close, emoji as glyphs, custom images or literal text.
#[test]
fn mrkdwn_lines_model_references_links_styles_and_emoji() {
    let fixtures = crate::fixtures::load();
    let me = UserId::from("U0ME");
    let me_name = format!("@{}", fixtures.mention_name(&me));
    let line = flat(
        "<@U0ME> and <@U0NOPE|zoe> in <#C0ENG|eng> or <#C0ENG>, <!here>, <!subteam^S1|@eng>, <!date^1700000000^{date_short}|Nov 14>:",
        plain(),
    );
    let expected_date = render::format_slack_date(1_700_000_000, "{date_short}", false)
        .expect("format {date_short}");
    assert_eq!(
        line.text,
        format!("{me_name} and @zoe in #eng or #engineering, @here, @eng, {expected_date}:"),
        "a user the workspace does not know goes by the label the text carries"
    );
    let link = |label: &str, target: LinkTarget| (label.to_owned(), target);
    assert_eq!(
        line.links,
        [
            link(&me_name, LinkTarget::Profile(me.clone())),
            link("@zoe", LinkTarget::Profile(UserId::from("U0NOPE"))),
            link("#eng", LinkTarget::Channel(ChannelId::from("C0ENG"))),
            link(
                "#engineering",
                LinkTarget::Channel(ChannelId::from("C0ENG"))
            ),
        ]
    );
    assert_eq!(
        line.runs
            .iter()
            .map(|(text, style)| (text.as_str(), style.tone))
            .collect::<Vec<_>>(),
        [
            // A mention addressed to you (your name, `@here`) is Slack's yellow; others are washed.
            (me_name.as_str(), Tone::SelfMention),
            ("@zoe", Tone::Mention),
            ("#eng", Tone::Reference),
            ("#engineering", Tone::Reference),
            ("@here", Tone::SelfMention),
            ("@eng", Tone::Mention),
        ]
    );
    assert!(line.runs.iter().all(|(_, style)| style.flags.semibold));

    // Links: a label styled whole takes its style (core carries it), other labels stay as
    // written (backticks included), emoji in a label expand, and a link labelled with its own
    // address is a chip.
    let line = flat(
        "<https://example.com/a&amp;b|*Docs*> and <https://example.com/x|`code`> <mailto:alice@example.com|Email> <https://example.com|:bar_chart: Panel>",
        plain(),
    );
    assert_eq!(line.text, "Docs and `code` Email 📊 Panel");
    assert_eq!(
        line.links
            .iter()
            .map(|(label, _)| label.as_str())
            .collect::<Vec<_>>(),
        ["Docs", "`code`", "Email", "📊 Panel"]
    );
    assert_eq!(
        line.links[0].1,
        LinkTarget::Url(SharedString::from("https://example.com/a&b"))
    );
    assert_eq!(
        line.links[2].1,
        LinkTarget::Url(SharedString::from("mailto:alice@example.com"))
    );
    let link_style = |flags: RunFlags| {
        RunStyle {
            tone: Tone::Link,
            ..RunStyle::plain()
        }
        .with_flags(flags)
    };
    assert_eq!(
        line.runs[0].1,
        link_style(RunFlags {
            bold: true,
            ..DEFAULT_FLAGS
        })
    );
    assert_eq!(line.runs[1].1, link_style(DEFAULT_FLAGS));
    assert_eq!(line.runs[2].1, link_style(DEFAULT_FLAGS));
    assert_eq!(line.runs[3].1, link_style(DEFAULT_FLAGS));
    let segments = line_segments(
        &parse_mrkdwn_spans("see <https://grafana.example/d/1|grafana.example/d/1>"),
        &fixtures,
        plain(),
        false,
    );
    assert!(matches!(
        segments.as_slice(),
        [Segment::Text { .. }, Segment::Chip { label, icon: IconName::Link, .. }] if label == "grafana.example/d/1"
    ));

    // Bare `http(s)://` URLs auto-link under linkify's boundary rules: balanced brackets stay
    // in the URL, stray trailing punctuation does not, and nothing else links.
    for (text, urls) in [
        (
            "See https://example.com/a&amp;b, and http://test.dev).",
            vec!["https://example.com/a&b", "http://test.dev"],
        ),
        (
            "(https://example.com/a_(b))",
            vec!["https://example.com/a_(b)"],
        ),
        (
            "https://example.com/q?x=1.",
            vec!["https://example.com/q?x=1"],
        ),
        ("https://", vec![]),
        ("www.example.com, alice@example.com and file.rs", vec![]),
    ] {
        let line = flat(text, plain());
        let linked: Vec<&str> = line.links.iter().map(|(label, _)| label.as_str()).collect();
        assert_eq!(linked, urls, "{text}");
        assert_eq!(
            line.text,
            text.replace("&amp;", "&"),
            "entities decode, nothing else changes"
        );
    }
    // Verbatim text (Block Kit `verbatim: true`) and inline code skip auto-linking.
    assert!(
        flat(
            "visit https://example.com",
            TextOpts {
                emoji_text: false,
                verbatim: true,
            }
        )
        .links
        .is_empty()
    );
    let code = flat("`https://example.com`", plain());
    assert!(code.links.is_empty());
    assert_eq!(code.runs[0].1, code_style());

    // Markers style only when a closer ends a word later on the line, as in Slack; the rest
    // of the line stays literal, and inline code keeps its markers.
    for literal in ["*nix and *BSD systems", "set _foo to my_var"] {
        let line = flat(literal, plain());
        assert_eq!(line.text, literal);
        assert!(line.runs.is_empty(), "{literal:?} carries no style");
    }
    let line = flat("a *bold* _italic_ ~strike~ `*code*` b", plain());
    assert_eq!(line.text, "a bold italic strike *code* b");
    assert_eq!(
        line.runs
            .iter()
            .map(|(text, _)| text.as_str())
            .collect::<Vec<_>>(),
        ["bold", "italic", "strike", "*code*"]
    );
    let styled = |flags| RunStyle::plain().with_flags(flags);
    assert_eq!(
        line.runs[0].1,
        styled(RunFlags {
            bold: true,
            ..DEFAULT_FLAGS
        })
    );
    assert_eq!(
        line.runs[1].1,
        styled(RunFlags {
            italic: true,
            ..DEFAULT_FLAGS
        })
    );
    assert_eq!(
        line.runs[2].1,
        styled(RunFlags {
            strike: true,
            ..DEFAULT_FLAGS
        })
    );
    assert_eq!(line.runs[3].1, code_style());

    // Emoji: a glyph, a custom emoji's image, or the literal shortcode (always in emoji text mode).
    assert_eq!(flat(":rocket: ships", plain()).text, "🚀 ships");
    let image = line_segments(
        &parse_mrkdwn_spans("go :partyparrot: now"),
        &fixtures,
        plain(),
        false,
    );
    assert!(matches!(
        image.as_slice(),
        [
            Segment::Text { .. },
            Segment::Image(_),
            Segment::Text { .. }
        ]
    ));
    assert_eq!(
        flat(":definitely_not_a_real_emoji_xyz:", plain()).text,
        ":definitely_not_a_real_emoji_xyz:"
    );
    assert_eq!(
        flat(
            ":rocket:",
            TextOpts {
                emoji_text: true,
                verbatim: false,
            }
        )
        .text,
        ":rocket:"
    );

    // The edit marker rides the paragraph's end, muted, with `(edited)` as a clickable edit-history
    // link (excluding the leading space so hover underline spans only `(edited)`).
    let edited = line_segments(&parse_mrkdwn_spans("done"), &fixtures, plain(), true);
    let [Segment::Text { pieces, .. }] = edited.as_slice() else {
        panic!("one text segment")
    };
    assert_eq!(pieces[0].text, "done (edited)");
    let muted = RunStyle {
        tone: Tone::Muted,
        ..RunStyle::plain()
    };
    assert_eq!(
        pieces[0].runs,
        [(4, RunStyle::plain()), (1, muted), (8, muted)]
    );
    assert_eq!(
        pieces[0].links,
        [(
            5..13,
            LinkTarget::EditHistory {
                channel: ChannelId::from(""),
                ts: Ts::from(""),
            }
        )]
    );
}

#[test]
fn custom_alias_of_standard_emoji_renders_as_glyph_in_transcript_model() {
    use slackless_core::types::Block;
    use slackless_core::types::rich_text::{
        EmojiElement, RichTextBlock, RichTextContainer, RichTextElement, RichTextSection,
        TextElement,
    };

    let mut fixtures = crate::fixtures::load();
    fixtures
        .custom_emoji_aliases
        .insert("black_square".into(), "black_large_square".into());
    fixtures
        .custom_emoji_aliases
        .insert("thumbsup_alias".into(), "thumbsup".into());

    // Mrkdwn transcript model: `:black_square:` and toned alias expand to their standard glyphs.
    let segments = line_segments(
        &parse_mrkdwn_spans("status :black_square: :thumbsup_alias::skin-tone-3:"),
        &fixtures,
        plain(),
        false,
    );
    let [Segment::Text { pieces, .. }] = segments.as_slice() else {
        panic!("expected one text segment");
    };
    assert_eq!(pieces[0].text, "status ⬛ 👍🏼");

    // Emoji-text preference keeps the literal shortcode.
    let literal = line_segments(
        &parse_mrkdwn_spans(":black_square:"),
        &fixtures,
        TextOpts {
            emoji_text: true,
            verbatim: false,
        },
        false,
    );
    let [Segment::Text { pieces, .. }] = literal.as_slice() else {
        panic!("expected one text segment");
    };
    assert_eq!(pieces[0].text, ":black_square:");

    // RichText transcript model (`BodyModel`): custom aliases without `unicode` still render glyphs.
    let message = Message {
        ts: Ts::from("1700000001.000100"),
        text: ":black_square: :thumbsup_alias::skin-tone-3:".into(),
        blocks: vec![Block::RichText(RichTextBlock {
            block_id: None,
            elements: vec![RichTextContainer::Section(RichTextSection {
                elements: vec![
                    RichTextElement::Emoji(EmojiElement {
                        name: "black_square".into(),
                        unicode: None,
                        skin_tone: None,
                        style: None,
                    }),
                    RichTextElement::Text(TextElement {
                        text: " ".into(),
                        style: None,
                    }),
                    RichTextElement::Emoji(EmojiElement {
                        name: "thumbsup_alias".into(),
                        unicode: None,
                        skin_tone: Some(3),
                        style: None,
                    }),
                ],
            })],
        })],
        ..Default::default()
    };
    let model = BodyModel::new(&message, &fixtures, plain());
    let [BodyPart::Rich(containers)] = model.parts.as_slice() else {
        panic!("expected one rich_text part");
    };
    let [Container::Paragraph(rich_segments)] = containers.as_slice() else {
        panic!("expected one paragraph container");
    };
    let [Segment::Text { pieces, .. }] = rich_segments.as_slice() else {
        panic!("expected one text segment");
    };
    assert_eq!(pieces[0].text, "⬛ 👍🏼");

    // Jumbomoji recognizes a lone aliased standard emoji too.
    assert_eq!(
        jumbomoji_elements(":black_square:", &fixtures).map(|els| els.len()),
        Some(1)
    );
}

#[test]
fn strip_quote_prefix_hex_color_huddle_duration_and_ts_just_before() {
    assert_eq!(strip_quote_prefix("> hello"), Some("hello"));
    assert_eq!(strip_quote_prefix(">hello"), Some("hello"));
    assert_eq!(strip_quote_prefix("&gt; hello"), Some("hello"));
    assert_eq!(strip_quote_prefix("&gt;hello"), Some("hello"));
    assert_eq!(strip_quote_prefix(">"), Some(""));
    assert_eq!(strip_quote_prefix("plain"), None);

    assert!(hex_color("#2BAC76").is_some());
    assert!(hex_color("2BAC76").is_some());
    assert!(hex_color("#fff").is_none());
    assert!(hex_color("#zzzzzz").is_none());

    assert_eq!(format_huddle_duration(0), "0s");
    assert_eq!(format_huddle_duration(16), "16s");
    assert_eq!(format_huddle_duration(60), "1m");
    assert_eq!(format_huddle_duration(724), "12m 4s");
    assert_eq!(format_huddle_duration(3600), "1h");
    assert_eq!(format_huddle_duration(3900), "1h 5m");

    // ts_just_before: microsecond decrement, second borrow, zero floor, malformed fallback.
    assert_eq!(
        ts_just_before(&Ts::from("1700000000.000100")).as_str(),
        "1700000000.000099"
    );
    assert_eq!(
        ts_just_before(&Ts::from("1700000000.000000")).as_str(),
        "1699999999.999999"
    );
    assert_eq!(ts_just_before(&Ts::from("0.000000")).as_str(), "0.000000");
    assert_eq!(ts_just_before(&Ts::from("malformed")).as_str(), "0.000000");
    assert_eq!(ts_just_before(&Ts::from("abc.def")).as_str(), "0.000000");
}

#[test]
fn classify_author_badge_distinguishes_human_bot_and_via_app() {
    use slackless_core::types::{BotId, BotProfile};

    let mut fixtures = crate::fixtures::load();
    let human_id = UserId::from("U0ALICE");
    let bot_user_id = UserId::from("U9APPBOT");
    let bot_user = slackless_core::types::User {
        id: bot_user_id.clone(),
        name: "deploybot".to_owned(),
        is_bot: true,
        ..Default::default()
    };
    fixtures.users_mut().push(bot_user);

    // 1. Plain human message -> None
    let human_msg = Message {
        user: Some(human_id.clone()),
        ..Default::default()
    };
    assert_eq!(
        classify_author_badge(&human_msg, &fixtures),
        AuthorBadge::None
    );

    // 2. Bot user message -> App
    let bot_msg = Message {
        user: Some(bot_user_id),
        ..Default::default()
    };
    assert_eq!(classify_author_badge(&bot_msg, &fixtures), AuthorBadge::App);

    // 3. MessageSubtype::BotMessage -> App
    let subtype_bot = Message {
        subtype: Some(MessageSubtype::BotMessage),
        ..Default::default()
    };
    assert_eq!(
        classify_author_badge(&subtype_bot, &fixtures),
        AuthorBadge::App
    );

    // 4. Human user posting via an app (e.g. /giphy, workflow) -> ViaApp(app name)
    let via_msg = Message {
        user: Some(human_id),
        bot_id: Some(BotId::from("B9GIPHY")),
        bot_profile: Some(BotProfile {
            id: BotId::from("B9GIPHY"),
            name: "Giphy".to_owned(),
            ..Default::default()
        }),
        ..Default::default()
    };
    assert_eq!(
        classify_author_badge(&via_msg, &fixtures),
        AuthorBadge::ViaApp("Giphy".to_owned())
    );
}

#[test]
fn agent_apps_get_the_agent_badge_and_other_apps_the_app_badge() {
    use slackless_core::types::{Message, User, UserId};

    let mut fixtures = crate::fixtures::load();
    let agent = UserId::from("U_AGENT");
    let bot = UserId::from("U_BOT");
    fixtures.users_mut().push(User {
        id: agent.clone(),
        is_bot: true,
        agent_status: Some("consistently_an_agent".into()),
        ..Default::default()
    });
    fixtures.users_mut().push(User {
        id: bot.clone(),
        is_bot: true,
        agent_status: Some("not_an_agent".into()),
        ..Default::default()
    });
    let from = |user: &UserId| Message {
        user: Some(user.clone()),
        ..Default::default()
    };
    assert_eq!(app_badge_label(&from(&agent), &fixtures), "AGENT");
    assert_eq!(app_badge_label(&from(&bot), &fixtures), "APP");
}

#[gpui::test]
fn message_rows_render_the_agent_badge_for_ai_agent_apps(cx: &mut gpui::TestAppContext) {
    use slackless_core::types::{Message, Ts, User, UserId};

    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });
    let mut fixtures = crate::fixtures::load();
    let agent = UserId::from("U_AGENT");
    let bot = UserId::from("U_BOT");
    fixtures.users_mut().push(User {
        id: agent.clone(),
        is_bot: true,
        agent_status: Some("consistently_an_agent".into()),
        ..Default::default()
    });
    fixtures.users_mut().push(User {
        id: bot.clone(),
        is_bot: true,
        agent_status: Some("not_an_agent".into()),
        ..Default::default()
    });
    let fixtures = std::sync::Arc::new(fixtures);
    let slot: Rc<RefCell<Option<Entity<MessageList>>>> = Rc::new(RefCell::new(None));
    let channel = ChannelId::from("C0ENG");
    let (root, cx) = {
        let slot = slot.clone();
        let fixtures = fixtures.clone();
        let channel = channel.clone();
        cx.add_window_view(|window, cx| {
            let list = MessageList::new(fixtures, channel, window, cx);
            *slot.borrow_mut() = Some(list.clone());
            gpui_kit::base::Root::new(list, window, cx)
        })
    };
    let list = slot.borrow().clone().expect("list");
    cx.update(|_, cx| {
        list.update(cx, |l, cx| {
            l.append(
                channel.clone(),
                Message {
                    ts: Ts::from("1700009001.000100"),
                    user: Some(agent.clone()),
                    text: "agent here".into(),
                    ..Default::default()
                },
                cx,
            );
            l.append(
                channel.clone(),
                Message {
                    ts: Ts::from("1700009002.000100"),
                    user: Some(bot.clone()),
                    text: "bot here".into(),
                    ..Default::default()
                },
                cx,
            );
        });
    });
    cx.run_until_parked();
    cx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    assert!(
        cx.debug_bounds("app-badge-AGENT").is_some(),
        "an AI agent app's rows show the AGENT badge"
    );
    assert!(
        cx.debug_bounds("app-badge-APP").is_some(),
        "a regular bot's rows keep the APP badge"
    );
    drop(root);
}

#[test]
#[ignore = "benchmark; run with --release -- --ignored --nocapture"]
fn benchmark_highlight_mrkdwn_and_time_1000_messages() {
    use std::hint::black_box;
    use std::time::Instant;

    let fixtures = crate::fixtures::load();
    let theme = test_run_theme();
    let opts = TextOpts {
        emoji_text: false,
        verbatim: false,
    };
    let now = time::CivilTime::from_unix_with_offset(1_764_000_000, 0);
    let code_sample = "pub fn handle(req: &Request) -> Result<Response, Error> {\n\
                       \tlet id = req.param(\"id\")?.parse::<u64>()?;\n\
                       \t// fast path\n\
                       \tOk(Response::json(id + 42))\n\
                       }";
    let mrkdwn_sample = "Deploy *api v2.4* by <@U0ALICE> in <#C0ENG|engineering> <!here> — \
                         see <https://grafana.example/d/1|dashboard> and `p99=12ms`.\n\
                         ```rust\nlet ok = true;\n```\n\
                         Visit https://status.example/inc/42 for details.";

    let count = 1_000usize;
    let start = Instant::now();
    let mut total_tokens = 0usize;
    let mut total_chars = 0usize;
    let mut models = Vec::with_capacity(count);
    for i in 0..count {
        // 1. Syntax highlighting
        let lang = crate::syntax::Lang::detect(Some("rust"), None, code_sample);
        total_tokens += crate::syntax::highlight(lang, code_sample).len();

        // 2. The message's body model: fence splitting, spans, segments, code highlighting
        let message = Message {
            text: format!("{mrkdwn_sample} #{i}"),
            ..Default::default()
        };
        let model = BodyModel::new(&message, &fixtures, opts);
        let blocks = model.fallback(&fixtures, opts);
        for block in blocks.iter() {
            match block {
                MrkdwnBlock::Code(code) => total_tokens += code.tokens.len(),
                MrkdwnBlock::Line(segments) => {
                    for segment in segments {
                        if let Segment::Text { pieces, .. } = segment {
                            total_chars +=
                                pieces.iter().map(|piece| piece.text.len()).sum::<usize>();
                        }
                    }
                }
                _ => {}
            }
        }
        models.push(blocks);

        // 3. Time & date formatting
        let msg_time =
            time::CivilTime::from_unix_with_offset(1_764_000_000 - (i as i64) * 7_200, 0);
        total_chars += time::card_stamp_at(&msg_time, &now, i % 2 == 0).len();
        total_chars += time::list_stamp_at(&msg_time, &now).len();
        total_chars += time::format_clock_civil(&msg_time, false).len();
    }
    let cold = start.elapsed();
    // 4. Warm frames: 50 visible rows rendered from their cached models, elements only.
    let warm = Instant::now();
    for _ in 0..20 {
        for blocks in &models[..50] {
            theme.paragraphs.set(0);
            black_box(render_mrkdwn(black_box(blocks), &theme));
        }
    }
    let warm = warm.elapsed();
    let ms = |elapsed: std::time::Duration| elapsed.as_secs_f64() * 1_000.0;
    let per_sec = (count as f64) / cold.as_secs_f64().max(1e-9);
    eprintln!(
        "bench 1000 messages, cold model (syntax + mrkdwn + time): {:.2} ms ({per_sec:.0} msgs/s; tokens={total_tokens}, chars={total_chars}); warm 50 rows x 20 frames: {:.2} ms ({:.3} ms/frame)",
        ms(cold),
        ms(warm),
        ms(warm) / 20.
    );
    assert!(total_tokens > 0 && total_chars > 0);
}

#[test]
fn same_group_guards_membership_anonymous_bots_and_distinct_broadcasts() {
    use slackless_core::types::BotId;

    let mut base = Message {
        ts: Ts::from("1700000100.000100"),
        user: Some(UserId::from("U1")),
        text: "first".into(),
        ..Default::default()
    };
    let followup = Message {
        ts: Ts::from("1700000110.000100"),
        user: Some(UserId::from("U1")),
        text: "second".into(),
        ..Default::default()
    };
    assert!(same_group(&base, &followup));

    // Membership notice followed by a regular message from the same user must not group.
    base.subtype = Some(MessageSubtype::ChannelJoin);
    assert!(!same_group(&base, &followup));

    // Anonymous messages with neither user, bot_id, nor username must never group.
    let anon1 = Message {
        ts: Ts::from("1700000100.000100"),
        ..Default::default()
    };
    let anon2 = Message {
        ts: Ts::from("1700000105.000100"),
        ..Default::default()
    };
    assert!(!same_group(&anon1, &anon2));

    // Two distinct bot_ids without user/username must not group; same bot_id does.
    let bot_a = Message {
        ts: Ts::from("1700000100.000100"),
        bot_id: Some(BotId::from("B1")),
        ..Default::default()
    };
    let bot_b = Message {
        ts: Ts::from("1700000105.000100"),
        bot_id: Some(BotId::from("B2")),
        ..Default::default()
    };
    let bot_a2 = Message {
        ts: Ts::from("1700000108.000100"),
        bot_id: Some(BotId::from("B1")),
        ..Default::default()
    };
    assert!(!same_group(&bot_a, &bot_b));
    assert!(same_group(&bot_a, &bot_a2));

    // Two thread broadcasts from different threads must not group; same thread does.
    let bc1 = Message {
        ts: Ts::from("1700000100.000100"),
        user: Some(UserId::from("U1")),
        thread_ts: Some(Ts::from("1700000010.000100")),
        subtype: Some(MessageSubtype::ThreadBroadcast),
        ..Default::default()
    };
    let bc_other = Message {
        ts: Ts::from("1700000105.000100"),
        user: Some(UserId::from("U1")),
        thread_ts: Some(Ts::from("1700000020.000100")),
        subtype: Some(MessageSubtype::ThreadBroadcast),
        ..Default::default()
    };
    let bc_same = Message {
        ts: Ts::from("1700000108.000100"),
        user: Some(UserId::from("U1")),
        thread_ts: Some(Ts::from("1700000010.000100")),
        subtype: Some(MessageSubtype::ThreadBroadcast),
        ..Default::default()
    };
    assert!(!same_group(&bc1, &bc_other));
    assert!(same_group(&bc1, &bc_same));
}

#[gpui::test]
fn message_list_pin_refresh_edit_last_own_skips_ghost_and_jump_reveal_guards(
    cx: &mut TestAppContext,
) {
    use std::rc::Rc;

    cx.update(gpui_kit::init);
    let fixtures = Arc::new(crate::fixtures::load());
    let ch = fixtures.channels[0].id.clone();
    let me = fixtures.self_user.clone();

    let real_ts = Ts::from("1700000100.000100");
    let ghost_ts = Ts::from("1700000200.000100");
    let eph_ts = Ts::from("1700000300.000100");
    let newest_ts = Ts::from("1700000400.000100");

    let real_own = Message {
        ts: real_ts.clone(),
        user: Some(me.clone()),
        text: "editable message".into(),
        ..Default::default()
    };
    let mut ghost_own = Message {
        ts: ghost_ts.clone(),
        user: Some(me.clone()),
        text: "deleted".into(),
        ..Default::default()
    };
    ghost_own.extra.insert(
        crate::bridge::DELETED_EXTRA_KEY.to_owned(),
        serde_json::Value::Bool(true),
    );
    let eph_own = Message {
        ts: eph_ts.clone(),
        user: Some(me.clone()),
        text: "ephemeral".into(),
        is_ephemeral: true,
        ..Default::default()
    };
    let other_newest = Message {
        ts: newest_ts.clone(),
        user: Some(UserId::from("U0OTHER")),
        text: "newest".into(),
        ..Default::default()
    };

    let need_history_count = Rc::new(RefCell::new(0usize));
    let list_slot: Rc<RefCell<Option<Entity<MessageList>>>> = Rc::new(RefCell::new(None));

    struct Host {
        list: Entity<MessageList>,
        _sub: Subscription,
    }
    impl Render for Host {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            self.list.clone()
        }
    }

    let nhc = need_history_count.clone();
    let slot = list_slot.clone();
    let fx = fixtures.clone();
    let ch_init = ch.clone();
    let (_root, cx) = cx.add_window_view(|window, cx| {
        let view = cx.new(|cx| {
            let list = MessageList::new(fx, ch_init, window, cx);
            *slot.borrow_mut() = Some(list.clone());
            let sub = cx.subscribe(&list, move |_, _, ev: &MessageListEvent, _| {
                if matches!(ev, MessageListEvent::NeedHistorySince { .. }) {
                    *nhc.borrow_mut() += 1;
                }
            });
            Host { list, _sub: sub }
        });
        gpui_kit::base::Root::new(view, window, cx)
    });
    let list = list_slot.borrow_mut().take().unwrap();
    cx.run_until_parked();

    cx.update(|window, cx| {
        list.update(cx, |l, cx| {
            l.set_history(
                ch.clone(),
                vec![
                    real_own.clone(),
                    ghost_own.clone(),
                    eph_own.clone(),
                    other_newest.clone(),
                ],
                cx,
            );

            // 1. TogglePin refreshes data.messages immediately.
            l.run_action(&real_ts, MessageAction::TogglePin, window, cx);
            let pinned_in_data = l
                .data
                .read(cx)
                .messages
                .iter()
                .find(|m| m.ts == real_ts)
                .is_some_and(|m| m.pinned_to.contains(&ch));
            assert!(
                pinned_in_data,
                "TogglePin must refresh MessageData snapshot immediately"
            );

            // 2. edit_last_own & latest_own_ts skip ephemeral and deleted ghost own messages.
            assert_eq!(l.latest_own_ts(cx), Some(real_ts.clone()));
            l.edit_last_own(window, cx);
            assert_eq!(l.data.read(cx).editing, Some(real_ts.clone()));

            // 3. reveal() with a ts NEWER than the loaded tail stays at newest and does not emit NeedHistorySince.
            l.reveal(&Ts::from("1700009999.000100"), cx);
            assert_eq!(*need_history_count.borrow(), 0);
            assert_eq!(l.data.read(cx).highlighted, Some(newest_ts.clone()));

            // 4. finish_jump() when the target ts was deleted highlights the landed message ts on Reached,
            //    and does NOT highlight on Start or Failed.
            l.pending_highlight = Some(Ts::from("1700000150.000100"));
            l.finish_jump(l.jump_id, JumpFinish::Reached, cx);
            assert_eq!(l.data.read(cx).highlighted, Some(ghost_ts.clone()));

            l.data.update(cx, |d, _| d.highlighted = None);
            l.pending_highlight = Some(Ts::from("1600000000.000100"));
            l.finish_jump(l.jump_id, JumpFinish::Start, cx);
            assert_eq!(
                l.data.read(cx).highlighted,
                None,
                "Start outcome must not highlight row 0 when target was unreachable"
            );

            l.pending_highlight = Some(Ts::from("1600000000.000100"));
            l.finish_jump(l.jump_id, JumpFinish::Failed, cx);
            assert_eq!(
                l.data.read(cx).highlighted,
                None,
                "Failed outcome must not highlight any row"
            );
        });
    });
}

#[gpui::test]
fn highlight_background_preserves_row_layout_and_pending_jump_shows_loading_row(
    cx: &mut gpui::TestAppContext,
) {
    use gpui_kit::gpui::{AppContext as _, IntoElement, Render, Window};
    use slackless_core::types::{ChannelId, Message, Ts, UserId};
    use std::cell::RefCell;
    use std::rc::Rc;

    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });
    let fixtures = std::sync::Arc::new(crate::fixtures::load());
    let ch = ChannelId::from("C_OVERLAY_TEST");
    let target_ts = Ts::from("1700000200.000100");
    let msg_a = Message {
        ts: Ts::from("1700000100.000100"),
        user: Some(UserId::from("U0ME")),
        text: "row-before-highlight".into(),
        ..Default::default()
    };
    let msg_b = Message {
        ts: target_ts.clone(),
        user: Some(UserId::from("U0ME")),
        text: "row-highlight-target".into(),
        ..Default::default()
    };

    struct Host {
        list: gpui_kit::gpui::Entity<MessageList>,
    }
    impl Render for Host {
        fn render(
            &mut self,
            _: &mut Window,
            _: &mut gpui_kit::gpui::Context<Self>,
        ) -> impl IntoElement {
            self.list.clone()
        }
    }

    let slot = Rc::new(RefCell::new(None));
    let slot_c = slot.clone();
    let ch_c = ch.clone();
    let (_root, vcx) = cx.add_window_view(move |window, cx| {
        let view = cx.new(|cx| {
            let list = MessageList::new(fixtures, ch_c, window, cx);
            *slot_c.borrow_mut() = Some(list.clone());
            Host { list }
        });
        gpui_kit::base::Root::new(view, window, cx)
    });
    let list = slot.borrow_mut().take().unwrap();
    vcx.run_until_parked();

    vcx.update(|window, cx| {
        list.update(cx, |l, cx| {
            l.set_history(ch.clone(), vec![msg_a.clone(), msg_b.clone()], cx);
        });
        let _ = window.draw(cx);
    });
    let before_pos =
        vcx.update(|window, cx| painted_position("row-highlight-target", 0, window, cx));

    // Highlight via `reveal` and verify the painted text stays at the exact same pixel origin.
    vcx.update(|window, cx| {
        list.update(cx, |l, cx| l.reveal(&target_ts, cx));
        let _ = window.draw(cx);
    });
    let after_pos =
        vcx.update(|window, cx| painted_position("row-highlight-target", 0, window, cx));
    assert_eq!(
        before_pos, after_pos,
        "highlighting a message row must not shift layout"
    );

    // Reveal an unloaded older target -> loading row turns on at the top; finish_jump clears it.
    vcx.update(|window, cx| {
        list.update(cx, |l, cx| {
            l.reveal(&Ts::from("1600000000.000100"), cx);
            assert!(
                l.is_loading_jump(cx),
                "pending far-back reveal must enable the top loading row"
            );
        });
        let _ = window.draw(cx);
        list.update(cx, |l, cx| {
            l.finish_jump(l.jump_id, JumpFinish::Failed, cx);
            assert!(
                !l.is_loading_jump(cx),
                "finish_jump must clear the top loading row"
            );
        });
    });
}

#[gpui::test]
fn scoped_panes_keep_thread_selection_out_of_main_chat(cx: &mut TestAppContext) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });

    const MAIN_TOP: &str = "Main chat earlier item one";
    const MAIN_ALIGNED: &str = "Main chat item aligned with thread tail";
    const THREAD_BODY: &str =
        "Thread reply line one that wraps onto a second line for gap hit test";
    const THREAD_FOOTER: &str = "Thread reply footer line";

    struct TwoPaneHost {
        main_pane: SelectionPaneId,
        side_pane: SelectionPaneId,
    }

    impl Render for TwoPaneHost {
        fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let main_order = message_order(&Ts::new("1700000100.000000"));
            let thread_order = message_order(&Ts::new("1700000200.000000"));
            let left = with_selection_pane(
                self.main_pane,
                v_flex()
                    .w(px(220.))
                    .h_full()
                    .gap(px(28.))
                    .child(selectable_text(
                        "main-top",
                        0,
                        MAIN_TOP.to_owned(),
                        None,
                        main_order,
                        cx,
                    ))
                    .child(selectable_text(
                        "main-aligned",
                        1,
                        MAIN_ALIGNED.to_owned(),
                        None,
                        main_order + 1,
                        cx,
                    )),
            );
            let right = with_selection_pane(
                self.side_pane,
                v_flex()
                    .w(px(220.))
                    .h_full()
                    .child(selectable_text(
                        "thread-body",
                        0,
                        THREAD_BODY.to_owned(),
                        None,
                        thread_order,
                        cx,
                    ))
                    .child(div().h(px(16.)))
                    .child(selectable_text(
                        "thread-footer",
                        1,
                        THREAD_FOOTER.to_owned(),
                        None,
                        thread_order + 1,
                        cx,
                    )),
            );
            h_flex().size_full().gap(px(16.)).child(left).child(right)
        }
    }

    let (_root, cx) = cx.add_window_view(|window, cx| {
        let view = cx.new(|_| TwoPaneHost {
            main_pane: SelectionPaneId::default(),
            side_pane: SelectionPaneId::new(),
        });
        gpui_kit::base::Root::new(view, window, cx)
    });
    cx.run_until_parked();
    cx.update(|window, cx| {
        let _ = window.draw(cx);
        let _ = window.draw(cx);
    });

    // 1. Drag from the middle of the thread body down into the blank 16px gap below it.
    //    Without per-pane isolation, `endpoint()` falls back by Y to `MAIN_ALIGNED` in the left pane.
    let start_ix = THREAD_BODY.find("wraps").unwrap();
    press_at(THREAD_BODY, start_ix, 1, cx);
    let gap_pos = cx.update(|_window, _cx| {
        let body_bounds = PAINTED.with(|painted| {
            painted
                .borrow()
                .iter()
                .rev()
                .find(|(t, _)| t.as_ref() == THREAD_BODY)
                .map(|(_, layout)| layout.bounds())
                .unwrap()
        });
        point(body_bounds.right() - px(4.), body_bounds.bottom() + px(8.))
    });
    cx.simulate_event(gpui::MouseMoveEvent {
        position: gap_pos,
        pressed_button: Some(MouseButton::Left),
        modifiers: Modifiers::default(),
    });
    release_at(gap_pos, 1, cx);

    let thread_selected = selected_text(cx);
    assert!(
        thread_selected.contains("wraps"),
        "expected thread text to be selected, got {thread_selected:?}"
    );
    assert!(
        !thread_selected.contains("Main chat"),
        "thread drag into gap must not select main-chat text, got {thread_selected:?}"
    );

    // 2. Dragging in the main pane switches back to the main pane and selects only main-chat text.
    let main_start = MAIN_ALIGNED.find("aligned").unwrap();
    let main_end = MAIN_ALIGNED.len() - 1;
    press_at(MAIN_ALIGNED, main_start, 1, cx);
    let end = drag_to(MAIN_ALIGNED, main_end, cx);
    release_at(end, 1, cx);

    let main_selected = selected_text(cx);
    assert!(
        main_selected.contains("aligned"),
        "expected main-chat text to be selected, got {main_selected:?}"
    );
    assert!(
        !main_selected.contains("Thread reply"),
        "main-chat drag must not include thread text, got {main_selected:?}"
    );
}

#[gpui::test]
fn message_list_renders_cards_tombstones_deleted_ghosts_and_toggles_visibility(
    cx: &mut TestAppContext,
) {
    with_transcript("C0ENG", cx, |harness, cx| {
        let eng = ChannelId::from("C0ENG");
        let ghost_ts = Ts::from("1700009900.000100");
        let mut ghost = Message {
            ts: ghost_ts.clone(),
            user: Some(UserId::from("U0ALICE")),
            text: "Secret message deleted by sender".into(),
            ..Default::default()
        };
        ghost.extra.insert(
            crate::bridge::DELETED_EXTRA_KEY.to_owned(),
            serde_json::Value::Bool(true),
        );
        let tombstone = Message {
            ts: Ts::from("1700009901.000100"),
            subtype: Some(MessageSubtype::Other("tombstone".into())),
            text: "This message was deleted.".into(),
            reply_count: Some(2),
            ..Default::default()
        };
        let mut live_huddle_card = Message {
            ts: Ts::from("1700009902.000100"),
            subtype: Some(MessageSubtype::HuddleThread),
            user: Some(UserId::from("U0ALICE")),
            text: "A huddle started".into(),
            reply_count: Some(3),
            ..Default::default()
        };
        live_huddle_card.extra.insert(
            "room".to_owned(),
            serde_json::json!({
                "id": "R0LIVE",
                "name": "Architecture Huddle",
                "has_ended": false,
                "participants": ["U0ALICE", "U0BOB"],
                "date_start": crate::messages::now_secs()
            }),
        );
        let mut ended_huddle_card = Message {
            ts: Ts::from("1700009902.500100"),
            subtype: Some(MessageSubtype::HuddleThread),
            user: Some(UserId::from("U0ALICE")),
            text: "A huddle happened".into(),
            reply_count: Some(2),
            ..Default::default()
        };
        ended_huddle_card.extra.insert(
            "room".to_owned(),
            serde_json::json!({
                "id": "R0ENDED",
                "has_ended": true,
                "participant_history": ["U0ALICE"],
                "date_start": 1_700_000_000u64,
                "date_end": 1_700_000_420u64
            }),
        );
        let broadcast = Message {
            ts: Ts::from("1700009903.000100"),
            subtype: Some(MessageSubtype::ThreadBroadcast),
            thread_ts: Some(Ts::from("1700009901.000100")),
            user: Some(UserId::from("U0ALICE")),
            text: "Also sent to the channel".into(),
            ..Default::default()
        };

        let card_events: Rc<std::cell::RefCell<Vec<&'static str>>> =
            Rc::new(std::cell::RefCell::new(Vec::new()));
        let card_ev_cb = card_events.clone();
        cx.update(|window, cx| {
            let list = harness.read(cx).list.clone();
            cx.subscribe(&list, move |_, ev, _| match ev {
                MessageListEvent::JoinHuddle(_) => card_ev_cb.borrow_mut().push("join_huddle"),
                MessageListEvent::OpenThread { .. } => card_ev_cb.borrow_mut().push("open_thread"),
                _ => {}
            })
            .detach();
            list.update(cx, |l, cx| {
                for m in [
                    ghost,
                    tombstone,
                    live_huddle_card,
                    ended_huddle_card,
                    broadcast,
                ] {
                    l.append(eng.clone(), m, cx);
                }
            });
            let _ = window.draw(cx);
            assert!(
                !list
                    .read(cx)
                    .data
                    .read(cx)
                    .toggled_deleted
                    .contains(&ghost_ts),
                "deleted ghost must start collapsed"
            );
            list.update(cx, |l, cx| {
                l.toggle_deleted(&ghost_ts, cx);
            });
            let _ = window.draw(cx);
            assert!(
                list.read(cx)
                    .data
                    .read(cx)
                    .toggled_deleted
                    .contains(&ghost_ts),
                "toggle_deleted must expand the deleted ghost"
            );
            list.update(cx, |l, cx| {
                l.toggle_deleted(&ghost_ts, cx);
            });
            let _ = window.draw(cx);
            assert!(
                !list
                    .read(cx)
                    .data
                    .read(cx)
                    .toggled_deleted
                    .contains(&ghost_ts)
            );
        });
        let join_pt = cx
            .debug_bounds("huddle-card-join-1700009902.000100")
            .expect("live huddle card must render Join Huddle button")
            .center();
        cx.simulate_click(join_pt, gpui::Modifiers::default());
        let thread_pt = cx
            .debug_bounds("huddle-card-thread-1700009902.500100")
            .expect("ended huddle card must render Thread button")
            .center();
        cx.simulate_click(thread_pt, gpui::Modifiers::default());
        cx.run_until_parked();
        assert!(
            card_events.borrow().contains(&"join_huddle"),
            "clicking live huddle Join Huddle button must emit JoinHuddle"
        );
        assert!(
            card_events.borrow().contains(&"open_thread"),
            "clicking ended huddle Thread button must emit OpenThread"
        );
    });
}

#[gpui::test]
fn message_list_actions_reactions_edit_delete_and_jumps_update_state_and_emit_events(
    cx: &mut TestAppContext,
) {
    use crate::actions::MessageAction;
    use gpui_kit::component::WindowExt as _;
    use std::cell::RefCell;

    with_transcript("C0ENG", cx, |harness, cx| {
        let list = cx.read(|cx| harness.read(cx).list.clone());
        let events: Rc<RefCell<Vec<&'static str>>> = Rc::new(RefCell::new(Vec::new()));
        let ev_cb = events.clone();
        cx.update(|_, cx| {
            cx.subscribe(&list, move |_, ev, _| {
                let tag = match ev {
                    MessageListEvent::Changed {
                        change: MessageChange::MarkUnread { .. },
                        ..
                    } => "mark_unread",
                    MessageListEvent::Changed { .. } => "changed",
                    MessageListEvent::Later(_) => "save",
                    MessageListEvent::OpenThread { .. } => "open_thread",
                    MessageListEvent::Forward(_) => "forward",
                    MessageListEvent::PickReaction { .. } => "pick_reaction",
                    _ => "other",
                };
                ev_cb.borrow_mut().push(tag);
            })
            .detach();
        });

        let eng = ChannelId::from("C0ENG");
        let own_ts = Ts::from("1700009950.000100");
        let own_msg = cx.read(|cx| Message {
            ts: own_ts.clone(),
            user: Some(list.read(cx).fixtures.self_user.clone()),
            text: "Deploy v2 ready".into(),
            ..Default::default()
        });

        cx.update(|window, cx| {
            list.update(cx, |l, cx| {
                l.append(eng.clone(), own_msg.clone(), cx);
                l.add_reaction(&eng, &own_ts, "rocket", cx);
                l.run_action(
                    &own_ts,
                    MessageAction::ToggleReaction("rocket".into()),
                    window,
                    cx,
                );
                l.run_action(&own_ts, MessageAction::React("eyes".into()), window, cx);
                l.run_action(&own_ts, MessageAction::SaveForLater, window, cx);
                l.run_action(&own_ts, MessageAction::MarkUnread, window, cx);
                l.run_action(&own_ts, MessageAction::CopyText, window, cx);
                l.run_action(&own_ts, MessageAction::CopyLink, window, cx);
                l.run_action(&own_ts, MessageAction::Forward, window, cx);
                l.run_action(&own_ts, MessageAction::ReplyInThread, window, cx);
                l.run_action(&own_ts, MessageAction::Edit, window, cx);
                assert!(
                    l.is_editing_for_test(cx),
                    "Edit action must open inline editor"
                );
                l.insert_edit_emoji(
                    &crate::emoji::EmojiChoice {
                        name: "rocket".into(),
                        glyph: Some("🚀".into()),
                    },
                    window,
                    cx,
                );
                l.cancel_edit(cx);
                assert!(!l.is_editing_for_test(cx));

                l.step_focus(true, cx);
                l.jump(Jump::Recent, cx);
                l.jump_to_unread(cx);
                l.set_block_suggestions("k1#1".into(), vec![("Option A".into(), "a".into())], cx);
                l.reset_deleted_overrides(cx);

                // Delete opens a ConfirmDialog; Enter confirms and removes/emits Delete.
                l.run_action(&own_ts, MessageAction::Delete, window, cx);
            });
            let _ = window.draw(cx);
            assert!(
                window.has_active_dialog(cx),
                "Delete must open ConfirmDialog"
            );
        });
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();

        let recorded = events.borrow();
        for expected in ["changed", "save", "mark_unread", "open_thread", "forward"] {
            assert!(
                recorded.contains(&expected),
                "expected {expected} event from MessageList actions, got {:?}",
                *recorded
            );
        }
    });
}

#[gpui::test]
fn code_block_copy_membership_lines_call_info_and_extended_actions_work(cx: &mut TestAppContext) {
    use crate::actions::MessageAction;
    use gpui_kit::component::WindowExt as _;
    use slackless_core::types::{Attachment, AttachmentAction, File, FileId};
    use std::cell::RefCell;

    with_transcript("C0ENG", cx, |harness, cx| {
        let list = cx.read(|cx| harness.read(cx).list.clone());
        let events: Rc<RefCell<Vec<&'static str>>> = Rc::new(RefCell::new(Vec::new()));
        let ev_cb = events.clone();
        cx.update(|_, cx| {
            cx.subscribe(&list, move |_, ev, _| {
                let tag = match ev {
                    MessageListEvent::Changed {
                        change: MessageChange::Pin { .. },
                        ..
                    } => "pin",
                    MessageListEvent::Changed {
                        change: MessageChange::BlockAction(_),
                        ..
                    } => "block_action",
                    MessageListEvent::Changed {
                        change: MessageChange::AttachmentAction(_),
                        ..
                    } => "attachment_action",
                    MessageListEvent::Later(_) => "later",
                    MessageListEvent::OpenProfile(_) => "profile",
                    MessageListEvent::OpenImage { .. } => "open_image",
                    MessageListEvent::ViewHistory { .. } => "history",
                    MessageListEvent::AddToList { .. } => "add_to_list",
                    MessageListEvent::JoinHuddle(_) => "join_huddle",
                    MessageListEvent::PickReaction { .. } => "pick_reaction",
                    _ => "other",
                };
                ev_cb.borrow_mut().push(tag);
            })
            .detach();
        });

        let eng = ChannelId::from("C0ENG");
        let me = cx.read(|cx| list.read(cx).fixtures.self_user.clone());
        let code_ts = Ts::from("1700009960.000100");
        let eph_ts = Ts::from("1700009961.000100");
        let img_ts = Ts::from("1700009962.000100");
        let code_msg = Message {
            ts: code_ts.clone(),
            user: Some(me.clone()),
            text: "```\nlet answer = 42;\n```".into(),
            ..Default::default()
        };
        let eph_msg = Message {
            ts: eph_ts.clone(),
            user: Some(me.clone()),
            text: "Only visible to you".into(),
            is_ephemeral: true,
            ..Default::default()
        };
        let img_msg = Message {
            ts: img_ts.clone(),
            user: Some(me.clone()),
            text: "Image and interactive message".into(),
            bot_id: Some("B0BOT".into()),
            bot_profile: Some(slackless_core::types::BotProfile {
                id: slackless_core::types::BotId::from("B0BOT"),
                app_id: Some("A0APP".into()),
                name: "DeployBot".into(),
                ..Default::default()
            }),
            files: vec![File {
                id: FileId::from("F_MSG_IMG"),
                name: Some("arch.png".into()),
                mimetype: Some("image/png".into()),
                filetype: Some("png".into()),
                original_w: Some(640),
                original_h: Some(480),
                url_private: Some("https://files.slack.com/pri/arch.png".into()),
                ..Default::default()
            }],
            attachments: vec![Attachment {
                callback_id: Some("deploy_cb".into()),
                actions: vec![AttachmentAction {
                    name: "approve".into(),
                    text: "Approve".into(),
                    value: Some("yes".into()),
                    ..Default::default()
                }],
                ..Default::default()
            }],
            ..Default::default()
        };

        // Append membership subtypes, code block, ephemeral, and image messages + cache call info.
        cx.update(|window, cx| {
            list.update(cx, |l, cx| {
                for (ix, sub) in [
                    "channel_join",
                    "channel_leave",
                    "channel_topic",
                    "channel_purpose",
                    "channel_name",
                ]
                .into_iter()
                .enumerate()
                {
                    l.append(
                        eng.clone(),
                        Message {
                            ts: Ts::from(format!("170000995{ix}.000100")),
                            user: Some(me.clone()),
                            subtype: Some(sub.into()),
                            text: format!("updated {sub}"),
                            ..Default::default()
                        },
                        cx,
                    );
                }
                l.append(eng.clone(), code_msg.clone(), cx);
                l.append(eng.clone(), eph_msg.clone(), cx);
                l.append(eng.clone(), img_msg.clone(), cx);
                l.set_call_info(
                    "R0CALL".into(),
                    slackless_core::api::CallInfo {
                        id: "R0CALL".into(),
                        title: Some("Incident triage".into()),
                        join_url: Some("https://meet.example.com/triage".into()),
                        ..Default::default()
                    },
                    cx,
                );
                // Mark workspace live so block/attachment action dispatches emit MessageChange.
                let mut fx = crate::fixtures::load();
                fx.sample = false;
                l.set_fixtures(Arc::new(fx), cx);
                l.jump(Jump::Beginning, cx);
                l.jump(Jump::Recent, cx);
            });
            let _ = window.draw(cx);
        });

        // Clicking the code block Copy button copies the fenced code to clipboard.
        let copy_pt = cx
            .debug_bounds("copy-code-1700009960.000100-t0-0")
            .expect("code block copy button must render")
            .center();
        cx.simulate_mouse_move(copy_pt, None, gpui::Modifiers::default());
        cx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        cx.simulate_click(copy_pt, gpui::Modifiers::default());
        cx.run_until_parked();
        cx.update(|window, cx| {
            let _ = window.draw(cx);
            let copied = cx
                .read_from_clipboard()
                .and_then(|item| item.text())
                .unwrap_or_default();
            assert_eq!(copied, "let answer = 42;");
        });

        // Run remaining MessageList::run_action branches (inline edit render, pin, remind, ephemeral, image, block/attachment actions).
        cx.update(|window, cx| {
            list.update(cx, |l, cx| {
                // Render inline edit mode (covers editing_avatar) then cancel.
                l.run_action(&code_ts, MessageAction::Edit, window, cx);
            });
            let _ = window.draw(cx);
            assert!(list.read(cx).is_editing_for_test(cx));
            list.update(cx, |l, cx| {
                l.cancel_edit(cx);
                l.run_action(
                    &code_ts,
                    MessageAction::PickReaction(gpui::point(gpui::px(10.), gpui::px(10.))),
                    window,
                    cx,
                );
                l.run_action(
                    &code_ts,
                    MessageAction::RemindMe(crate::later::Remind::InOneHour),
                    window,
                    cx,
                );
                l.run_action(&code_ts, MessageAction::TogglePin, window, cx);
                l.run_action(&code_ts, MessageAction::OpenProfile(me.clone()), window, cx);
                l.run_action(
                    &img_ts,
                    MessageAction::OpenImage(crate::image_viewer::ImageOrigin::File(0)),
                    window,
                    cx,
                );
                l.run_action(&code_ts, MessageAction::ViewHistory, window, cx);
                l.run_action(&code_ts, MessageAction::AddToList, window, cx);
                l.run_action(&code_ts, MessageAction::JoinHuddle, window, cx);
                l.run_action(&eph_ts, MessageAction::DismissEphemeral, window, cx);
                l.run_action(
                    &img_ts,
                    MessageAction::BlockAction {
                        action: serde_json::json!({
                            "type": "button",
                            "action_id": "act_1",
                            "block_id": "blk_1",
                            "value": "go"
                        }),
                        attachment: None,
                    },
                    window,
                    cx,
                );
                l.run_action(
                    &img_ts,
                    MessageAction::AttachmentAction(crate::actions::AttachmentActionClick {
                        action: serde_json::json!({
                            "name": "approve",
                            "value": "yes"
                        }),
                        attachment_id: "1".into(),
                        callback_id: "deploy_cb".into(),
                    }),
                    window,
                    cx,
                );
                l.run_action(&code_ts, MessageAction::RemindCustom, window, cx);
            });
            let _ = window.draw(cx);
            assert!(
                window.has_active_dialog(cx),
                "RemindCustom must open the custom reminder dialog"
            );
            window.close_dialog(cx);
            assert!(
                !list
                    .read(cx)
                    .data
                    .read(cx)
                    .messages
                    .iter()
                    .any(|m| m.ts == eph_ts),
                "DismissEphemeral must remove the ephemeral message"
            );
        });
        cx.run_until_parked();

        let recorded = events.borrow();
        for expected in [
            "pick_reaction",
            "later",
            "pin",
            "profile",
            "open_image",
            "history",
            "add_to_list",
            "join_huddle",
            "block_action",
            "attachment_action",
        ] {
            assert!(
                recorded.contains(&expected),
                "expected {expected} event from MessageList, got {:?}",
                *recorded
            );
        }
    });
}

#[gpui::test]
fn messages_rows_broadcast_hidden_media_editing_membership_and_rich_inline_render_and_route(
    cx: &mut gpui::TestAppContext,
) {
    use gpui::Modifiers;
    use slackless_core::types::{File, FileId, Message, MessageSubtype, Ts};

    let fixtures = Arc::new(crate::fixtures::load());
    let ch = fixtures.channels[0].id.clone();
    let me = fixtures.self_user.clone();
    let root_ts = Ts::from("1700008001.000100");
    let bc_ts = Ts::from("1700008002.000100");
    let file_ts = Ts::from("1700008003.000100");
    let edit_ts = Ts::from("1700008004.000100");

    let root_msg = Message {
        ts: root_ts.clone(),
        user: Some(me.clone()),
        text: "Original thread topic".into(),
        reply_count: Some(2),
        ..Default::default()
    };
    let bc_msg = Message {
        ts: bc_ts.clone(),
        thread_ts: Some(root_ts.clone()),
        subtype: Some(MessageSubtype::ThreadBroadcast),
        root: Some(Box::new(root_msg.clone())),
        user: Some(me.clone()),
        text: "<!date^1700000000^{date_short}|Nov 14> <!here> <!channel> <!subteam^S01|@eng> <mailto:ops@example.com|ops> *bold* _italic_ ~strike~ `code` :rocket:".into(),
        ..Default::default()
    };
    let file_msg = Message {
        ts: file_ts.clone(),
        user: Some(me.clone()),
        text: "With attachment".into(),
        files: vec![File {
            id: FileId::from("F0HIDE"),
            name: Some("report.pdf".into()),
            mimetype: Some("application/pdf".into()),
            ..Default::default()
        }],
        ..Default::default()
    };
    let edit_msg = Message {
        ts: edit_ts.clone(),
        user: Some(me.clone()),
        text: "Being edited".into(),
        ..Default::default()
    };
    let join_msg = Message {
        ts: Ts::from("1700008005.000100"),
        subtype: Some(MessageSubtype::ChannelJoin),
        user: Some(me.clone()),
        text: "joined the channel".into(),
        ..Default::default()
    };
    let topic_msg = Message {
        ts: Ts::from("1700008006.000100"),
        subtype: Some(MessageSubtype::ChannelTopic),
        user: Some(me.clone()),
        text: "set the channel topic: Shipping".into(),
        ..Default::default()
    };

    let msgs = vec![root_msg, bc_msg, file_msg, edit_msg, join_msg, topic_msg];
    with_transcript(ch.as_str(), cx, |harness, cx| {
        let list = harness.read_with(cx, |h, _| h.list.clone());
        let links_hit: Rc<RefCell<Vec<LinkTarget>>> = Rc::new(RefCell::new(Vec::new()));
        let links_sub = links_hit.clone();
        cx.update(|window, cx| {
            cx.subscribe(&list, move |_, ev: &MessageListEvent, _| {
                if let MessageListEvent::OpenLink(target) = ev {
                    links_sub.borrow_mut().push(target.clone());
                }
            })
            .detach();
            crate::preferences::set_display_prefs(
                &crate::preferences::Settings {
                    inline_media: false,
                    ..Default::default()
                },
                cx,
            );
            list.update(cx, |l, cx| {
                for m in msgs {
                    l.append(ch.clone(), m, cx);
                }
                l.run_action(&edit_ts, MessageAction::Edit, window, cx);
                l.jump(Jump::Recent, cx);
            });
            let _ = window.draw(cx);
        });
        // Clicking the broadcast reference chip must route LinkTarget::Thread to root_ts.
        let bc_sel: &'static str =
            Box::leak(format!("broadcast-{}", bc_ts.as_str()).into_boxed_str());
        let bc_pt = cx
            .debug_bounds(bc_sel)
            .expect("ThreadBroadcast link chip must render")
            .center();
        cx.simulate_click(bc_pt, Modifiers::default());
        cx.run_until_parked();
        assert!(
            links_hit.borrow().iter().any(|t| matches!(
                t,
                LinkTarget::Thread { thread_ts, .. } if *thread_ts == root_ts
            )),
            "clicking broadcast reference must emit OpenLink(Thread) for root_ts, got {:?}",
            links_hit.borrow()
        );
    });
}

#[gpui::test]
fn messages_rich_text_headers_dividers_lists_quotes_edited_badge_and_chips_route_links(
    cx: &mut gpui::TestAppContext,
) {
    use gpui::Modifiers;
    use std::cell::RefCell;
    use std::rc::Rc;

    let fx = crate::fixtures::load();
    let ch = fx.channels[0].id.clone();
    let me = fx.self_user.clone();
    let edited_ts = Ts::from("1700008101.000100");
    let rich_ts = Ts::from("1700008102.000100");

    // 1. Mrkdwn blockquote + code block + edited badge (`render_mrkdwn` + `edited_badge`).
    let edited_code_msg = Message {
        ts: edited_ts.clone(),
        user: Some(me.clone()),
        text: "> Quoted line\n>\n> Second quote\n```rust\nlet x = 1;\n```".into(),
        edited: Some(slackless_core::types::Edited {
            user: Some(me.clone()),
            ts: Ts::from("1700008101.000200"),
        }),
        ..Default::default()
    };
    // 2. Rich text with header levels 1/2/3, divider, ordered + bulleted lists, color swatch, and doc link chip.
    let rich_block: slackless_core::types::Block = serde_json::from_value(serde_json::json!({
        "type": "rich_text",
        "elements": [
            {
                "type": "rich_text_header",
                "level": 1,
                "elements": [{ "type": "text", "text": "H1 Release Notes" }]
            },
            {
                "type": "rich_text_header",
                "level": 2,
                "elements": [{ "type": "text", "text": "H2 Highlights" }]
            },
            {
                "type": "rich_text_header",
                "level": 3,
                "elements": [{ "type": "text", "text": "H3 Details" }]
            },
            { "type": "rich_text_divider" },
            {
                "type": "rich_text_list",
                "style": "ordered",
                "indent": 0,
                "elements": [{
                    "type": "rich_text_section",
                    "elements": [
                        { "type": "text", "text": "Accent " },
                        { "type": "color", "value": "#36C5F0" },
                        { "type": "text", "text": " " },
                        { "type": "link", "url": "https://docs.google.com/document/d/abc123", "text": "Design Doc" }
                    ]
                }]
            },
            {
                "type": "rich_text_list",
                "style": "bullet",
                "indent": 1,
                "elements": [{
                    "type": "rich_text_section",
                    "elements": [{ "type": "text", "text": "Nested bullet item" }]
                }]
            }
        ]
    }))
    .expect("rich_text Block");
    let rich_msg = Message {
        ts: rich_ts.clone(),
        user: Some(me),
        text: "rich fallback".into(),
        blocks: vec![rich_block],
        ..Default::default()
    };

    with_transcript(ch.as_str(), cx, |harness, cx| {
        let list = harness.read_with(cx, |h, _| h.list.clone());
        let links_hit: Rc<RefCell<Vec<LinkTarget>>> = Rc::new(RefCell::new(Vec::new()));
        let links_sub = links_hit.clone();
        cx.update(|window, cx| {
            cx.subscribe(&list, move |_, ev: &MessageListEvent, _| {
                if let MessageListEvent::OpenLink(target) = ev {
                    links_sub.borrow_mut().push(target.clone());
                }
            })
            .detach();
            list.update(cx, |l, cx| {
                l.append(ch.clone(), edited_code_msg, cx);
                l.append(ch.clone(), rich_msg, cx);
                l.jump(Jump::Recent, cx);
            });
            let _ = window.draw(cx);
        });

        // Clicking `(edited)` badge after code block must route LinkTarget::EditHistory.
        let ed_sel: &'static str =
            Box::leak(format!("{}-t0-edited", edited_ts.as_str()).into_boxed_str());
        let ed_pt = cx
            .debug_bounds(ed_sel)
            .expect("code-block (edited) badge must render")
            .center();
        cx.simulate_click(ed_pt, Modifiers::default());
        cx.run_until_parked();
        assert!(
            links_hit
                .borrow()
                .iter()
                .any(|t| matches!(t, LinkTarget::EditHistory { .. })),
            "clicking (edited) badge must emit OpenLink(EditHistory); got {:?}",
            links_hit.borrow()
        );
    });
}

#[gpui::test]
fn selectable_wrapped_spans_link_hover_right_click_and_code_multiclick_work(
    cx: &mut TestAppContext,
) {
    use gpui_kit::gpui::{ScrollDelta, ScrollEvent};

    let fx = crate::fixtures::load();
    let ch = fx.channels[0].id.clone();
    let me = fx.self_user.clone();
    let peer = fx
        .people()
        .find(|u| u.id != me && !u.is_bot)
        .expect("peer")
        .id
        .clone();

    let rich_ts = Ts::from("1700099100.000100");
    let code_ts = Ts::from("1700099101.000100");
    let rich_msg = Message {
        ts: rich_ts.clone(),
        user: Some(me.clone()),
        text: format!(
            "Ping <@{}> check <https://example.com/very/long/wrapped/path/segment/for/testing|https://example.com/very/long/wrapped/path/segment/for/testing> and `alpha_beta gamma` plus `very long inline code span that wraps across multiple narrow viewport lines`",
            peer.as_str()
        ),
        ..Default::default()
    };
    let fenced_msg = Message {
        ts: code_ts.clone(),
        user: Some(me),
        text: "```rust\nlet first_line = 1;\nlet second_line = 2;\n```".into(),
        ..Default::default()
    };

    with_transcript(ch.as_str(), cx, |harness, cx| {
        let list = harness.read_with(cx, |h, _| h.list.clone());
        PAINTED.with(|p| p.borrow_mut().clear());
        cx.update(|window, cx| {
            list.update(cx, |l, cx| {
                l.append(ch.clone(), rich_msg, cx);
                l.append(ch.clone(), fenced_msg, cx);
                l.jump(Jump::Recent, cx);
            });
            let _ = window.draw(cx);
        });

        // Locate painted paragraphs for inline rich text and fenced code block.
        let (rich_text, fenced_text) = PAINTED.with(|p| {
            let b = p.borrow();
            let r = b
                .iter()
                .rev()
                .find(|(t, _)| t.contains("alpha_beta"))
                .map(|(t, _)| t.to_string())
                .expect("rich paragraph painted");
            let f = b
                .iter()
                .rev()
                .find(|(t, _)| t.contains("first_line"))
                .map(|(t, _)| t.to_string())
                .expect("fenced code block painted");
            (r, f)
        });

        // 1. Hover over @mention -> move to URL -> right-click URL -> scroll wheel dismisses hover.
        let mention_ix = rich_text.find('@').expect("@mention in painted text") + 1;
        let url_ix = rich_text.find("https://example.com").expect("URL painted") + 8;
        let mention_pt = cx.update(|w, cx| painted_position(&rich_text, mention_ix, w, cx));
        let url_pt = cx.update(|w, cx| painted_position(&rich_text, url_ix, w, cx));

        cx.simulate_mouse_move(mention_pt, None, Modifiers::default());
        cx.update(|w, cx| {
            let _ = w.draw(cx);
        });
        cx.simulate_mouse_move(url_pt, None, Modifiers::default());
        cx.update(|w, cx| {
            let _ = w.draw(cx);
        });
        // Right-clicking a URL sets the window's context link.
        cx.simulate_event(gpui_kit::gpui::MouseDownEvent {
            position: url_pt,
            modifiers: Modifiers::default(),
            button: MouseButton::Right,
            click_count: 1,
            first_mouse: false,
        });
        // Scroll wheel over hovered link clears hover state cleanly.
        cx.simulate_event(ScrollEvent {
            position: url_pt,
            delta: ScrollDelta::Lines(point(0.0, -1.0)),
            ..Default::default()
        });

        // 2. Double-click inside inline code selects bounded word (`alpha_beta`); triple-click selects only the inline code span (`alpha_beta gamma`).
        let code_word_ix = rich_text.find("alpha_beta").expect("inline code word") + 2;
        let p2 = press_at(&rich_text, code_word_ix, 2, cx);
        release_at(p2, 2, cx);
        let dbl = selected_text(cx);
        assert_eq!(
            dbl, "alpha_beta",
            "double-click inside inline code must select only that word"
        );

        let p3 = press_at(&rich_text, code_word_ix, 3, cx);
        release_at(p3, 3, cx);
        let tri = selected_text(cx);
        assert_eq!(
            tri, "alpha_beta gamma",
            "triple-click inside inline code must clamp selection to the inline code pill"
        );

        // 3. Triple-click inside fenced code block selects the entire code block across lines.
        let fenced_ix = fenced_text.find("first_line").expect("fenced code") + 2;
        let pf = press_at(&fenced_text, fenced_ix, 3, cx);
        release_at(pf, 3, cx);
        let sel_fenced = selected_text(cx);
        assert!(
            sel_fenced.contains("first_line") && sel_fenced.contains("second_line"),
            "triple-click inside fenced code block must select all lines; got {sel_fenced:?}"
        );
    });
}

#[gpui::test]
fn unread_scroll_survives_one_row_first_paint_and_lands_on_first_unread(cx: &mut TestAppContext) {
    with_transcript("D0ALICE", cx, |harness, cx| {
        cx.update(|_, cx| {
            let list = harness.read(cx).list.clone();
            let channel = ChannelId::from("D0ALICE");
            let self_user = list.read(cx).fixtures.self_user.clone();
            let other_user = UserId::from("U0ALICE");

            // Seed unread counts on D0ALICE (`last_read = 1700000100.000100`, `latest = 1700000160.000100`).
            let mut counts = list.read(cx).fixtures.counts.clone();
            counts.insert(
                channel.clone(),
                slackless_core::api::ConversationCounts {
                    id: channel.clone(),
                    last_read: Some(Ts::from("1700000100.000100")),
                    latest: Some(Ts::from("1700000160.000100")),
                    has_unreads: true,
                    mention_count: 1,
                    ..Default::default()
                },
            );
            let fx = list.read(cx).fixtures.with_counts(counts);
            list.update(cx, |list, cx| {
                list.set_fixtures(Arc::new(fx), cx);
                list.set_conversation(channel.clone(), cx);
                list.set_last_read(Some(Ts::from("1700000100.000100")), cx);

                // 1. One-row first paint (a single read row, or own message) has `first_unread_ix == None`.
                //    `scroll_to_unread_once` MUST NOT disarm while the channel still has unreads.
                list.set_history(
                    channel.clone(),
                    vec![Message {
                        ts: Ts::from("1700000100.000100"),
                        user: Some(other_user.clone()),
                        text: "last read row".into(),
                        ..Default::default()
                    }],
                    cx,
                );
                assert_eq!(list.data.read(cx).first_unread_ix, None);
                assert!(
                    !list.scroll_to_unread_once(cx),
                    "one-row read paint has no unread row yet"
                );
                assert!(
                    list.pending_initial_unread_jump,
                    "one-row first paint on an unread channel must NOT disarm pending_initial_unread_jump"
                );

                // 2. Full page arrives with unread messages from another user starting at index 2
                //    (index 1 is own message so first unread is index 2).
                let full_page = vec![
                    Message {
                        ts: Ts::from("1700000100.000100"),
                        user: Some(other_user.clone()),
                        text: "last read row".into(),
                        ..Default::default()
                    },
                    Message {
                        ts: Ts::from("1700000110.000100"),
                        user: Some(self_user.clone()),
                        text: "own message".into(),
                        ..Default::default()
                    },
                    Message {
                        ts: Ts::from("1700000120.000100"),
                        user: Some(other_user.clone()),
                        text: "first unread".into(),
                        ..Default::default()
                    },
                    Message {
                        ts: Ts::from("1700000160.000100"),
                        user: Some(other_user.clone()),
                        text: "latest unread".into(),
                        ..Default::default()
                    },
                ];
                list.set_history(channel.clone(), full_page, cx);
                assert_eq!(list.data.read(cx).first_unread_ix, Some(2));
                assert!(
                    list.scroll_to_unread_once(cx),
                    "once the unread page arrives, scroll_to_unread_once must land on first_unread_ix"
                );
                assert_eq!(
                    list.scroller.read(cx).logical_scroll_top().item_ix,
                    2,
                    "view must land on the first unread row"
                );
                assert!(
                    !list.pending_initial_unread_jump,
                    "landing on first_unread_ix must disarm pending_initial_unread_jump"
                );

                // 3. If the reader scrolled away after a one-row paint before the page arrives,
                //    disarm without yanking them.
                list.set_conversation(channel.clone(), cx);
                list.set_last_read(Some(Ts::from("1700000100.000100")), cx);
                list.set_history(
                    channel.clone(),
                    vec![Message {
                        ts: Ts::from("1700000100.000100"),
                        user: Some(other_user.clone()),
                        text: "last read row".into(),
                        ..Default::default()
                    }],
                    cx,
                );
                list.scroller
                    .update(cx, |scroller, cx| scroller.scroll_to_item(0, cx));
                assert!(!list.scroller.read(cx).is_following_tail());
                list.set_history(
                    channel.clone(),
                    vec![
                        Message {
                            ts: Ts::from("1700000100.000100"),
                            user: Some(other_user.clone()),
                            text: "last read row".into(),
                            ..Default::default()
                        },
                        Message {
                            ts: Ts::from("1700000120.000100"),
                            user: Some(other_user),
                            text: "first unread".into(),
                            ..Default::default()
                        },
                    ],
                    cx,
                );
                assert!(
                    !list.scroll_to_unread_once(cx),
                    "must not yank a reader who already scrolled away"
                );
                assert!(!list.pending_initial_unread_jump);

                // 4. A live message arriving while the unread page never landed disarms the
                //    pending jump: the reader stays at the live tail instead of jumping later.
                list.set_conversation(channel.clone(), cx);
                list.set_last_read(Some(Ts::from("1700000100.000100")), cx);
                list.set_history(
                    channel.clone(),
                    vec![Message {
                        ts: Ts::from("1700000100.000100"),
                        user: Some(UserId::from("U0CAROL")),
                        text: "last read row".into(),
                        ..Default::default()
                    }],
                    cx,
                );
                assert!(list.pending_initial_unread_jump);
                list.append(
                    channel.clone(),
                    Message {
                        ts: Ts::from("1700000170.000100"),
                        user: Some(UserId::from("U0BOB")),
                        text: "live message".into(),
                        ..Default::default()
                    },
                    cx,
                );
                assert!(
                    !list.pending_initial_unread_jump,
                    "a live append while the unread page is pending must disarm the jump"
                );
                assert!(
                    !list.scroll_to_unread_once(cx),
                    "the late row must not pull the reader away from the live tail"
                );
            });
        });
    });
}

#[gpui::test]
fn middle_insertion_preserves_top_row_and_offset_and_replaces_changed_rows(
    cx: &mut TestAppContext,
) {
    with_transcript("D0ALICE", cx, |harness, cx| {
        let list = cx.update(|_, cx| harness.read(cx).list.clone());
        let channel = ChannelId::from("D0ALICE");
        let t = |i: i64| Ts::from(format!("{}.000100", 1_700_000_000 + i * 10));
        let mk = |i: i64, text: &str| Message {
            ts: t(i),
            user: Some(UserId::from("U0ALICE")),
            text: text.into(),
            ..Default::default()
        };

        // Initial transcript has enough rows to overflow the viewport so the scroller can genuinely
        // hold a scrolled top item + pixel offset: raw rows [10, 20, 30, 50, 60, ..., 440] with gaps
        // between 10..20, 20..30, and 30..50 before our anchor row at t(50).
        let mut initial = vec![
            mk(10, "m10"),
            mk(20, "m20 stale raw"),
            mk(30, "m30"),
            mk(50, "m50 anchor"),
        ];
        initial.extend((6..=45_i64).map(|k| mk(k * 10, &format!("m{}", k * 10))));
        cx.update(|window, cx| {
            list.update(cx, |list, cx| {
                list.set_conversation(channel.clone(), cx);
                list.set_history(channel.clone(), initial, cx);
            });
            let _ = window.draw(cx);
        });

        // Scroll so the top visible row is BELOW (newer than) all insertion points:
        // item_ix = 3 ("m50 anchor") with pixel offset 14px inside that row.
        let target_offset = gpui_kit::gpui::ListOffset {
            item_ix: 3,
            offset_in_item: gpui_kit::gpui::px(14.),
        };
        cx.update(|window, cx| {
            list.update(cx, |list, cx| {
                assert!(list.scroller.update(cx, |scroller, cx| {
                    scroller.scroll_to_offset(target_offset, cx)
                }));
            });
            let _ = window.draw(cx);
        });

        let top_before = cx.update(|_, cx| {
            let list = list.read(cx);
            let off = list.scroller.read(cx).logical_scroll_top();
            let ts = list.data.read(cx).messages[off.item_ix].ts.clone();
            (ts, off.offset_in_item)
        });
        assert_eq!(top_before, (t(50), gpui_kit::gpui::px(14.)));

        // Interleave multiple runs BEFORE index 3 (t(5) at front, t(15) between 10..20,
        // t(25), t(26) between 20..30, t(40) between 30..50) AND deliver an edited copy of t(20).
        cx.update(|window, cx| {
            list.update(cx, |list, cx| {
                list.prepend_history(
                    channel.clone(),
                    vec![
                        mk(5, "m5"),
                        mk(15, "m15"),
                        mk(20, "m20 verified edit"),
                        mk(25, "m25"),
                        mk(26, "m26"),
                        mk(40, "m40"),
                    ],
                    cx,
                );
            });
            let _ = window.draw(cx);
        });

        cx.update(|_, cx| {
            let list = list.read(cx);
            let data = list.data.read(cx);
            let off = list.scroller.read(cx).logical_scroll_top();
            let top_ts = data.messages[off.item_ix].ts.clone();
            assert_eq!(
                top_ts,
                t(50),
                "top row below interleaved middle insertions must stay on the same message (t(50))"
            );
            assert_eq!(
                off.offset_in_item,
                gpui_kit::gpui::px(14.),
                "pixel offset inside the top row must stay identical after middle insertions"
            );
            assert_eq!(
                off.item_ix, 8,
                "5 rows inserted above index 3 must shift top item_ix cleanly from 3 to 8"
            );
            // NIT #2: verified copy replaced stale raw row t(20).
            let row20 = data
                .messages
                .iter()
                .find(|m| m.ts == t(20))
                .expect("t(20) present");
            assert_eq!(
                row20.text, "m20 verified edit",
                "merge_older must replace shown row when verified copy differs"
            );
        });

        // Also verify in-place replacement alone (0 new rows added) still updates data.messages.
        cx.update(|_, cx| {
            list.update(cx, |list, cx| {
                let mut deleted_copy = mk(20, "m20 deleted ghost");
                deleted_copy.extra.insert(
                    crate::bridge::DELETED_EXTRA_KEY.to_owned(),
                    serde_json::Value::Bool(true),
                );
                list.prepend_history(channel.clone(), vec![deleted_copy], cx);
            });
        });
        cx.update(|_, cx| {
            let list = list.read(cx);
            let row20 = list
                .data
                .read(cx)
                .messages
                .iter()
                .find(|m| m.ts == t(20))
                .expect("t(20) present");
            assert_eq!(row20.text, "m20 deleted ghost");
            assert!(is_deleted_ghost(row20));
        });
    });
}

#[gpui::test]
fn set_history_deletion_splices_preserving_scroll_and_active_edit(cx: &mut TestAppContext) {
    with_transcript("D0ALICE", cx, |harness, cx| {
        let list = cx.update(|_, cx| harness.read(cx).list.clone());
        let channel = ChannelId::from("D0ALICE");
        let me = cx.update(|_, cx| list.read(cx).fixtures.self_user.clone());
        let t = |i: i64| Ts::from(format!("{}.000100", 1_700_000_000 + i * 10));
        let mk = |i: i64, text: &str| Message {
            ts: t(i),
            user: Some(me.clone()),
            text: text.into(),
            ..Default::default()
        };

        let initial: Vec<Message> = (0..80_i64)
            .map(|i| mk(i, &format!("delete-test row {i}")))
            .collect();
        cx.update(|window, cx| {
            list.update(cx, |list, cx| {
                list.set_conversation(channel.clone(), cx);
                list.set_history_with_floor(channel.clone(), initial.clone(), None, cx);
            });
            let _ = window.draw(cx);
            let _ = window.draw(cx);
        });

        // Start an active inline edit on t(14), then anchor the viewport at t(12) + 11px.
        let anchor_offset = gpui_kit::gpui::ListOffset {
            item_ix: 12,
            offset_in_item: gpui_kit::gpui::px(11.),
        };
        cx.update(|window, cx| {
            list.update(cx, |list, cx| {
                list.run_action(&t(14), MessageAction::Edit, window, cx);
                assert!(list.scroller.update(cx, |scroller, cx| {
                    scroller.scroll_to_offset(anchor_offset, cx)
                }));
            });
            let _ = window.draw(cx);
        });
        cx.update(|_, cx| {
            let list = list.read(cx);
            assert_eq!(list.data.read(cx).editing, Some(t(14)));
            let off = list.scroller.read(cx).logical_scroll_top();
            assert_eq!(off, anchor_offset);
            assert_eq!(list.data.read(cx).messages[off.item_ix].ts, t(12));
        });

        // Delete t(5) (above the scroll anchor) via `set_history_with_floor`: must splice without
        // resetting scroll position or dropping the active inline edit on t(14).
        let without_t5: Vec<Message> = initial.iter().filter(|m| m.ts != t(5)).cloned().collect();
        cx.update(|window, cx| {
            list.update(cx, |list, cx| {
                list.set_history_with_floor(channel.clone(), without_t5.clone(), None, cx);
            });
            let _ = window.draw(cx);
        });
        cx.update(|_, cx| {
            let list = list.read(cx);
            let data = list.data.read(cx);
            assert_eq!(data.messages.len(), 79);
            assert!(data.messages.iter().all(|m| m.ts != t(5)));
            assert_eq!(
                data.editing,
                Some(t(14)),
                "deleting an unrelated message must not drop an active inline edit"
            );
            assert!(
                !list.scroller.read(cx).is_following_tail(),
                "deleting a message must not reset the scroller back to the tail"
            );
            let off = list.scroller.read(cx).logical_scroll_top();
            assert_eq!(
                off.item_ix, 11,
                "deleting one row above item 12 must shift top item_ix to 11"
            );
            assert_eq!(
                data.messages[off.item_ix].ts,
                t(12),
                "top visible row must stay anchored on t(12)"
            );
            assert_eq!(
                off.offset_in_item,
                gpui_kit::gpui::px(11.),
                "pixel offset inside the anchor row must survive deletion splicing"
            );
        });

        // Deleting the edited message itself (t(14)) clears `editing` while still keeping scroll on t(12).
        let without_t5_t14: Vec<Message> =
            without_t5.into_iter().filter(|m| m.ts != t(14)).collect();
        cx.update(|window, cx| {
            list.update(cx, |list, cx| {
                list.set_history_with_floor(channel.clone(), without_t5_t14, None, cx);
            });
            let _ = window.draw(cx);
        });
        cx.update(|_, cx| {
            let list = list.read(cx);
            let data = list.data.read(cx);
            assert_eq!(
                data.editing, None,
                "deleting the actively edited message must clear editing state"
            );
            let off = list.scroller.read(cx).logical_scroll_top();
            assert_eq!(data.messages[off.item_ix].ts, t(12));
            assert_eq!(off.offset_in_item, gpui_kit::gpui::px(11.));
        });
    });
}

#[gpui::test]
fn set_history_edit_with_tail_append_remeasures_edited_row_and_preserves_scroll(
    cx: &mut TestAppContext,
) {
    with_transcript("D0ALICE", cx, |harness, cx| {
        let list = cx.update(|_, cx| harness.read(cx).list.clone());
        let channel = ChannelId::from("D0ALICE");
        let t = |i: i64| Ts::from(format!("{}.000100", 1_700_000_000 + i * 10));
        let mk = |i: i64, text: &str| Message {
            ts: t(i),
            user: Some(UserId::from("U0ALICE")),
            text: text.into(),
            ..Default::default()
        };

        let initial: Vec<Message> = (0..50_i64)
            .map(|i| mk(i, &format!("edit-append row {i}")))
            .collect();
        cx.update(|window, cx| {
            list.update(cx, |list, cx| {
                list.set_conversation(channel.clone(), cx);
                list.set_history_with_floor(channel.clone(), initial.clone(), None, cx);
            });
            let _ = window.draw(cx);
            let _ = window.draw(cx);
        });

        let anchor_offset = gpui_kit::gpui::ListOffset {
            item_ix: 10,
            offset_in_item: gpui_kit::gpui::px(8.),
        };
        cx.update(|window, cx| {
            list.update(cx, |list, cx| {
                assert!(list.scroller.update(cx, |scroller, cx| {
                    scroller.scroll_to_offset(anchor_offset, cx)
                }));
            });
            let _ = window.draw(cx);
            PAINTED.with(|p| p.borrow_mut().clear());
            let _ = window.draw(cx);
        });

        let y = |text: &str, cx: &mut VisualTestContext| {
            cx.update(|window, cx| painted_position(text, 0, window, cx).y)
        };
        let gap_before = y("edit-append row 12", cx) - y("edit-append row 11", cx);

        // Edit row 11 into a tall multi-paragraph message AND append row 50 in the same update.
        let mut updated = initial;
        updated[11] = mk(
            11,
            "edit-append row 11 p1\n\nedit-append row 11 p2\n\nedit-append row 11 p3\n\nedit-append row 11 p4",
        );
        updated.push(mk(50, "edit-append row 50 new tail"));

        cx.update(|window, cx| {
            list.update(cx, |list, cx| {
                list.set_history_with_floor(channel.clone(), updated, None, cx);
            });
            let _ = window.draw(cx);
            PAINTED.with(|p| p.borrow_mut().clear());
            let _ = window.draw(cx);
        });

        let gap_after = y("edit-append row 12", cx) - y("edit-append row 11 p1", cx);
        assert!(
            gap_after > gap_before + gpui_kit::gpui::px(40.),
            "edited earlier row must be remeasured even when a tail message is appended in the same call (before={gap_before:?}, after={gap_after:?})"
        );
        cx.update(|_, cx| {
            let list = list.read(cx);
            let data = list.data.read(cx);
            assert_eq!(data.messages.len(), 51);
            assert_eq!(
                data.messages.last().map(|m| &m.ts),
                Some(&t(50)),
                "new tail message must be appended"
            );
            assert!(!list.scroller.read(cx).is_following_tail());
            let off = list.scroller.read(cx).logical_scroll_top();
            assert_eq!(
                off, anchor_offset,
                "scroll position must stay on t(10) + 8px"
            );
            assert_eq!(data.messages[off.item_ix].ts, t(10));
        });
    });
}

#[test]
fn diff_sorted_history_remeasures_across_hidden_ghosts_reply_flips_and_membership_heads() {
    let t = |i: i64| Ts::from(format!("{}.000100", 1_700_000_000 + i * 10));
    let plain = |i: i64, user: &str| {
        Rc::new(Message {
            ts: t(i),
            user: Some(UserId::from(user)),
            text: format!("msg {i}"),
            ..Default::default()
        })
    };
    let ghost = |i: i64, reply_count: Option<u32>| {
        let mut msg = Message {
            ts: t(i),
            user: Some(UserId::from("U0ALICE")),
            text: format!("deleted {i}"),
            reply_count,
            ..Default::default()
        };
        msg.extra.insert(
            crate::bridge::DELETED_EXTRA_KEY.to_owned(),
            serde_json::Value::Bool(true),
        );
        Rc::new(msg)
    };
    let join = |i: i64, user: &str| {
        Rc::new(Message {
            ts: t(i),
            user: Some(UserId::from(user)),
            subtype: Some(MessageSubtype::ChannelJoin),
            ..Default::default()
        })
    };

    // 1. Removing a message immediately before a hidden deleted ghost must keep `prev_was_splice`
    //    armed across the hidden ghost so the next *visible* row is remeasured.
    let prev = vec![plain(0, "U0ALICE"), ghost(1, None), plain(2, "U0ALICE")];
    let next = vec![ghost(1, None), plain(2, "U0ALICE")];
    let diff = diff_sorted_history(&prev, &next, false);
    assert!(
        diff.remeasure.contains(&1),
        "visible row after hidden deleted ghost must be remeasured when preceding row is spliced: {:?}",
        diff.remeasure
    );

    // 2. A deleted ghost flipping `reply_count` 0 <-> >0 toggles visibility (hidden <-> visible)
    //    and must arm remeasurement for the next visible row too.
    let prev_flip = vec![plain(0, "U0ALICE"), ghost(1, Some(0)), plain(2, "U0ALICE")];
    let next_flip = vec![plain(0, "U0ALICE"), ghost(1, Some(2)), plain(2, "U0ALICE")];
    let diff_flip = diff_sorted_history(&prev_flip, &next_flip, false);
    assert!(
        diff_flip.remeasure.contains(&1) && diff_flip.remeasure.contains(&2),
        "ghost reply_count 0 -> >0 flip must remeasure both the ghost and the next visible row: {:?}",
        diff_flip.remeasure
    );

    // 3. Splicing (inserting or removing) a later join after an adjacent membership run must
    //    remeasure the head of that membership run so its `"and N others joined"` label updates.
    let prev_join = vec![join(0, "U0ALICE"), join(1, "U0BOB"), plain(3, "U0ALICE")];
    let next_join_mid = vec![
        join(0, "U0ALICE"),
        join(1, "U0BOB"),
        join(2, "U0CAROL"),
        plain(3, "U0ALICE"),
    ];
    let diff_join_mid = diff_sorted_history(&prev_join, &next_join_mid, false);
    assert!(
        diff_join_mid.remeasure.contains(&0),
        "inserting a join into a membership run must remeasure the run head (index 0): {:?}",
        diff_join_mid.remeasure
    );

    // Tail append of a join also remeasures the head of the preceding membership run.
    let prev_tail = vec![join(0, "U0ALICE"), join(1, "U0BOB")];
    let next_tail = vec![join(0, "U0ALICE"), join(1, "U0BOB"), join(2, "U0CAROL")];
    let diff_tail = diff_sorted_history(&prev_tail, &next_tail, false);
    assert!(
        diff_tail.remeasure.contains(&0),
        "appending a join at tail must remeasure the membership run head (index 0): {:?}",
        diff_tail.remeasure
    );

    // Removing a join from the membership run also remeasures the run head.
    let diff_rm = diff_sorted_history(&next_tail, &prev_tail, false);
    assert!(
        diff_rm.remeasure.contains(&0),
        "removing a join from a membership run must remeasure the run head (index 0): {:?}",
        diff_rm.remeasure
    );

    // 4. Splice before a folded membership line keeps `prev_was_splice` armed across the folded
    //    line so the next visible row after the folded line is remeasured.
    let prev_folded = vec![
        join(0, "U0ALICE"),
        plain(1, "U0BOB"),
        join(2, "U0CAROL"),
        plain(3, "U0ALICE"),
    ];
    let next_folded = vec![join(0, "U0ALICE"), join(2, "U0CAROL"), plain(3, "U0ALICE")];
    let diff_folded = diff_sorted_history(&prev_folded, &next_folded, false);
    assert!(
        diff_folded.remeasure.contains(&0)
            && diff_folded.remeasure.contains(&1)
            && diff_folded.remeasure.contains(&2),
        "removing separator between joins must remeasure run head, newly folded join, and next visible row: {:?}",
        diff_folded.remeasure
    );
}
