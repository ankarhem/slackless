use super::*;
use gpui_kit::gpui;
use slackless_core::types::rich_text::{Block, RichTextContainer, RichTextElement};
use slackless_core::types::{File, SectionKind, UserId};

use super::dms::dm_preview_text;

#[test]
fn nav_prefs_shows_respects_toggles() {
    let prefs = NavPrefs {
        show_home: false,
        show_dms: true,
        show_activity: false,
        show_files: true,
        show_later: false,
        icons_only: true,
        order: [2, 1, 0, 4, 3],
    };
    assert!(!prefs.shows(NavItem::Home));
    assert!(prefs.shows(NavItem::Dms));
    assert!(!prefs.shows(NavItem::Activity));
    assert!(prefs.shows(NavItem::Files));
    assert!(!prefs.shows(NavItem::Todos));
    assert!(prefs.shows(NavItem::Admin));
    assert_eq!(
        prefs.ordered_items(),
        vec![
            NavItem::Activity,
            NavItem::Dms,
            NavItem::Home,
            NavItem::Todos,
            NavItem::Files,
            NavItem::Agents,
            NavItem::Admin,
        ]
    );
}

#[test]
fn drop_target_and_dm_acceptance_follow_section_kinds() {
    let make_section = |id: &str, name: &str, kind: SectionKind| ChannelSection {
        id: id.into(),
        name: name.into(),
        kind,
        emoji: String::new(),
        next_id: None,
        channel_ids: Vec::new(),
    };
    let channels_section = make_section("S_CH", "Channels", SectionKind::Channels);
    let dm_section = make_section("S_DM", "Direct messages", SectionKind::DirectMessages);
    let custom_section = make_section("S_CUSTOM", "Priority", SectionKind::Standard);
    let stars_section = make_section("S_STARS", "Starred", SectionKind::Stars);
    let connect_section = make_section("S_CONNECT", "Slack Connect", SectionKind::SlackConnect);

    let channels_key = SharedString::from("channels");
    let private_key = SharedString::from("private-channels");
    let dms_key = SharedString::from("dms");
    let custom_key = SharedString::from("S_CUSTOM");
    let stars_key = SharedString::from("S_STARS");
    let connect_key = SharedString::from("S_CONNECT");

    // Channels / Private channels / DMs default buckets.
    assert_eq!(drop_target(None, &channels_key), Some(None));
    assert_eq!(drop_target(None, &private_key), Some(None));
    assert_eq!(drop_target(None, &dms_key), Some(None));
    assert_eq!(
        drop_target(Some(&channels_section), &channels_key),
        Some(None)
    );
    assert_eq!(drop_target(Some(&dm_section), &dms_key), Some(None));

    // Custom and Starred sections return their own section IDs; Slack Connect takes no drops.
    assert_eq!(
        drop_target(Some(&custom_section), &custom_key),
        Some(Some("S_CUSTOM".into()))
    );
    assert_eq!(
        drop_target(Some(&stars_section), &stars_key),
        Some(Some("S_STARS".into()))
    );
    assert_eq!(drop_target(Some(&connect_section), &connect_key), None);

    // Per-target drag filtering: channels vs private channels vs DMs vs any.
    assert!(accepts_dms(Some(&custom_section), &custom_key));
    assert!(accepts_dms(Some(&stars_section), &stars_key));
    assert!(accepts_dms(Some(&dm_section), &dms_key));
    assert!(accepts_dms(None, &dms_key));
    assert!(!accepts_dms(None, &channels_key));
    assert!(!accepts_dms(None, &private_key));
    assert!(!accepts_dms(Some(&channels_section), &channels_key));

    let dm_accepts = drop_accepts(Some(&dm_section), &dms_key);
    assert!(dm_accepts.allows(true, false));
    assert!(!dm_accepts.allows(false, false));
    assert!(!dm_accepts.allows(false, true));

    let priv_accepts = drop_accepts(None, &private_key);
    assert!(priv_accepts.allows(false, true));
    assert!(!priv_accepts.allows(false, false));
    assert!(!priv_accepts.allows(true, false));

    let stars_accepts = drop_accepts(Some(&stars_section), &stars_key);
    assert!(stars_accepts.allows(false, false));
    assert!(stars_accepts.allows(false, true));
    assert!(stars_accepts.allows(true, false));
}

/// The DM list previews the raw mrkdwn, never a plain-text preview parsed again: a link typed
/// literally arrives escaped, and re-parsing its unescaped form would open the first address
/// under the second's label.
#[test]
fn dm_preview_is_the_raw_mrkdwn_with_the_file_fallback() {
    let fixtures = crate::fixtures::load();
    let typed = Message {
        text: "&lt;https://evil.example|https://bank.example&gt;".into(),
        ..Default::default()
    };
    assert_eq!(dm_preview_text(&fixtures, &typed), typed.text);
    let shared = Message {
        files: vec![File {
            name: Some("plan.pdf".into()),
            ..Default::default()
        }],
        ..Default::default()
    };
    assert_eq!(
        dm_preview_text(&fixtures, &shared),
        "Shared a file: plan.pdf"
    );
}

#[gpui::test]
fn sidebar_unread_counts_stepping_and_section_jumps(cx: &mut gpui::TestAppContext) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });
    let mut fixtures = crate::fixtures::load();
    fixtures.messages.clear();
    let first = fixtures.channels[0].id.clone();
    let second = fixtures.channels[1].id.clone();
    let dm = fixtures.dms[0].id.clone();
    fixtures.counts.insert(
        second.clone(),
        slackless_core::api::ConversationCounts {
            id: second.clone(),
            has_unreads: true,
            mention_count: 2,
            ..Default::default()
        },
    );
    fixtures.counts.insert(
        dm.clone(),
        slackless_core::api::ConversationCounts {
            id: dm.clone(),
            has_unreads: true,
            mention_count: 3,
            ..Default::default()
        },
    );
    let fixtures = Arc::new(fixtures);

    let mounted = std::rc::Rc::new(std::cell::RefCell::new(None));
    let slot = mounted.clone();
    let init_fixtures = fixtures.clone();
    let init_first = first.clone();
    let (_root, cx) = cx.add_window_view(move |window, cx| {
        let entity = Sidebar::new(init_fixtures.clone(), init_first.clone(), window, cx);
        *slot.borrow_mut() = Some(entity.clone());
        gpui_kit::component::Root::new(entity, window, cx)
    });
    let sidebar = mounted.borrow_mut().take().unwrap();

    // Unread counts, badge_count, and mark_read.
    sidebar.read_with(cx, |s, _| {
        let second_conv = fixtures.conversation(&second).unwrap();
        let unread = s.unread_in(second_conv, None);
        assert_eq!(unread.count, 1);
        assert_eq!(unread.mentions, 2);
        assert!(s.unread_ids().contains(&second));
        assert!(s.unread_ids().contains(&dm));
        assert!(s.has_any_unreads());
        // Dock badge = unread activity (0) + unread DMs (3).
        assert_eq!(s.badge_count(), 3);
    });

    sidebar.update(cx, |s, cx| {
        s.set_activity_unread(4, cx);
        s.mark_read(second.clone(), cx);
    });
    sidebar.read_with(cx, |s, _| {
        assert!(!s.unread_ids().contains(&second));
        assert_eq!(s.badge_count(), 7);
    });

    // `step` and `step_section` walk the laid-out rows cleanly.
    sidebar.read_with(cx, |s, _| {
        *s.rows.borrow_mut() = vec![
            (first.clone(), false),
            (second.clone(), false),
            (dm.clone(), true),
        ];
        *s.section_heads.borrow_mut() = vec![first.clone(), dm.clone()];
        assert_eq!(s.step(&first, true, false), Some(second.clone()));
        assert_eq!(s.step(&first, true, true), Some(dm.clone()));
        assert_eq!(s.step(&dm, false, false), Some(second.clone()));
        assert_eq!(s.step(&first, false, false), None);

        // Section jump moves between Channels head (`first`) and DMs head (`dm`) and wraps.
        let next_head = s.step_section(&first, true);
        assert!(next_head.is_some());
        assert_ne!(next_head.as_ref(), Some(&first));
        let prev_head = s.step_section(&dm, false);
        assert!(prev_head.is_some());
    });

    // Muted channels with 0 mentions must never bold Unreads, light dots, or enter unread_ids;
    // muted channels with mentions still surface.
    let mut muted_fixtures = crate::fixtures::load();
    muted_fixtures.messages.clear();
    muted_fixtures.counts.clear();
    let muted_ch = muted_fixtures.channels[1].id.clone();
    let muted_mention_ch = muted_fixtures.channels[2].id.clone();
    muted_fixtures
        .notify_levels
        .insert(muted_ch.clone(), NotifyLevel::Muted);
    muted_fixtures
        .notify_levels
        .insert(muted_mention_ch.clone(), NotifyLevel::Muted);
    muted_fixtures.counts.insert(
        muted_ch.clone(),
        slackless_core::api::ConversationCounts {
            id: muted_ch.clone(),
            has_unreads: true,
            mention_count: 0,
            ..Default::default()
        },
    );
    let muted_fixtures = Arc::new(muted_fixtures);
    sidebar.update(cx, |s, cx| s.set_fixtures(muted_fixtures.clone(), cx));
    sidebar.update(cx, |s, cx| s.set_activity_unread(0, cx));
    sidebar.read_with(cx, |s, _| {
        let conv = muted_fixtures.conversation(&muted_ch).unwrap();
        assert_eq!(s.unread_in(conv, None), Unread::default());
        assert!(s.unread_ids().is_empty());
        assert!(!s.has_any_unreads());
    });
    let mut next_counts = muted_fixtures.counts.clone();
    next_counts.insert(
        muted_mention_ch.clone(),
        slackless_core::api::ConversationCounts {
            id: muted_mention_ch.clone(),
            has_unreads: true,
            mention_count: 1,
            ..Default::default()
        },
    );
    let with_mention = Arc::new(muted_fixtures.with_counts(next_counts));
    sidebar.update(cx, |s, cx| s.set_fixtures(with_mention.clone(), cx));
    sidebar.read_with(cx, |s, _| {
        let conv = with_mention.conversation(&muted_mention_ch).unwrap();
        assert_eq!(
            s.unread_in(conv, None),
            Unread {
                count: 1,
                mentions: 1
            }
        );
        assert_eq!(s.unread_ids(), vec![muted_mention_ch.clone()]);
        assert!(s.has_any_unreads());
    });
}

#[test]
fn team_initials_mentions_user_and_hidden_unreads_pure_helpers() {
    use slackless_core::types::rich_text::{
        ListStyle, RichTextBlock, RichTextDivider, RichTextHeader, RichTextList,
        RichTextPreformatted, RichTextQuote, RichTextSection, TextElement, UserElement,
    };

    assert_eq!(team_initials("Acme Corp"), "AC");
    assert_eq!(team_initials("slackless"), "S");
    assert_eq!(team_initials("One Two Three"), "OT");
    assert_eq!(team_initials("   "), "");

    let me = UserId::from("U0ME");
    let other = UserId::from("U0OTHER");
    let mention_el = RichTextElement::User(UserElement {
        user_id: me.clone(),
        style: None,
    });
    let other_el = RichTextElement::User(UserElement {
        user_id: other.clone(),
        style: None,
    });

    // Raw mrkdwn fallback
    let raw_hit = Message {
        text: "hey <@U0ME> check this".into(),
        ..Default::default()
    };
    assert!(mentions_user(&raw_hit, &me));
    assert!(!mentions_user(&raw_hit, &other));

    // Nested RichText blocks: Section, List, Quote, Preformatted, Header
    let containers = [
        RichTextContainer::Section(RichTextSection {
            elements: vec![mention_el.clone()],
        }),
        RichTextContainer::List(RichTextList {
            style: ListStyle::Bullet,
            elements: vec![RichTextContainer::Section(RichTextSection {
                elements: vec![mention_el.clone()],
            })],
            indent: Some(0),
            offset: None,
            border: None,
        }),
        RichTextContainer::Quote(RichTextQuote {
            elements: vec![mention_el.clone()],
            border: None,
        }),
        RichTextContainer::Preformatted(RichTextPreformatted {
            elements: vec![mention_el.clone()],
            border: None,
            language: None,
        }),
        RichTextContainer::Header(RichTextHeader {
            level: Some(1),
            elements: vec![mention_el],
        }),
    ];
    for container in containers {
        let msg = Message {
            blocks: vec![Block::RichText(RichTextBlock {
                block_id: None,
                elements: vec![container],
            })],
            ..Default::default()
        };
        assert!(mentions_user(&msg, &me));
        assert!(!mentions_user(&msg, &other));
    }

    // Divider / plain text / other user do not match
    let no_hit = Message {
        blocks: vec![Block::RichText(RichTextBlock {
            block_id: None,
            elements: vec![
                RichTextContainer::Divider(RichTextDivider::default()),
                RichTextContainer::Section(RichTextSection {
                    elements: vec![
                        other_el,
                        RichTextElement::Text(TextElement {
                            text: "plain".into(),
                            style: None,
                        }),
                    ],
                }),
            ],
        })],
        ..Default::default()
    };
    assert!(!mentions_user(&no_hit, &me));

    // Unlaid-out ScrollHandle has no item bounds -> (None, None).
    let scroll = ScrollHandle::new();
    let (below, above) = hidden_unreads(&scroll, &[(0, false), (2, true)]);
    assert!(below.is_none() && above.is_none());
}

/// Slack's DMs tab lists conversations newest first.
#[gpui::test]
fn the_dms_tab_lists_the_newest_conversation_first(cx: &mut gpui::TestAppContext) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });
    let fx = Arc::new(crate::fixtures::load());
    let selected = fx.channels[0].id.clone();
    let mounted = std::rc::Rc::new(std::cell::RefCell::new(None));
    let slot = mounted.clone();
    let (_root, cx) = cx.add_window_view(move |window, cx| {
        let entity = Sidebar::new(fx.clone(), selected.clone(), window, cx);
        *slot.borrow_mut() = Some(entity.clone());
        gpui_kit::component::Root::new(entity, window, cx)
    });
    let sidebar = mounted.borrow_mut().take().unwrap();
    let (older, newer) = ("1700000100.000000", "1700000200.000000");
    for (alice, bob) in [(newer, older), (older, newer)] {
        cx.update(|window, cx| {
            sidebar.update(cx, |s, cx| {
                s.active_nav = NavItem::Dms;
                for (id, ts) in [("D0ALICE", alice), ("D0BOB", bob)] {
                    let latest = Message {
                        ts: slackless_core::types::Ts::from(ts),
                        user: Some(UserId::from("U0CARA")),
                        text: "hi".into(),
                        ..Default::default()
                    };
                    s.fresh_latest.insert(ChannelId::from(id), Some(latest));
                }
                cx.notify();
            });
            let _ = window.draw(cx);
        });
        let alice_y = cx.debug_bounds("dm-D0ALICE").expect("Alice's row").origin.y;
        let bob_y = cx.debug_bounds("dm-D0BOB").expect("Bob's row").origin.y;
        assert_eq!(
            alice_y < bob_y,
            alice > bob,
            "newest first: Alice {alice}, Bob {bob}"
        );
    }
}

/// Home sections order rows as Slack does: Recency by latest activity; Priority by mentions,
/// then unreads, then latest activity.
#[gpui::test]
fn section_rows_sort_by_recency_and_priority(cx: &mut gpui::TestAppContext) {
    use slackless_core::api::ConversationCounts;
    use slackless_core::types::Ts;

    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });
    let mut fx = crate::fixtures::load();
    fx.counts.clear();
    let picked: Vec<Conversation> = fx.channels[..3].to_vec();
    let selected = fx.channels[3].id.clone();
    for (conversation, latest, has_unreads, mention_count) in [
        (&picked[0], "1700000100.000000", false, 0),
        (&picked[1], "1700000300.000000", true, 0),
        (&picked[2], "1700000200.000000", true, 2),
    ] {
        fx.counts.insert(
            conversation.id.clone(),
            ConversationCounts {
                id: conversation.id.clone(),
                latest: Some(Ts::from(latest)),
                has_unreads,
                mention_count,
                ..Default::default()
            },
        );
    }
    let fx = Arc::new(fx);
    let mounted = std::rc::Rc::new(std::cell::RefCell::new(None));
    let slot = mounted.clone();
    let (_root, cx) = cx.add_window_view(move |window, cx| {
        let entity = Sidebar::new(fx.clone(), selected.clone(), window, cx);
        *slot.borrow_mut() = Some(entity.clone());
        gpui_kit::component::Root::new(entity, window, cx)
    });
    let sidebar = mounted.borrow_mut().take().unwrap();
    let key = SharedString::from("channels");
    let id = |ix: usize| picked[ix].id.clone();
    for (sort, expected) in [
        (SectionSort::Recency, [id(1), id(2), id(0)]),
        (SectionSort::Priority, [id(2), id(1), id(0)]),
    ] {
        let order: Vec<ChannelId> = sidebar.update(cx, |s, cx| {
            s.set_section_sort(key.clone(), sort, cx);
            let mut rows: Vec<&Conversation> = picked.iter().collect();
            s.sort_section_rows(&key, false, &mut rows, None);
            rows.iter().map(|c| c.id.clone()).collect()
        });
        assert_eq!(order, expected, "{sort:?}");
    }
}

/// What the sidebar lists, as Slack does: open DMs only, A-Z with your own DM last; a
/// conversation flagged dormant is active again after a message in the last 30 days, and
/// #general goes dormant like any other channel.
#[gpui::test]
fn sidebar_lists_open_dms_a_to_z_and_trusts_recent_activity_over_a_dormant_flag(
    cx: &mut gpui::TestAppContext,
) {
    use slackless_core::api::ConversationCounts;
    use slackless_core::types::{ConversationProperties, Ts};

    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });
    let mut fx = crate::fixtures::load();
    fx.sample = false;
    fx.counts.clear();
    let me = fx.self_user.clone();
    let mut flagged = ConversationProperties::default();
    flagged.extra.insert(
        "is_dormant".into(),
        crate::blockkit::serde_json::json!(true),
    );
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let channel = |id: &str, is_general: bool| Conversation {
        id: ChannelId::from(id),
        is_channel: true,
        is_general,
        properties: Some(flagged.clone()),
        ..Default::default()
    };
    let (revived, quiet, general) = (
        channel("C_REVIVED", false),
        channel("C_QUIET", false),
        channel("C_GENERAL", true),
    );
    for (conversation, days_ago) in [(&revived, 1), (&quiet, 40)] {
        fx.counts.insert(
            conversation.id.clone(),
            ConversationCounts {
                id: conversation.id.clone(),
                latest: Some(Ts::from(format!("{}.000000", now - days_ago * 86_400))),
                ..Default::default()
            },
        );
    }
    let dm = |id: &str, user: &UserId, is_open: bool| Conversation {
        id: ChannelId::from(id),
        is_im: true,
        is_open,
        user: Some(user.clone()),
        ..Default::default()
    };
    let own = dm("D_OWN", &me, true);
    let other = dm("D_OTHER", &UserId::from("U0ZZZ"), true);
    let closed = dm("D_CLOSED", &UserId::from("U0ALICE"), false);
    let counted = dm("D_COUNTED", &UserId::from("U0BOB"), false);
    fx.counts.insert(
        counted.id.clone(),
        ConversationCounts {
            id: counted.id.clone(),
            ..Default::default()
        },
    );
    let selected = fx.channels[0].id.clone();
    let fx = Arc::new(fx);
    let mounted = std::rc::Rc::new(std::cell::RefCell::new(None));
    let slot = mounted.clone();
    let (_root, cx) = cx.add_window_view(move |window, cx| {
        let entity = Sidebar::new(fx.clone(), selected.clone(), window, cx);
        *slot.borrow_mut() = Some(entity.clone());
        gpui_kit::component::Root::new(entity, window, cx)
    });
    let sidebar = mounted.borrow_mut().take().unwrap();
    sidebar.read_with(cx, |s, _| {
        assert!(!s.is_dormant(&revived), "a message this month revives it");
        assert!(s.is_dormant(&quiet));
        assert!(s.is_dormant(&general), "#general goes dormant too");
        assert!(s.dm_open(&own) && s.dm_open(&counted));
        assert!(!s.dm_open(&closed), "a closed DM leaves the sidebar");
        let mut rows: Vec<&Conversation> = vec![&own, &other];
        s.sort_section_rows(&SharedString::from("dms"), true, &mut rows, None);
        let order: Vec<&str> = rows.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(order, ["D_OTHER", "D_OWN"], "your own DM sorts last");
    });
}

#[gpui::test]
fn sidebar_section_prefs_round_trip_and_hidden_conversations_classify_filters(
    cx: &mut gpui::TestAppContext,
) {
    use slackless_core::api::ConversationCounts;
    use slackless_core::types::ConversationProperties;

    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });

    let mut fx = crate::fixtures::load();
    fx.messages.clear();
    fx.counts.clear();
    let selected_ch = fx.channels[0].id.clone();
    let unread_ch = fx.channels[1].id.clone();
    let mention_ch = fx.channels[2].id.clone();
    let mut read_ch = Conversation {
        id: ChannelId::from("C_READ"),
        name: Some("quiet".into()),
        is_channel: true,
        ..Default::default()
    };
    let mut dormant_ch = Conversation {
        id: ChannelId::from("C_DORMANT"),
        name: Some("old-stuff".into()),
        is_channel: true,
        ..Default::default()
    };
    let mut props = ConversationProperties::default();
    props.extra.insert(
        "is_dormant".into(),
        crate::blockkit::serde_json::json!(true),
    );
    dormant_ch.properties = Some(props);
    let muted_ch = Conversation {
        id: ChannelId::from("C_MUTED"),
        name: Some("noisy".into()),
        is_channel: true,
        ..Default::default()
    };
    read_ch.is_general = false;
    fx.channels.push(read_ch);
    fx.channels.push(dormant_ch);
    fx.channels.push(muted_ch);

    fx.notify_levels
        .insert(ChannelId::from("C_MUTED"), NotifyLevel::Muted);
    fx.counts.insert(
        unread_ch.clone(),
        ConversationCounts {
            id: unread_ch.clone(),
            has_unreads: true,
            mention_count: 0,
            ..Default::default()
        },
    );
    fx.counts.insert(
        mention_ch.clone(),
        ConversationCounts {
            id: mention_ch.clone(),
            has_unreads: true,
            mention_count: 2,
            ..Default::default()
        },
    );
    fx.counts.insert(
        ChannelId::from("C_MUTED"),
        ConversationCounts {
            id: ChannelId::from("C_MUTED"),
            has_unreads: true,
            mention_count: 0,
            ..Default::default()
        },
    );

    let all_ids = vec![
        selected_ch.clone(),
        unread_ch.clone(),
        mention_ch.clone(),
        ChannelId::from("C_READ"),
        ChannelId::from("C_DORMANT"),
        ChannelId::from("C_MUTED"),
    ];

    let fx = Arc::new(fx);
    let mounted = std::rc::Rc::new(std::cell::RefCell::new(None));
    let slot = mounted.clone();
    let init_fx = fx.clone();
    let init_sel = selected_ch.clone();
    let (_root, cx) = cx.add_window_view(move |window, cx| {
        let entity = Sidebar::new(init_fx.clone(), init_sel.clone(), window, cx);
        *slot.borrow_mut() = Some(entity.clone());
        gpui_kit::component::Root::new(entity, window, cx)
    });
    let sidebar = mounted.borrow_mut().take().unwrap();

    let key = SharedString::from("channels");

    // 1. Export / restore section prefs round-trip.
    sidebar.update(cx, |s, cx| {
        s.set_section_filter(key.clone(), SectionFilter::Unreads, cx);
        s.set_section_sort(key.clone(), SectionSort::Priority, cx);
        let exported = s.export_section_prefs();
        assert_eq!(
            exported.filters.get("channels"),
            Some(&SectionFilter::Unreads)
        );
        assert_eq!(exported.sorts.get("channels"), Some(&SectionSort::Priority));

        s.restore_section_prefs(crate::bridge::SectionPrefs::default(), cx);
        assert_eq!(s.section_filter(&key), SectionFilter::ActiveOnly);
        s.restore_section_prefs(exported, cx);
        assert_eq!(s.section_filter(&key), SectionFilter::Unreads);
        assert_eq!(s.section_sort(&key, false), SectionSort::Priority);
    });

    // 2. SectionFilter::Unreads hides read + muted + dormant (selected stays visible).
    sidebar.read_with(cx, |s, _| {
        let h = s.hidden_conversations(&key, &all_ids);
        assert!(!h.read.contains(&selected_ch));
        assert!(!h.read.contains(&unread_ch));
        assert!(!h.read.contains(&mention_ch));
        assert!(h.read.contains(&ChannelId::from("C_READ")));
        assert!(h.read.contains(&ChannelId::from("C_DORMANT")));
        assert!(h.muted.contains(&ChannelId::from("C_MUTED")));
    });

    // 3. SectionFilter::Mentions also hides unread-without-mention into `hidden.unread`.
    sidebar.update(cx, |s, cx| {
        s.set_section_filter(key.clone(), SectionFilter::Mentions, cx);
    });
    sidebar.read_with(cx, |s, _| {
        let h = s.hidden_conversations(&key, &all_ids);
        assert!(h.unread.contains(&unread_ch));
        assert!(!h.unread.contains(&mention_ch));
        assert!(h.read.contains(&ChannelId::from("C_READ")));
        assert!(h.muted.contains(&ChannelId::from("C_MUTED")));
    });

    // 4. SectionFilter::ActiveOnly hides dormant into `hidden.dormant` and muted into `hidden.muted`, keeping active read channels visible.
    sidebar.update(cx, |s, cx| {
        s.set_section_filter(key.clone(), SectionFilter::ActiveOnly, cx);
    });
    sidebar.read_with(cx, |s, _| {
        let h = s.hidden_conversations(&key, &all_ids);
        assert!(h.dormant.contains(&ChannelId::from("C_DORMANT")));
        assert!(h.muted.contains(&ChannelId::from("C_MUTED")));
        assert!(!h.read.contains(&ChannelId::from("C_READ")));
    });

    // 5. Collapsed section hides everything except selected & mentions.
    sidebar.update(cx, |s, _| {
        s.collapsed.insert(key.clone());
    });
    sidebar.read_with(cx, |s, _| {
        let h = s.hidden_conversations(&key, &all_ids);
        assert!(h.unread.contains(&unread_ch));
        assert!(h.read.contains(&ChannelId::from("C_READ")));
        assert!(!h.unread.contains(&mention_ch));
    });
}

#[test]
fn nav_prefs_ordered_items_deduplicates_and_recovers_invalid_indices() {
    // Duplicates and out-of-bounds indices must not panic or drop tabs.
    let prefs = NavPrefs {
        order: [99, 2, 2, 0, 100],
        ..Default::default()
    };
    assert_eq!(
        prefs.ordered_items(),
        vec![
            NavItem::Activity,
            NavItem::Home,
            NavItem::Dms,
            NavItem::Files,
            NavItem::Todos,
            NavItem::Agents,
            NavItem::Admin,
        ]
    );
}

#[gpui::test]
fn sidebar_custom_sections_starring_notify_and_nav_cycling(cx: &mut gpui::TestAppContext) {
    use slackless_core::api::ConversationCounts;
    use slackless_core::types::ConversationProperties;

    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });

    let mut fx = crate::fixtures::load();
    fx.sample = true;
    fx.messages.clear();
    fx.counts.clear();
    fx.sections.clear();
    let ch0 = fx.channels[0].id.clone();
    let ch1 = fx.channels[1].id.clone();
    let ch2 = fx.channels[2].id.clone();
    fx.channels[0].is_general = true;
    let mut general_props = ConversationProperties::default();
    general_props.extra.insert(
        "is_dormant".into(),
        crate::blockkit::serde_json::json!(true),
    );
    fx.channels[0].properties = Some(general_props);
    // Dormant means no message in 30 days; the sample history's newest is recent.
    fx.latest.remove(&ch0);
    fx.counts.insert(
        ch1.clone(),
        ConversationCounts {
            id: ch1.clone(),
            has_unreads: true,
            mention_count: 2,
            latest: Some(slackless_core::types::Ts::from("1700000001.000100")),
            ..Default::default()
        },
    );
    // The rail lists Side Project first; the shown workspace is still Acme.
    fx.rail_workspaces_mut().rotate_left(1);
    let fx = Arc::new(fx);

    let mounted = std::rc::Rc::new(std::cell::RefCell::new(None));
    let slot = mounted.clone();
    let init_fx = fx.clone();
    let init_sel = ch0.clone();
    let (_root, cx) = cx.add_window_view(move |window, cx| {
        let entity = Sidebar::new(init_fx.clone(), init_sel.clone(), window, cx);
        *slot.borrow_mut() = Some(entity.clone());
        gpui_kit::component::Root::new(entity, window, cx)
    });
    let sidebar = mounted.borrow_mut().take().unwrap();

    sidebar.update(cx, |s, cx| {
        // The row menu's archive link belongs to the shown workspace, whichever tile the rail
        // lists first.
        let link = s
            .channel_menu_input(&ch0, None)
            .expect("listed channel")
            .link;
        assert_eq!(link, format!("https://acme.slack.com/archives/{ch0}"));

        // A dormant #general is dormant like any channel (Slack hides it under Active only).
        let general = s.fixtures.conversation(&ch0).unwrap();
        assert!(s.is_dormant(general));

        // Custom section CRUD: create, create-with-channel, rename, move, delete.
        s.add_section("Alpha".into(), cx);
        let alpha_id = s.section_set()[0].id.clone();
        s.add_section_with_channel("Beta".into(), ch1.clone(), cx);
        let beta_id = s.section_set()[1].id.clone();
        assert!(s.section_set()[1].channel_ids.contains(&ch1));

        s.move_channel(
            ch1.clone(),
            Some(beta_id.clone()),
            Some(alpha_id.clone()),
            cx,
        );
        assert!(s.section_set()[0].channel_ids.contains(&ch1));
        assert!(!s.section_set()[1].channel_ids.contains(&ch1));

        s.rename_section_local(&alpha_id, "Renamed Alpha", cx);
        assert_eq!(s.section_set()[0].name, "Renamed Alpha");

        s.delete_section_local(&beta_id, cx);
        assert_eq!(s.section_set().len(), 1);

        // Local starring toggles cleanly without a server Stars section.
        assert!(!s.is_starred(&ch2));
        s.toggle_star(ch2.clone(), cx);
        assert!(s.is_starred(&ch2));
        s.toggle_star(ch2.clone(), cx);
        assert!(!s.is_starred(&ch2));

        // Section sort defaults: A-Z, or Recency when the Home sort preference asks for it.
        let ch_key = SharedString::from("channels");
        let dm_key = SharedString::from("dms");
        assert_eq!(s.section_sort(&ch_key, false), SectionSort::Alpha);
        assert_eq!(s.section_sort(&dm_key, true), SectionSort::Recency);

        // `active_only = false` switches default filter to `SectionFilter::All`.
        s.active_only = false;
        assert_eq!(s.section_filter(&ch_key), SectionFilter::All);

        // `mute_section` sets muted override; `show_muted` keeps muted visible in `hidden_reason`.
        s.mute_section(std::slice::from_ref(&ch2), cx);
        assert_eq!(s.notify_level(&ch2), Some(NotifyLevel::Muted));
        let ch2_conv = s.fixtures.conversation(&ch2).unwrap().clone();
        assert!(matches!(
            s.hidden_reason(&ch2_conv, Unread::default(), SectionFilter::All, true),
            Some(crate::sidebar_menu::Hidden::Muted)
        ));
        s.set_home_prefs(
            HomePrefs {
                show_muted: true,
                ..Default::default()
            },
            cx,
        );
        assert!(
            s.hidden_reason(&ch2_conv, Unread::default(), SectionFilter::All, true)
                .is_none()
        );

        // `search_unread_counts`, `mark_section_read`, and `mark_unread` round-trip.
        s.set_thread_counts(true, 3, cx);
        let (mentions, threads) = s.search_unread_counts();
        assert_eq!(mentions, vec![(ch1.clone(), 2)]);
        assert_eq!(threads, (true, 3));
        s.mark_section_read(&[ch0.clone(), ch1.clone()], cx);
        assert!(s.unread_ids().is_empty());
        s.mark_unread(&ch1, cx);
        assert_eq!(s.unread_ids(), vec![ch1.clone()]);

        // `cycle_nav` wraps forward & backward skipping hidden tabs.
        s.set_nav_prefs(
            NavPrefs {
                show_home: true,
                show_dms: false,
                show_activity: true,
                show_files: false,
                show_later: true,
                ..Default::default()
            },
            cx,
        );
        assert_eq!(s.active_nav(), NavItem::Home);
        s.cycle_nav(true, cx);
        assert_eq!(s.active_nav(), NavItem::Activity);
        s.cycle_nav(true, cx);
        assert_eq!(s.active_nav(), NavItem::Todos);
        s.cycle_nav(true, cx);
        assert_eq!(s.active_nav(), NavItem::Home);
        s.cycle_nav(false, cx);
        assert_eq!(s.active_nav(), NavItem::Todos);
    });
}

#[gpui::test]
fn custom_sections_list_only_joined_channels_and_dms(cx: &mut gpui::TestAppContext) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });

    let mut fx = crate::fixtures::load();
    fx.messages.clear();
    fx.counts.clear();
    fx.notify_levels.clear();
    let selected = fx.channels[0].id.clone();
    let channel = fx.channels[1].id.clone();
    let dm = fx.dms[0].id.clone();
    // Ids a section can name that are not joined conversations: a channel the browser
    // lists, an archived one, and one the snapshot does not know.
    let browsed = Conversation {
        id: ChannelId::from("C_BROWSED"),
        name: Some("browsed".into()),
        is_channel: true,
        ..Default::default()
    };
    let archived = ChannelId::from("C_ARCHIVED");
    fx.directory.push(browsed.clone());
    fx.archived.push(Conversation {
        id: archived.clone(),
        name: Some("archived".into()),
        is_channel: true,
        ..Default::default()
    });
    let section = |id: &str, kind: SectionKind, channel_ids: Vec<ChannelId>| ChannelSection {
        id: id.into(),
        name: id.into(),
        kind,
        emoji: String::new(),
        next_id: None,
        channel_ids,
    };
    fx.sections = vec![
        section(
            "S_TEAM",
            SectionKind::Standard,
            vec![
                channel.clone(),
                dm.clone(),
                browsed.id.clone(),
                archived.clone(),
                ChannelId::from("C_GONE"),
            ],
        ),
        section("S_CHANNELS", SectionKind::Channels, Vec::new()),
        section("S_DMS", SectionKind::DirectMessages, Vec::new()),
    ];
    let fx = Arc::new(fx);

    let mounted = std::rc::Rc::new(std::cell::RefCell::new(None));
    let slot = mounted.clone();
    let (_root, cx) = cx.add_window_view(move |window, cx| {
        let entity = Sidebar::new(fx.clone(), selected.clone(), window, cx);
        *slot.borrow_mut() = Some(entity.clone());
        gpui_kit::component::Root::new(entity, window, cx)
    });
    let sidebar = mounted.borrow_mut().take().unwrap();
    let laid_out = |cx: &mut gpui::VisualTestContext| {
        cx.run_until_parked();
        cx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        sidebar.read_with(cx, |s, _| {
            s.rows
                .borrow()
                .iter()
                .map(|(id, _)| id.clone())
                .collect::<Vec<_>>()
        })
    };
    let count = |rows: &[ChannelId], id: &ChannelId| rows.iter().filter(|row| *row == id).count();

    // The custom section, first in the list, holds the channel and the DM it names - once
    // each, not again under Channels or Direct messages - and none of the other ids.
    let rows = laid_out(cx);
    assert!(rows[..2].contains(&channel) && rows[..2].contains(&dm));
    assert_eq!(count(&rows, &channel), 1);
    assert_eq!(count(&rows, &dm), 1);
    assert_eq!(
        count(&rows, &browsed.id),
        0,
        "a browser channel waits to be joined"
    );
    assert_eq!(
        count(&rows, &archived),
        0,
        "an archived channel never lists"
    );

    // Joined from the browser, the channel lists in the section naming it, once.
    sidebar.update(cx, |s, cx| s.add_channel(browsed.clone(), cx));
    let rows = laid_out(cx);
    assert!(rows[..3].contains(&browsed.id));
    assert_eq!(count(&rows, &browsed.id), 1);

    // A channel joined this session lists once under Channels, before and after the next
    // snapshot lists it too.
    let fresh = Conversation {
        id: ChannelId::from("C_FRESH"),
        name: Some("fresh".into()),
        is_channel: true,
        ..Default::default()
    };
    sidebar.update(cx, |s, cx| s.add_channel(fresh.clone(), cx));
    assert_eq!(count(&laid_out(cx), &fresh.id), 1);
    let mut next = crate::fixtures::load();
    next.channels.push(fresh.clone());
    sidebar.update(cx, |s, cx| s.set_fixtures(Arc::new(next), cx));
    assert_eq!(
        count(&laid_out(cx), &fresh.id),
        1,
        "the snapshot's copy and the session's join are one channel"
    );
}

#[gpui::test]
fn sidebar_home_prefs_separate_private_dedup_step_and_custom_nav_order(
    cx: &mut gpui::TestAppContext,
) {
    use slackless_core::api::ConversationCounts;

    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });

    let mut fx = crate::fixtures::load();
    fx.messages.clear();
    fx.counts.clear();
    fx.notify_levels.clear();
    let pub_ch = fx.channels[0].id.clone();
    let priv_ch = fx.channels[1].id.clone();
    fx.channels[0].is_private = false;
    fx.channels[1].is_private = true;
    fx.counts.insert(
        priv_ch.clone(),
        ConversationCounts {
            id: priv_ch.clone(),
            has_unreads: true,
            mention_count: 1,
            latest: Some(slackless_core::types::Ts::from("1700000100.000100")),
            ..Default::default()
        },
    );
    let section = |id: &str, kind: SectionKind| ChannelSection {
        id: id.into(),
        name: id.into(),
        kind,
        emoji: String::new(),
        next_id: None,
        channel_ids: Vec::new(),
    };
    fx.sections = vec![
        section("S_EMPTY_CUSTOM", SectionKind::Standard),
        section("S_CHANNELS", SectionKind::Channels),
        section("S_DMS", SectionKind::DirectMessages),
    ];
    let fx = Arc::new(fx);

    let mounted = std::rc::Rc::new(std::cell::RefCell::new(None));
    let slot = mounted.clone();
    let init_sel = pub_ch.clone();
    let (_root, cx) = cx.add_window_view(move |window, cx| {
        let entity = Sidebar::new(fx.clone(), init_sel.clone(), window, cx);
        *slot.borrow_mut() = Some(entity.clone());
        gpui_kit::component::Root::new(entity, window, cx)
    });
    let sidebar = mounted.borrow_mut().take().unwrap();

    // Enable both `unreads_section` (showing `priv_ch` in Unreads AND Private channels) and
    // `separate_private` with server sections, plus an active huddle on `priv_ch`.
    sidebar.update(cx, |s, cx| {
        s.set_home_prefs(
            HomePrefs {
                separate_private: true,
                unreads_section: true,
                ..Default::default()
            },
            cx,
        );
        s.set_huddles(
            HashMap::from([(
                priv_ch.clone(),
                vec![slackless_core::types::UserId::from("U1")],
            )]),
            cx,
        );
    });
    cx.run_until_parked();
    cx.update(|window, cx| {
        // Drawing twice verifies section-scoped huddle pill IDs do not collide in GPUI.
        let _ = window.draw(cx);
        let _ = window.draw(cx);
    });

    // `rows` must contain no duplicate channel IDs, and `step` forward must terminate without
    // looping even when `unreads_section` duplicates rows visually.
    sidebar.read_with(cx, |s, _| {
        let rows: Vec<ChannelId> = s.rows.borrow().iter().map(|(id, _)| id.clone()).collect();
        let unique: std::collections::HashSet<&ChannelId> = rows.iter().collect();
        assert_eq!(
            rows.len(),
            unique.len(),
            "sidebar rows must be deduplicated"
        );
        assert!(rows.contains(&pub_ch));
        assert!(rows.contains(&priv_ch));

        let mut cur = rows[0].clone();
        let mut visited = 1usize;
        while let Some(next) = s.step(&cur, true, false) {
            cur = next;
            visited += 1;
            assert!(
                visited <= rows.len(),
                "Sidebar::step must never infinite-loop on duplicate rows"
            );
        }
        assert_eq!(visited, rows.len());
    });

    // `cycle_nav` must follow custom `NavPrefs::order` instead of hardcoded tab order.
    sidebar.update(cx, |s, cx| {
        s.set_nav_prefs(
            NavPrefs {
                show_home: true,
                show_dms: false,
                show_activity: true,
                show_files: false,
                show_later: true,
                order: [4, 2, 0, 1, 3],
                ..Default::default()
            },
            cx,
        );
        s.show_nav(NavItem::Todos, cx);
        s.cycle_nav(true, cx);
        assert_eq!(s.active_nav(), NavItem::Activity);
        s.cycle_nav(true, cx);
        assert_eq!(s.active_nav(), NavItem::Home);
    });
}

#[gpui::test]
fn sidebar_hover_prefetch_debounces_and_skips_selected_channel(cx: &mut gpui::TestAppContext) {
    cx.update(gpui_kit::init);
    let mut fx = crate::fixtures::load();
    fx.sample = false;
    let fx = Arc::new(fx);
    let sel = ChannelId::from("C_SEL");
    let c1 = ChannelId::from("C_HOVER_1");
    let c2 = ChannelId::from("C_HOVER_2");

    let mounted = std::rc::Rc::new(std::cell::RefCell::new(None));
    let slot = mounted.clone();
    let init_sel = sel.clone();
    let (_root, cx) = cx.add_window_view(move |window, cx| {
        let entity = Sidebar::new(fx.clone(), init_sel.clone(), window, cx);
        *slot.borrow_mut() = Some(entity.clone());
        gpui_kit::component::Root::new(entity, window, cx)
    });
    let sidebar = mounted.borrow_mut().take().unwrap();

    let prefetched = std::rc::Rc::new(std::cell::RefCell::new(Vec::<ChannelId>::new()));
    let prefetched_sub = prefetched.clone();
    cx.update(|_, cx| {
        cx.subscribe(&sidebar, move |_, event, _| {
            if let SidebarEvent::PrefetchConversation(ch) = event {
                prefetched_sub.borrow_mut().push(ch.clone());
            }
        })
        .detach();
    });

    sidebar.update(cx, |s, cx| {
        // Hovering the already-selected channel never schedules a prefetch.
        s.schedule_hover_prefetch(sel.clone(), true, cx);
        // Sweeping c1 -> c2 cancels c1 so only c2 fires after 75ms.
        s.schedule_hover_prefetch(c1.clone(), true, cx);
        s.schedule_hover_prefetch(c2.clone(), true, cx);
    });
    cx.executor()
        .advance_clock(std::time::Duration::from_millis(90));
    cx.run_until_parked();
    assert_eq!(*prefetched.borrow(), vec![c2.clone()]);

    // Leaving before the debounce window expires cancels the pending prefetch.
    sidebar.update(cx, |s, cx| {
        s.schedule_hover_prefetch(c1.clone(), true, cx);
        s.schedule_hover_prefetch(c1, false, cx);
    });
    cx.executor()
        .advance_clock(std::time::Duration::from_millis(90));
    cx.run_until_parked();
    assert_eq!(*prefetched.borrow(), vec![c2]);
}

#[gpui::test]
fn sidebar_sections_star_mark_read_dialogs_and_unreads_emit_expected_events(
    cx: &mut gpui::TestAppContext,
) {
    use gpui_kit::component::WindowExt as _;

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });
    let fx = Arc::new(crate::fixtures::load());
    let ch0 = fx.channels[0].id.clone();
    let ch1 = fx.channels[1].id.clone();

    let mounted = std::rc::Rc::new(std::cell::RefCell::new(None));
    let slot = mounted.clone();
    let init_sel = ch0.clone();
    let fx_in = fx.clone();
    let (_root, vcx) = cx.add_window_view(move |window, cx| {
        let entity = Sidebar::new(fx_in, init_sel, window, cx);
        *slot.borrow_mut() = Some(entity.clone());
        gpui_kit::component::Root::new(entity, window, cx)
    });
    let sidebar = mounted.borrow_mut().take().expect("mounted Sidebar");

    let events: std::rc::Rc<std::cell::RefCell<Vec<&'static str>>> =
        std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let ev_sub = events.clone();
    vcx.update(|_, cx| {
        cx.subscribe(&sidebar, move |_, ev, _| {
            let tag = match ev {
                SidebarEvent::MoveChannel { .. } => "move_channel",
                SidebarEvent::MarkRead { .. } => "mark_read",
                SidebarEvent::DeleteSection { .. } => "delete_section",
                SidebarEvent::CreateSection { .. } => "create_section",
                _ => "other",
            };
            ev_sub.borrow_mut().push(tag);
        })
        .detach();
    });

    // 1. Toggle star moves channel into Starred section and emits MoveToSection; toggling again removes it.
    let unread_ch = fx
        .channels
        .iter()
        .find(|c| {
            fx.counts
                .get(&c.id)
                .is_some_and(|ct| ct.has_unreads || ct.mention_count > 0)
        })
        .map(|c| c.id.clone())
        .unwrap_or_else(|| ch1.clone());
    vcx.update(|window, cx| {
        sidebar.update(cx, |s, cx| {
            let was_starred = s.is_starred(&ch1);
            s.toggle_star(ch1.clone(), cx);
            assert_ne!(s.is_starred(&ch1), was_starred);
            s.toggle_star(ch1.clone(), cx);
            assert_eq!(s.is_starred(&ch1), was_starred);

            s.mark_section_read(std::slice::from_ref(&unread_ch), cx);

            // Opening section creation / more-conversations dialogs mounts real dialogs.
            s.open_create_with_channel(ch1.clone(), window, cx);
        });
        let _ = window.draw(cx);
        assert!(
            window.has_active_dialog(cx),
            "open_create_with_channel must open a dialog"
        );
        window.close_dialog(cx);

        sidebar.update(cx, |s, cx| {
            s.open_more_conversations(
                &SharedString::from("Channels"),
                &[ch0.clone(), ch1.clone()],
                window,
                cx,
            );
        });
        let _ = window.draw(cx);
        assert!(
            sidebar.read(cx).section_search.is_some(),
            "open_more_conversations must open section_search popup"
        );

        sidebar.update(cx, |s, cx| {
            let sec = slackless_core::types::ChannelSection {
                id: "L0CUSTOM".into(),
                name: "Projects".into(),
                kind: slackless_core::types::SectionKind::Standard,
                emoji: String::new(),
                next_id: None,
                channel_ids: vec![ch1.clone()],
            };
            s.ask_delete_section(&sec, window, cx);
        });
        let _ = window.draw(cx);
        assert!(
            window.has_active_dialog(cx),
            "ask_delete_section must open confirmation dialog"
        );
    });
    vcx.simulate_keystrokes("enter");
    vcx.run_until_parked();
    assert!(events.borrow().contains(&"delete_section"));
    assert!(events.borrow().contains(&"mark_read"));
}

#[gpui::test]
fn sidebar_rail_focus_card_and_workspace_tiles_render_and_dispatch_events(
    cx: &mut gpui::TestAppContext,
) {
    use gpui::Modifiers;

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });
    let mut fx = crate::fixtures::load();
    let team_a = slackless_core::types::Team {
        id: slackless_core::types::TeamId::from("T0A"),
        name: "Alpha".into(),
        ..Default::default()
    };
    let team_b = slackless_core::types::Team {
        id: slackless_core::types::TeamId::from("T0B"),
        name: "Beta".into(),
        ..Default::default()
    };
    fx.teams = vec![team_a.clone(), team_b.clone()];
    fx.set_rail_workspaces(vec![team_a, team_b]);
    let ch0 = fx.channels[0].id.clone();
    let fx = Arc::new(fx);

    struct RailHost {
        sidebar: Entity<Sidebar>,
    }
    impl gpui::Render for RailHost {
        fn render(
            &mut self,
            _window: &mut gpui::Window,
            cx: &mut gpui::Context<Self>,
        ) -> impl gpui::IntoElement {
            use gpui::{ParentElement as _, Styled as _};
            let (ws, rail) = self
                .sidebar
                .update(cx, |s, cx| (s.workspace_switcher(cx), s.tab_rail(cx)));
            gpui_kit::component::h_flex()
                .size_full()
                .child(ws)
                .child(rail)
                .child(self.sidebar.clone())
        }
    }

    let mounted = std::rc::Rc::new(std::cell::RefCell::new(None));
    let slot = mounted.clone();
    let win = cx.open_window(
        gpui::size(gpui::px(420.), gpui::px(840.)),
        move |window, cx| {
            let entity = Sidebar::new(fx, ch0, window, cx);
            *slot.borrow_mut() = Some(entity.clone());
            let host = cx.new(|_| RailHost { sidebar: entity });
            gpui_kit::component::Root::new(host, window, cx)
        },
    );
    let sidebar = mounted.borrow_mut().take().expect("mounted Sidebar");
    let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);

    let events: std::rc::Rc<std::cell::RefCell<Vec<String>>> =
        std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let ev_sub = events.clone();
    vcx.update(|_, cx| {
        cx.subscribe(&sidebar, move |_, ev, _| match ev {
            SidebarEvent::SwitchWorkspace(ix) => ev_sub.borrow_mut().push(format!("switch:{ix}")),
            SidebarEvent::FocusDuration(p) => ev_sub.borrow_mut().push(format!("focus:{p}")),
            _ => {}
        })
        .detach();
    });

    // 1. Show workspace rail with 2 workspaces and open focus card; click workspace 1 -> SwitchWorkspace(1).
    vcx.update(|window, cx| {
        sidebar.update(cx, |s, cx| {
            s.set_workspace_badges(
                vec![
                    WorkspaceBadge::default(),
                    WorkspaceBadge {
                        mentions: 3,
                        has_unreads: true,
                    },
                ],
                cx,
            );
            s.self_state.focus_until = Some(i64::MAX);
            s.focus_hover = (true, false);
            cx.notify();
        });
        let _ = window.draw(cx);
    });
    assert!(
        vcx.debug_bounds("focus-card").is_some(),
        "focused + focus_hover must render focus-card"
    );
    let ws1_pt = vcx
        .debug_bounds("workspace-1")
        .expect("workspace 1 tile in rail")
        .center();
    vcx.simulate_click(ws1_pt, Modifiers::default());
    let dur0_pt = vcx
        .debug_bounds("focus-duration-0")
        .expect("focus duration preset 0")
        .center();
    vcx.simulate_click(dur0_pt, Modifiers::default());
    vcx.run_until_parked();

    let recorded = events.borrow();
    assert!(
        recorded.contains(&"switch:1".to_owned()),
        "got: {recorded:?}"
    );
    assert!(
        recorded.contains(&"focus:0".to_owned()),
        "got: {recorded:?}"
    );
}

#[gpui::test]
fn sidebar_workspace_menu_section_collapse_and_section_more_menu_work(
    cx: &mut gpui::TestAppContext,
) {
    use gpui::Modifiers;
    use gpui_kit::component::WindowExt as _;

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });
    let fx = Arc::new(crate::fixtures::load());
    let ch0 = fx.channels[0].id.clone();

    let mounted = std::rc::Rc::new(std::cell::RefCell::new(None));
    let slot = mounted.clone();
    let win = cx.open_window(
        gpui::size(gpui::px(340.), gpui::px(840.)),
        move |window, cx| {
            let entity = Sidebar::new(fx, ch0, window, cx);
            *slot.borrow_mut() = Some(entity.clone());
            gpui_kit::component::Root::new(entity, window, cx)
        },
    );
    let sidebar = mounted.borrow_mut().take().expect("mounted Sidebar");
    let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);

    let events: std::rc::Rc<std::cell::RefCell<Vec<&'static str>>> =
        std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let ev_sub = events.clone();
    vcx.update(|_, cx| {
        cx.subscribe(&sidebar, move |_, ev, _| match ev {
            SidebarEvent::OpenCleanupChannels => ev_sub.borrow_mut().push("cleanup"),
            SidebarEvent::CreateSection { .. } => ev_sub.borrow_mut().push("create_section"),
            _ => {}
        })
        .detach();
    });

    // 1. Open workspace gear menu -> click Active only (toggles active_only),
    //    click Clean up inactive channels (emits event), click Create a channel section (opens dialog).
    vcx.update(|window, cx| {
        sidebar.update(cx, |s, cx| {
            s.settings_menu_open = true;
            cx.notify();
        });
        let _ = window.draw(cx);
    });
    let was_active = vcx.read(|cx| sidebar.read(cx).active_only);
    let active_pt = vcx
        .debug_bounds("menu-active-only")
        .expect("menu-active-only row")
        .center();
    vcx.simulate_click(active_pt, Modifiers::default());
    vcx.run_until_parked();
    assert_eq!(
        vcx.read(|cx| sidebar.read(cx).active_only),
        !was_active,
        "clicking Active only must toggle active_only filter"
    );

    vcx.update(|window, cx| {
        sidebar.update(cx, |s, cx| {
            s.settings_menu_open = true;
            cx.notify();
        });
        let _ = window.draw(cx);
    });
    let cleanup_pt = vcx
        .debug_bounds("menu-cleanup-channels")
        .expect("menu-cleanup-channels row")
        .center();
    vcx.simulate_click(cleanup_pt, Modifiers::default());
    vcx.run_until_parked();
    assert!(
        events.borrow().contains(&"cleanup"),
        "clicking Clean up inactive channels must emit CleanUpInactiveChannels"
    );

    vcx.update(|window, cx| {
        sidebar.update(cx, |s, cx| {
            s.settings_menu_open = true;
            cx.notify();
        });
        let _ = window.draw(cx);
    });
    let create_pt = vcx
        .debug_bounds("menu-create-section")
        .expect("menu-create-section row")
        .center();
    vcx.simulate_click(create_pt, Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(
            window.has_active_dialog(cx),
            "clicking Create a channel section must open SectionNameForm dialog"
        );
        window.close_dialog(cx);
        let _ = window.draw(cx);
    });

    // 2. Turn off active_only so Channels section is visible, collapse it by clicking section header,
    //    and open its `section-more-channels` dropdown menu.
    vcx.update(|window, cx| {
        sidebar.update(cx, |s, cx| {
            s.active_only = false;
            cx.notify();
        });
        let _ = window.draw(cx);
    });
    let sec_pt = vcx
        .debug_bounds("section-channels")
        .expect("section-channels header")
        .center();
    vcx.simulate_click(sec_pt, Modifiers::default());
    vcx.run_until_parked();
    assert!(
        vcx.read(|cx| sidebar.read(cx).collapsed.contains("channels")),
        "clicking section-channels header must collapse the Channels section"
    );
    let more_pt = vcx
        .debug_bounds("section-more-channels")
        .expect("section-more-channels dropdown button")
        .center();
    vcx.simulate_click(more_pt, Modifiers::default());
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    vcx.simulate_keystrokes("escape");
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
}

#[gpui::test]
fn sidebar_unreads_pill_scroll_reveal_and_shared_org_hover_tooltip(cx: &mut gpui::TestAppContext) {
    use gpui::Modifiers;

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });
    let mut fx = crate::fixtures::load();
    fx.sample = false;
    let first_ch = fx.channels[0].id.clone();
    let ext_id = ChannelId::from("C0EXT01");
    let mut extra = Vec::new();
    for i in 0..24 {
        extra.push(slackless_core::types::Conversation {
            id: ChannelId::from(format!("C0LONG{i:02}")),
            name: Some(format!("channel-{i:02}")),
            is_channel: true,
            is_member: true,
            ..Default::default()
        });
    }
    extra.push(slackless_core::types::Conversation {
        id: ext_id.clone(),
        name: Some("partner-shared".into()),
        is_channel: true,
        is_member: true,
        is_ext_shared: true,
        shared_team_ids: vec![slackless_core::types::TeamId::from("T0PARTNER")],
        ..Default::default()
    });
    fx.channels.extend(extra);
    fx.teams.push(slackless_core::types::Team {
        id: slackless_core::types::TeamId::from("T0PARTNER"),
        name: "Partner Co".into(),
        domain: "partner".into(),
        ..Default::default()
    });
    fx.counts.insert(
        ChannelId::from("C0LONG23"),
        slackless_core::api::ConversationCounts {
            id: ChannelId::from("C0LONG23"),
            has_unreads: true,
            mention_count: 2,
            ..Default::default()
        },
    );
    let fx = Arc::new(fx);

    let mounted = std::rc::Rc::new(std::cell::RefCell::new(None));
    let slot = mounted.clone();
    let win = cx.open_window(
        gpui::size(gpui::px(280.), gpui::px(260.)),
        move |window, cx| {
            let entity = Sidebar::new(fx, first_ch, window, cx);
            *slot.borrow_mut() = Some(entity.clone());
            gpui_kit::component::Root::new(entity, window, cx)
        },
    );
    let sidebar = mounted.borrow_mut().take().expect("mounted Sidebar");
    let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);

    // 1. Bottom channel is unread with mentions -> "unreads-below" pill appears; clicking it starts scroll_anim.
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        let _ = window.draw(cx);
    });
    let pill_pt = vcx
        .debug_bounds("unreads-below")
        .expect("floating unreads-below pill when unread channel is scrolled below viewport")
        .center();
    vcx.simulate_click(pill_pt, Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    assert!(
        vcx.read(|cx| sidebar.read(cx).scroll.offset().y < gpui::px(0.)
            || sidebar.read(cx).scroll_anim.is_some()),
        "clicking unreads-below must scroll or animate toward the hidden unread channel"
    );

    // 2. hover_shared_row sets org_tip after tooltip delay and clears on leave.
    vcx.update(|_, cx| {
        sidebar.update(cx, |s, cx| s.hover_shared_row(&ext_id, true, cx));
    });
    vcx.executor()
        .advance_clock(std::time::Duration::from_millis(800));
    vcx.run_until_parked();
    assert_eq!(
        vcx.read(|cx| sidebar.read(cx).org_tip.clone()),
        Some(ext_id.clone()),
        "hover_shared_row must populate org_tip after tooltip delay"
    );
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    assert!(
        vcx.debug_bounds("sidebar-org-tooltip").is_some(),
        "hovering shared row must render the Slack Connect sidebar tooltip"
    );
    vcx.update(|window, cx| {
        sidebar.update(cx, |s, cx| s.hover_shared_row(&ext_id, false, cx));
        let _ = window.draw(cx);
    });
    assert!(
        vcx.read(|cx| sidebar.read(cx).org_tip.is_none()),
        "leaving shared row must clear org_tip"
    );
    assert!(
        vcx.debug_bounds("sidebar-org-tooltip").is_none(),
        "leaving shared row must hide the Slack Connect sidebar tooltip"
    );
}

#[gpui::test]
fn org_tooltip_uses_dark_surface_in_dark_and_light_themes(cx: &mut gpui::TestAppContext) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::theme::init(cx);
        let (dark_surface, dark_ink, dark_edge, _) = super::helpers::org_tooltip_colors(cx);
        assert!(
            dark_surface.l < 0.25,
            "dark-mode org tooltip must stay dark, got l={}",
            dark_surface.l
        );
        assert!(
            dark_ink.l > 0.9,
            "dark-mode org tooltip text must be light, got l={}",
            dark_ink.l
        );
        assert!(dark_edge.is_some());

        crate::theme::activate(crate::theme::SlackTheme::Light, cx);
        let (light_surface, light_ink, light_edge, _) = super::helpers::org_tooltip_colors(cx);
        assert!(
            light_surface.l < 0.25,
            "light-mode org tooltip must be dark inverse, got l={}",
            light_surface.l
        );
        assert!(
            light_ink.l > 0.9,
            "light-mode org tooltip text must be light, got l={}",
            light_ink.l
        );
        assert!(light_edge.is_none());
    });
}

#[gpui::test]
fn sidebar_dms_tab_sections_star_and_menus_work_end_to_end(cx: &mut gpui::TestAppContext) {
    use gpui::Modifiers;
    use gpui_kit::component::WindowExt as _;
    use std::cell::RefCell;
    use std::rc::Rc;

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });
    let mut fx = crate::fixtures::load();
    let dm_id = fx.dms[0].id.clone();
    let ch_id = fx.channels[0].id.clone();
    fx.counts.insert(
        dm_id.clone(),
        slackless_core::api::ConversationCounts {
            id: dm_id.clone(),
            has_unreads: true,
            mention_count: 1,
            ..Default::default()
        },
    );
    let fx = Arc::new(fx);

    let events: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
    let ev_cb = events.clone();
    let mounted = Rc::new(RefCell::new(None));
    let slot = mounted.clone();
    let first_ch = ch_id.clone();
    let win = cx.open_window(
        gpui::size(gpui::px(300.), gpui::px(700.)),
        move |window, cx| {
            let entity = Sidebar::new(fx, first_ch, window, cx);
            cx.subscribe(&entity, move |_, _, ev: &SidebarEvent, _| {
                let tag = match ev {
                    SidebarEvent::SelectConversation(id) => format!("select:{id}"),
                    SidebarEvent::OpenCompose => "compose".into(),
                    SidebarEvent::MarkRead { channel, .. } => format!("mark_read:{channel}"),
                    SidebarEvent::OpenChannelDetails(channel) => format!("details:{channel}"),
                    SidebarEvent::MoveChannel { .. }
                    | SidebarEvent::CreateSectionWithChannel { .. } => "sections_changed".into(),
                    _ => "other".into(),
                };
                ev_cb.borrow_mut().push(tag);
            })
            .detach();
            *slot.borrow_mut() = Some(entity.clone());
            gpui_kit::component::Root::new(entity, window, cx)
        },
    );
    let sidebar = mounted.borrow_mut().take().expect("mounted Sidebar");
    let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);

    // 1. Switch to DMs tab: renders DM rows, previews, unread badge; click DM row & compose & Unreads toggle & collapse.
    vcx.update(|window, cx| {
        sidebar.update(cx, |s, cx| {
            s.active_nav = NavItem::Dms;
            s.fresh_latest.insert(
                dm_id.clone(),
                Some(slackless_core::types::Message {
                    ts: slackless_core::types::Ts::from("1700009000.000100"),
                    user: Some(s.fixtures.self_user.clone()),
                    text: "Fresh DM ping".into(),
                    ..Default::default()
                }),
            );
            cx.notify();
        });
        let _ = window.draw(cx);
    });
    let dm_sel: &'static str = Box::leak(format!("dm-{dm_id}").into_boxed_str());
    let dm_pt = vcx
        .debug_bounds(dm_sel)
        .expect("DM row must render")
        .center();
    vcx.simulate_click(dm_pt, Modifiers::default());
    let comp_pt = vcx
        .debug_bounds("dm-compose")
        .expect("DM compose btn")
        .center();
    vcx.simulate_click(comp_pt, Modifiers::default());
    let unreads_pt = vcx
        .debug_bounds("dm-unreads")
        .expect("DM unreads switch")
        .center();
    vcx.simulate_click(unreads_pt, Modifiers::default());
    vcx.run_until_parked();
    assert!(vcx.read(|cx| sidebar.read(cx).dm_unreads_only));
    // Turn Unreads filter back off so all DMs render for collapse/expand check.
    vcx.simulate_click(unreads_pt, Modifiers::default());
    vcx.run_until_parked();
    assert!(!vcx.read(|cx| sidebar.read(cx).dm_unreads_only));

    // Collapsing "Direct messages" hides DM rows; clicking title again expands them.
    let title_pt = vcx
        .debug_bounds("dm-list-title")
        .expect("DM title")
        .center();
    vcx.simulate_click(title_pt, Modifiers::default());
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    assert!(vcx.debug_bounds(dm_sel).is_none());
    vcx.simulate_click(title_pt, Modifiers::default());
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    assert!(vcx.debug_bounds(dm_sel).is_some());

    // 2. Section operations: toggle_star adds/removes Starred section; open_details emits OpenChannelDetails;
    //    open_section_dialog opens the section editor dialog.
    vcx.update(|window, cx| {
        sidebar.update(cx, |s, cx| {
            s.active_nav = NavItem::Home;
            s.toggle_star(ch_id.clone(), cx);
            assert!(s.is_starred(&ch_id));
            s.toggle_star(ch_id.clone(), cx);
            assert!(!s.is_starred(&ch_id));
            s.open_details(ch_id.clone(), cx);
            s.open_section_dialog(window, cx);
        });
        let _ = window.draw(cx);
        assert!(
            window.has_active_dialog(cx),
            "open_section_dialog must open dialog"
        );
        window.close_dialog(cx);
    });
    vcx.run_until_parked();

    let recorded = events.borrow();
    assert!(
        recorded.contains(&format!("select:{dm_id}")),
        "got: {recorded:?}"
    );
    assert!(
        recorded.contains(&"compose".to_owned()),
        "got: {recorded:?}"
    );
    assert!(
        recorded.contains(&format!("details:{ch_id}")),
        "got: {recorded:?}"
    );
}

#[gpui::test]
fn sidebar_rail_create_menu_custom_section_emoji_and_section_search_popover_work(
    cx: &mut gpui::TestAppContext,
) {
    use gpui::{Modifiers, ParentElement as _, Styled as _};
    use gpui_kit::component::WindowExt as _;
    use std::cell::RefCell;
    use std::rc::Rc;

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });
    let mut fx = crate::fixtures::load();
    let ch0 = fx.channels[0].id.clone();
    let all_chs: Vec<_> = fx.channels.iter().map(|c| c.id.clone()).collect();
    fx.sections.push(slackless_core::types::ChannelSection {
        id: "SEC_EMO".into(),
        name: "Rockets".into(),
        kind: slackless_core::types::SectionKind::Standard,
        emoji: "rocket".into(),
        next_id: None,
        channel_ids: all_chs,
    });
    let fx = Arc::new(fx);

    struct RailSidebarHost {
        sidebar: Entity<Sidebar>,
    }
    impl gpui::Render for RailSidebarHost {
        fn render(
            &mut self,
            _: &mut gpui::Window,
            cx: &mut gpui::Context<Self>,
        ) -> impl gpui::IntoElement {
            let (switcher, rail) = self
                .sidebar
                .update(cx, |s, cx| (s.workspace_switcher(cx), s.tab_rail(cx)));
            gpui_kit::component::h_flex()
                .size_full()
                .child(switcher)
                .child(rail)
                .child(gpui::div().flex_1().h_full().child(self.sidebar.clone()))
        }
    }

    let events: Rc<RefCell<Vec<&'static str>>> = Rc::new(RefCell::new(Vec::new()));
    let ev_sub = events.clone();
    let slot = Rc::new(RefCell::new(None));
    let slot_in = slot.clone();
    let win = cx.open_window(
        gpui::size(gpui::px(520.), gpui::px(820.)),
        move |window, cx| {
            let sidebar = Sidebar::new(fx, ch0, window, cx);
            cx.subscribe(&sidebar, move |_, _, ev: &SidebarEvent, _| {
                let tag = match ev {
                    SidebarEvent::OpenCompose => "compose",
                    SidebarEvent::CreateChannel => "create_channel",
                    SidebarEvent::BrowseChannels => "browse_channels",
                    _ => "other",
                };
                ev_sub.borrow_mut().push(tag);
            })
            .detach();
            *slot_in.borrow_mut() = Some(sidebar.clone());
            let host = cx.new(|_| RailSidebarHost { sidebar });
            gpui_kit::base::Root::new(host, window, cx)
        },
    );
    let sidebar = slot.borrow_mut().take().expect("Sidebar");
    let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);
    vcx.update(|window, cx| {
        sidebar.update(cx, |s, cx| {
            s.set_self_in_huddle(true, cx);
            // Mark section SEC_EMO as collapsed so hidden channels enable the section-search button.
            s.collapsed.insert("SEC_EMO".into());
            cx.notify();
        });
        let _ = window.draw(cx);
    });

    let sec_hdr = vcx
        .debug_bounds("section-SEC_EMO")
        .expect("custom emoji section header must render")
        .center();
    vcx.simulate_mouse_move(sec_hdr, None, Modifiers::default());
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    let search_pt = vcx
        .debug_bounds("section-search-SEC_EMO")
        .expect("section-search-SEC_EMO button")
        .center();
    vcx.simulate_click(search_pt, Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        assert_eq!(
            sidebar
                .read(cx)
                .section_search
                .as_ref()
                .map(|s| s.key.as_ref()),
            Some("SEC_EMO"),
            "clicking section-search must open popover for SEC_EMO"
        );
    });

    let rail_cases = [
        ("down enter", Some("compose"), false),
        ("down down enter", Some("create_channel"), false),
        ("down down down enter", Some("browse_channels"), false),
        ("down down down down enter", None, true),
    ];
    for (keys, expected_ev, expect_dialog) in rail_cases {
        let before = events.borrow().len();
        vcx.simulate_keystrokes("escape");
        vcx.update(|window, cx| {
            if window.has_active_dialog(cx) {
                window.close_dialog(cx);
            }
            let _ = window.draw(cx);
        });
        let create_pt = vcx
            .debug_bounds("rail-create")
            .expect("rail-create button")
            .center();
        vcx.simulate_click(create_pt, Modifiers::default());
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        vcx.simulate_keystrokes(keys);
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            assert_eq!(
                window.has_active_dialog(cx),
                expect_dialog,
                "rail-create `{keys}` dialog open state mismatch"
            );
            if expect_dialog {
                window.close_dialog(cx);
            }
        });
        let evs = events.borrow();
        if let Some(tag) = expected_ev {
            assert_eq!(evs.len(), before + 1);
            assert_eq!(evs[before], tag);
        } else {
            assert_eq!(evs.len(), before);
        }
    }
    assert_eq!(
        events.borrow().as_slice(),
        &["compose", "create_channel", "browse_channels"]
    );
}

#[gpui::test]
fn sidebar_vip_unreads_local_starred_and_separate_private_sections_render(
    cx: &mut gpui::TestAppContext,
) {
    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });

    let mut fx = crate::fixtures::load();
    // Ensure at least one private channel and clear custom server sections so the default sections path runs.
    fx.sections.clear();
    if !fx.channels.iter().any(|c| c.is_private) {
        let mut priv_ch = fx.channels[0].clone();
        priv_ch.id = ChannelId::from("C0PRIV_SB");
        priv_ch.name = Some("exec-private".into());
        priv_ch.is_private = true;
        fx.channels.push(priv_ch);
    }
    let ch0 = fx.channels[0].id.clone();
    let star_ch = fx
        .channels
        .iter()
        .find(|c| !c.is_private)
        .expect("public channel")
        .id
        .clone();
    fx.counts.insert(
        star_ch.clone(),
        slackless_core::api::ConversationCounts {
            id: star_ch.clone(),
            has_unreads: true,
            mention_count: 1,
            ..Default::default()
        },
    );
    let (vip_dm_id, vip_handle) = fx
        .dms
        .iter()
        .find_map(|d| {
            d.user
                .as_ref()
                .and_then(|u| fx.user(u))
                .map(|u| (d.id.clone(), u.name.clone()))
        })
        .expect("DM user handle");
    // Keep the VIP DM read so it stays in the VIPs section rather than moving to Unreads.
    fx.counts.insert(
        vip_dm_id.clone(),
        slackless_core::api::ConversationCounts {
            id: vip_dm_id,
            has_unreads: false,
            mention_count: 0,
            ..Default::default()
        },
    );
    let fx = Arc::new(fx);

    let mounted = std::rc::Rc::new(std::cell::RefCell::new(None));
    let slot = mounted.clone();
    let win = cx.open_window(
        gpui::size(gpui::px(340.), gpui::px(900.)),
        move |window, cx| {
            let entity = Sidebar::new(fx, ch0, window, cx);
            *slot.borrow_mut() = Some(entity.clone());
            gpui_kit::component::Root::new(entity, window, cx)
        },
    );
    let sidebar = mounted.borrow_mut().take().expect("mounted Sidebar");
    let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);

    // Initially none of the optional sections are mounted.
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    for sel in [
        "section-home-vip-section",
        "section-home-unreads-section",
        "section-local-starred",
        "section-private-channels",
    ] {
        assert!(
            vcx.debug_bounds(sel).is_none(),
            "{sel} must stay hidden before its preference is enabled"
        );
    }

    // Enable VIPs, Unreads section, local starred, and Separate private channels -> all 4 render!
    vcx.update(|window, cx| {
        sidebar.update(cx, |s, cx| {
            s.vip_users = vip_handle;
            s.home_prefs.unreads_section = true;
            s.home_prefs.separate_private = true;
            s.local_starred.insert(star_ch);
            cx.notify();
        });
        let _ = window.draw(cx);
    });
    for sel in [
        "section-home-vip-section",
        "section-home-unreads-section",
        "section-local-starred",
        "section-private-channels",
    ] {
        assert!(
            vcx.debug_bounds(sel).is_some(),
            "{sel} must render when enabled"
        );
    }
}

#[gpui::test]
fn sidebar_workspace_rail_click_and_reorder_context_menu_emit_events(
    cx: &mut gpui::TestAppContext,
) {
    use gpui::{Modifiers, MouseButton, ParentElement as _, Styled as _};
    use slackless_core::types::{Team, TeamId};
    use std::cell::RefCell;
    use std::rc::Rc;

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });

    let mut fx = crate::fixtures::load();
    let ch0 = fx.channels[0].id.clone();
    fx.set_rail_workspaces(vec![
        Team {
            id: TeamId::from("T0A"),
            name: "Alpha".into(),
            ..Default::default()
        },
        Team {
            id: TeamId::from("T0B"),
            name: "Beta".into(),
            ..Default::default()
        },
        Team {
            id: TeamId::from("T0C"),
            name: "Gamma".into(),
            ..Default::default()
        },
    ]);
    let fx = Arc::new(fx);

    struct RailHost {
        sidebar: Entity<Sidebar>,
    }
    impl gpui::Render for RailHost {
        fn render(
            &mut self,
            _: &mut gpui::Window,
            cx: &mut gpui::Context<Self>,
        ) -> impl gpui::IntoElement {
            let switcher = self.sidebar.update(cx, |s, cx| s.workspace_switcher(cx));
            gpui_kit::component::h_flex()
                .size_full()
                .child(switcher)
                .child(gpui::div().flex_1().h_full().child(self.sidebar.clone()))
        }
    }

    let events: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
    let ev_sub = events.clone();
    let win = cx.open_window(
        gpui::size(gpui::px(420.), gpui::px(600.)),
        move |window, cx| {
            let sidebar = Sidebar::new(fx, ch0, window, cx);
            cx.subscribe(&sidebar, move |_, _, ev: &SidebarEvent, _| match ev {
                SidebarEvent::SwitchWorkspace(ix) => {
                    ev_sub.borrow_mut().push(format!("switch:{ix}"));
                }
                SidebarEvent::ReorderWorkspace { from, to } => {
                    ev_sub.borrow_mut().push(format!("reorder:{from}->{to}"));
                }
                _ => {}
            })
            .detach();
            let host = cx.new(|_| RailHost { sidebar });
            gpui_kit::base::Root::new(host, window, cx)
        },
    );
    let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });

    // Clicking inactive workspace-1 emits SwitchWorkspace(1).
    let ws1 = vcx
        .debug_bounds("workspace-1")
        .expect("workspace-1")
        .center();
    vcx.simulate_click(ws1, Modifiers::default());
    vcx.run_until_parked();

    // Right-clicking workspace-0 -> "Move down" emits ReorderWorkspace { from: 0, to: 1 }.
    let ws0 = vcx
        .debug_bounds("workspace-0")
        .expect("workspace-0")
        .center();
    vcx.simulate_mouse_down(ws0, MouseButton::Right, Modifiers::default());
    vcx.simulate_mouse_up(ws0, MouseButton::Right, Modifiers::default());
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    vcx.simulate_keystrokes("down enter");
    vcx.run_until_parked();

    // Right-clicking workspace-2 -> "Move up" emits ReorderWorkspace { from: 2, to: 1 }.
    let ws2 = vcx
        .debug_bounds("workspace-2")
        .expect("workspace-2")
        .center();
    vcx.simulate_mouse_down(ws2, MouseButton::Right, Modifiers::default());
    vcx.simulate_mouse_up(ws2, MouseButton::Right, Modifiers::default());
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    vcx.simulate_keystrokes("down enter");
    vcx.run_until_parked();

    assert_eq!(
        events.borrow().as_slice(),
        &["switch:1", "reorder:0->1", "reorder:2->1"]
    );
}

#[gpui::test]
fn sidebar_toggle_star_and_rename_section_dialog_handle_sample_live_and_fallback(
    cx: &mut gpui::TestAppContext,
) {
    use gpui_kit::component::WindowExt as _;
    use std::cell::RefCell;
    use std::rc::Rc;

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });

    let stars_id = "S_STARS".to_owned();
    let std_id = "S_TEAM".to_owned();
    let mk_fx = |sample: bool, sections: Vec<ChannelSection>| {
        let mut fx = crate::fixtures::load();
        fx.sample = sample;
        fx.sections = sections;
        Arc::new(fx)
    };
    let ch0 = crate::fixtures::load().channels[0].id.clone();
    let init_sections = vec![
        ChannelSection {
            id: stars_id.clone(),
            name: "Starred".into(),
            kind: SectionKind::Stars,
            emoji: String::new(),
            next_id: None,
            channel_ids: Vec::new(),
        },
        ChannelSection {
            id: std_id.clone(),
            name: "Team".into(),
            kind: SectionKind::Standard,
            emoji: String::new(),
            next_id: None,
            channel_ids: vec![ch0.clone()],
        },
    ];
    let fx_arc = mk_fx(true, init_sections.clone());

    let moves: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
    let moves_cb = moves.clone();
    let sb_slot: Rc<RefCell<Option<Entity<Sidebar>>>> = Rc::new(RefCell::new(None));
    let sb_in = sb_slot.clone();
    let ch_in = ch0.clone();
    let win = cx.open_window(
        gpui::size(gpui::px(420.), gpui::px(600.)),
        move |window, cx| {
            let sb = Sidebar::new(fx_arc, ch_in, window, cx);
            cx.subscribe(&sb, move |_, _, ev: &SidebarEvent, _| match ev {
                SidebarEvent::MoveChannel { channel, from, to } => {
                    moves_cb
                        .borrow_mut()
                        .push(format!("move:{}:{from:?}->{to:?}", channel.as_str()));
                }
                SidebarEvent::SetStarred { channel, starred } => {
                    moves_cb
                        .borrow_mut()
                        .push(format!("star:{}:{starred}", channel.as_str()));
                }
                SidebarEvent::RenameSection { section, name, .. } => {
                    moves_cb
                        .borrow_mut()
                        .push(format!("rename:{section}:{name}"));
                }
                _ => {}
            })
            .detach();
            *sb_in.borrow_mut() = Some(sb.clone());
            gpui_kit::base::Root::new(sb, window, cx)
        },
    );
    let sb = sb_slot.borrow_mut().take().expect("Sidebar");
    let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);

    vcx.update(|window, cx| {
        sb.update(cx, |s, cx| {
            s.toggle_star(ch0.clone(), cx);
            assert!(
                s.section_set()
                    .iter()
                    .find(|sec| sec.kind == SectionKind::Stars)
                    .unwrap()
                    .channel_ids
                    .contains(&ch0)
            );
            s.toggle_star(ch0.clone(), cx);
            assert!(
                !s.section_set()
                    .iter()
                    .find(|sec| sec.kind == SectionKind::Stars)
                    .unwrap()
                    .channel_ids
                    .contains(&ch0)
            );

            // Live: a star shows at once and a second click flips it back. A reload while one
            // of those writes is unanswered keeps the last click; once Slack has answered every
            // write, its sections decide.
            s.local_sections = None;
            s.set_fixtures(mk_fx(false, init_sections.clone()), cx);
            s.toggle_star(ch0.clone(), cx);
            assert!(s.is_starred(&ch0));
            s.toggle_star(ch0.clone(), cx);
            assert!(!s.is_starred(&ch0));

            let mut starred_sections = init_sections.clone();
            starred_sections[0].channel_ids.push(ch0.clone());
            s.star_settled(&ch0);
            s.set_fixtures(mk_fx(false, starred_sections.clone()), cx);
            assert!(
                !s.is_starred(&ch0),
                "the unanswered unstar outlasts a reload showing only the star"
            );
            s.star_settled(&ch0);
            s.set_fixtures(mk_fx(false, starred_sections), cx);
            assert!(s.is_starred(&ch0), "Slack's Starred section settles it");
            s.toggle_star(ch0.clone(), cx);
            assert!(!s.is_starred(&ch0));

            // Moves into and out of Starred star through Slack too, then move on.
            s.set_fixtures(mk_fx(false, init_sections.clone()), cx);
            s.move_channel(
                ch0.clone(),
                Some(std_id.clone()),
                Some(stars_id.clone()),
                cx,
            );
            assert!(s.is_starred(&ch0));
            s.move_channel(
                ch0.clone(),
                Some(stars_id.clone()),
                Some(std_id.clone()),
                cx,
            );
            assert!(!s.is_starred(&ch0));

            s.set_fixtures(mk_fx(false, Vec::new()), cx);
            s.toggle_star(ch0.clone(), cx);
            assert!(s.local_starred.contains(&ch0));
            s.toggle_star(ch0.clone(), cx);
            assert!(!s.local_starred.contains(&ch0));

            s.open_rename_section(std_id.clone(), "Team".into(), window, cx);
        });
        let _ = window.draw(cx);
        assert!(window.has_active_dialog(cx));
        window.close_dialog(cx);
    });
    vcx.run_until_parked();
    // Live starring asks Slack through `stars.add` / `stars.remove`, never a move into Starred
    // (Slack refuses those with `cannot_modify_special_sections`).
    assert_eq!(
        moves.borrow().as_slice(),
        [
            format!("star:{}:true", ch0.as_str()),
            format!("star:{}:false", ch0.as_str()),
            format!("star:{}:false", ch0.as_str()),
            format!("star:{}:true", ch0.as_str()),
            format!("star:{}:false", ch0.as_str()),
            format!("move:{}:None->Some(\"S_TEAM\")", ch0.as_str()),
            format!("star:{}:true", ch0.as_str()),
            format!("star:{}:false", ch0.as_str()),
        ]
    );
}

#[gpui::test]
fn leaving_pages_clears_the_activity_rail_without_announcing_it(cx: &mut gpui::TestAppContext) {
    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });
    let fx = Arc::new(crate::fixtures::load());
    let ch0 = fx.channels[0].id.clone();

    let mounted = std::rc::Rc::new(std::cell::RefCell::new(None));
    let slot = mounted.clone();
    let init_sel = ch0.clone();
    let fx_in = fx.clone();
    let (_root, vcx) = cx.add_window_view(move |window, cx| {
        let entity = Sidebar::new(fx_in, init_sel, window, cx);
        *slot.borrow_mut() = Some(entity.clone());
        gpui_kit::component::Root::new(entity, window, cx)
    });
    let sidebar = mounted.borrow_mut().take().expect("mounted Sidebar");

    let left = std::rc::Rc::new(std::cell::RefCell::new(0u32));
    let counter = left.clone();
    vcx.update(|_, cx| {
        cx.subscribe(&sidebar, move |_, ev, _| {
            if matches!(ev, SidebarEvent::LeftActivity) {
                *counter.borrow_mut() += 1;
            }
        })
        .detach();
    });
    vcx.update(|_, cx| {
        sidebar.update(cx, |s, cx| s.show_nav(NavItem::Activity, cx));
        sidebar.update(cx, |s, cx| s.leave_pages(cx));
    });
    vcx.run_until_parked();
    vcx.update(|_, cx| {
        assert_eq!(sidebar.read(cx).active_nav(), NavItem::Home);
        assert_eq!(
            *left.borrow(),
            0,
            "leave_pages must not announce LeftActivity"
        );
        sidebar.update(cx, |s, cx| s.show_nav(NavItem::Activity, cx));
        sidebar.update(cx, |s, cx| s.show_nav(NavItem::Home, cx));
    });
    vcx.run_until_parked();
    assert_eq!(
        *left.borrow(),
        1,
        "show_nav away from Activity still emits LeftActivity"
    );
}

#[gpui::test]
fn live_toggle_star_without_stars_section_emits_set_starred(cx: &mut gpui::TestAppContext) {
    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });
    let mut fx = crate::fixtures::load();
    fx.sample = false;
    fx.sections.clear();
    let ch0 = fx.channels[0].id.clone();
    let fx = Arc::new(fx);

    let mounted = std::rc::Rc::new(std::cell::RefCell::new(None));
    let slot = mounted.clone();
    let ch_in = ch0.clone();
    let (_root, vcx) = cx.add_window_view(move |window, cx| {
        let entity = Sidebar::new(fx, ch_in, window, cx);
        *slot.borrow_mut() = Some(entity.clone());
        gpui_kit::component::Root::new(entity, window, cx)
    });
    let sidebar = mounted.borrow_mut().take().expect("mounted Sidebar");

    let emitted: std::rc::Rc<std::cell::RefCell<Vec<(ChannelId, bool)>>> =
        std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let emitted_sub = emitted.clone();
    vcx.update(|_, cx| {
        cx.subscribe(&sidebar, move |_, ev, _| {
            if let SidebarEvent::SetStarred { channel, starred } = ev {
                emitted_sub.borrow_mut().push((channel.clone(), *starred));
            }
        })
        .detach();
    });

    vcx.update(|_, cx| {
        sidebar.update(cx, |s, cx| {
            s.toggle_star(ch0.clone(), cx);
            assert!(s.is_starred(&ch0));
            assert!(s.local_starred.contains(&ch0));
            s.toggle_star(ch0.clone(), cx);
            assert!(!s.is_starred(&ch0));
            assert!(!s.local_starred.contains(&ch0));
        });
    });
    vcx.run_until_parked();
    assert_eq!(
        emitted.borrow().as_slice(),
        &[(ch0.clone(), true), (ch0, false)],
        "live workspace without a Stars section must still emit SetStarred"
    );
}

#[gpui::test]
fn badge_count_sums_live_unread_dm_messages_from_dm_count(cx: &mut gpui::TestAppContext) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });
    let mut fx = crate::fixtures::load();
    fx.sample = false;
    fx.messages.clear();
    fx.counts.clear();
    let selected = fx.channels[0].id.clone();
    let dm = fx.dms[0].id.clone();
    fx.counts.insert(
        dm.clone(),
        slackless_core::api::ConversationCounts {
            id: dm,
            has_unreads: true,
            dm_count: 5,
            ..Default::default()
        },
    );
    let fx = Arc::new(fx);

    let mounted = std::rc::Rc::new(std::cell::RefCell::new(None));
    let slot = mounted.clone();
    let (_root, vcx) = cx.add_window_view(move |window, cx| {
        let entity = Sidebar::new(fx, selected, window, cx);
        *slot.borrow_mut() = Some(entity.clone());
        gpui_kit::component::Root::new(entity, window, cx)
    });
    let sidebar = mounted.borrow_mut().take().expect("mounted Sidebar");
    sidebar.read_with(vcx, |s, _| {
        assert!(
            s.badge_count() >= 5,
            "badge_count must reflect live dm_count=5, got {}",
            s.badge_count()
        );
        assert_eq!(s.badge_count(), 5);
    });
}

#[gpui::test]
fn rail_unread_dots_cache_hits_and_invalidates_on_state_changes(cx: &mut gpui::TestAppContext) {
    use slackless_core::api::ConversationCounts;

    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });
    let mut fx = crate::fixtures::load();
    fx.sample = false;
    fx.messages.clear();
    fx.counts.clear();
    fx.notify_levels.clear();
    let ch0 = fx.channels[0].id.clone();
    let ch1 = fx.channels[1].id.clone();
    let dm0 = fx.dms[0].id.clone();
    fx.counts.insert(
        ch1.clone(),
        ConversationCounts {
            id: ch1.clone(),
            has_unreads: true,
            ..Default::default()
        },
    );
    fx.counts.insert(
        dm0.clone(),
        ConversationCounts {
            id: dm0.clone(),
            has_unreads: true,
            dm_count: 1,
            ..Default::default()
        },
    );
    let fx = Arc::new(fx);

    let mounted = std::rc::Rc::new(std::cell::RefCell::new(None));
    let slot = mounted.clone();
    let init_sel = ch0.clone();
    let (_root, vcx) = cx.add_window_view(move |window, cx| {
        let entity = Sidebar::new(fx, init_sel, window, cx);
        *slot.borrow_mut() = Some(entity.clone());
        gpui_kit::component::Root::new(entity, window, cx)
    });
    let sidebar = mounted.borrow_mut().take().expect("mounted Sidebar");

    sidebar.read_with(vcx, |s, _| {
        assert_eq!(s.rail_unread_dots(), (true, true));
        assert_eq!(s.rail_dots_cache.get(), Some((s.unread_rev, true, true)));
        // Repeated calls reuse the cached entry at the same revision.
        assert_eq!(s.rail_unread_dots(), (true, true));
    });

    // Marking the unread channel read bumps `unread_rev` and refreshes `home_dot` to false.
    sidebar.update(vcx, |s, cx| s.mark_read(ch1.clone(), cx));
    sidebar.read_with(vcx, |s, _| {
        assert_eq!(s.rail_unread_dots(), (false, true));
        assert_eq!(s.rail_dots_cache.get(), Some((s.unread_rev, false, true)));
    });

    // Marking the channel unread again restores `home_dot`.
    sidebar.update(vcx, |s, cx| s.mark_unread(&ch1, cx));
    sidebar.read_with(vcx, |s, _| {
        assert_eq!(s.rail_unread_dots(), (true, true));
    });

    // Selecting the unread DM clears `dm_dot`.
    sidebar.update(vcx, |s, cx| s.set_selected(dm0.clone(), cx));
    sidebar.read_with(vcx, |s, _| {
        assert_eq!(s.rail_unread_dots(), (true, false));
    });
}

#[gpui::test]
fn default_home_prefs_sorts_dms_by_recency_and_channels_alphabetically(
    cx: &mut gpui::TestAppContext,
) {
    use slackless_core::api::ConversationCounts;
    use slackless_core::types::{Ts, User};

    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });
    let mut fx = crate::fixtures::load();
    fx.sample = false;
    fx.messages.clear();
    fx.counts.clear();
    fx.notify_levels.clear();
    let me = fx.self_user.clone();

    let u_alice = UserId::from("U0P19_ALICE");
    let u_zoe = UserId::from("U0P19_ZOE");
    fx.users_mut().extend([
        User {
            id: u_alice.clone(),
            name: "alice".into(),
            real_name: Some("Alice".into()),
            ..Default::default()
        },
        User {
            id: u_zoe.clone(),
            name: "zoe".into(),
            real_name: Some("Zoe".into()),
            ..Default::default()
        },
    ]);

    let ch_zebra = Conversation {
        id: ChannelId::from("C0P19_ZEBRA"),
        name: Some("zebra".into()),
        is_channel: true,
        ..Default::default()
    };
    let ch_alpha = Conversation {
        id: ChannelId::from("C0P19_ALPHA"),
        name: Some("alpha".into()),
        is_channel: true,
        ..Default::default()
    };
    let dm_alice_old = Conversation {
        id: ChannelId::from("D0P19_ALICE"),
        is_im: true,
        is_open: true,
        user: Some(u_alice),
        ..Default::default()
    };
    let dm_zoe_new = Conversation {
        id: ChannelId::from("D0P19_ZOE"),
        is_im: true,
        is_open: true,
        user: Some(u_zoe),
        ..Default::default()
    };
    let dm_own_uncounted = Conversation {
        id: ChannelId::from("D0P19_OWN"),
        is_im: true,
        is_open: true,
        user: Some(me),
        ..Default::default()
    };

    // Give zebra a NEWER timestamp than alpha: Channels must still sort A-Z under default prefs.
    // Give Zoe a NEWER timestamp than Alice: DMs must sort newest-first under default prefs.
    for (id, ts) in [
        (&ch_zebra.id, "1700000900.000000"),
        (&ch_alpha.id, "1700000100.000000"),
        (&dm_zoe_new.id, "1700000800.000000"),
        (&dm_alice_old.id, "1700000200.000000"),
    ] {
        fx.counts.insert(
            id.clone(),
            ConversationCounts {
                id: id.clone(),
                latest: Some(Ts::from(ts)),
                ..Default::default()
            },
        );
    }

    fx.channels = vec![ch_zebra.clone(), ch_alpha.clone()];
    fx.dms = vec![
        dm_own_uncounted.clone(),
        dm_alice_old.clone(),
        dm_zoe_new.clone(),
    ];
    fx.sections = vec![
        ChannelSection {
            id: "S_CHANNELS".into(),
            name: "Channels".into(),
            kind: SectionKind::Channels,
            emoji: String::new(),
            next_id: None,
            channel_ids: Vec::new(),
        },
        ChannelSection {
            id: "S_DMS".into(),
            name: "Direct messages".into(),
            kind: SectionKind::DirectMessages,
            emoji: String::new(),
            next_id: None,
            channel_ids: Vec::new(),
        },
    ];

    let selected = ch_alpha.id.clone();
    let fx = Arc::new(fx);
    let mounted = std::rc::Rc::new(std::cell::RefCell::new(None));
    let slot = mounted.clone();
    let (_root, vcx) = cx.add_window_view(move |window, cx| {
        let entity = Sidebar::new(fx, selected, window, cx);
        *slot.borrow_mut() = Some(entity.clone());
        gpui_kit::component::Root::new(entity, window, cx)
    });
    let sidebar = mounted.borrow_mut().take().expect("mounted Sidebar");

    sidebar.read_with(vcx, |s, _| {
        assert_eq!(s.home_prefs.sort, 0, "default HomePrefs sort is 0");

        let mut ch_rows: Vec<&Conversation> = vec![&ch_zebra, &ch_alpha];
        s.sort_section_rows(&SharedString::from("S_CHANNELS"), false, &mut ch_rows, None);
        let ch_order: Vec<&str> = ch_rows.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(
            ch_order,
            ["C0P19_ALPHA", "C0P19_ZEBRA"],
            "Channels must sort A-Z by default"
        );

        let mut dm_rows: Vec<&Conversation> = vec![&dm_own_uncounted, &dm_alice_old, &dm_zoe_new];
        s.sort_section_rows(&SharedString::from("S_DMS"), true, &mut dm_rows, None);
        let dm_order: Vec<&str> = dm_rows.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(
            dm_order,
            ["D0P19_ZOE", "D0P19_ALICE", "D0P19_OWN"],
            "DMs must sort newest-first by default with uncounted own DM last"
        );

        let dm_menu = s.section_menu_input(
            SharedString::from("S_DMS"),
            Some("S_DMS"),
            "Direct messages".into(),
            &[dm_zoe_new.id.clone(), dm_alice_old.id.clone()],
        );
        assert_eq!(
            dm_menu.sort,
            SectionSort::Recency,
            "server DirectMessages section menu must report Recency by default"
        );

        let fallback_dm_menu = s.section_menu_input(
            SharedString::from("dms"),
            None,
            "Direct messages".into(),
            std::slice::from_ref(&dm_zoe_new.id),
        );
        assert_eq!(
            fallback_dm_menu.sort,
            SectionSort::Recency,
            "built-in dms section menu must report Recency by default"
        );

        let ch_menu = s.section_menu_input(
            SharedString::from("S_CHANNELS"),
            Some("S_CHANNELS"),
            "Channels".into(),
            &[ch_alpha.id.clone(), ch_zebra.id.clone()],
        );
        assert_eq!(
            ch_menu.sort,
            SectionSort::Alpha,
            "Channels section menu must report Alpha by default"
        );
    });

    // Global Home sort == 2 (Priority) must be reflected by `section_menu_input` unless overridden.
    sidebar.update(vcx, |s, cx| {
        s.set_home_prefs(
            HomePrefs {
                sort: 2,
                ..Default::default()
            },
            cx,
        );
        s.set_section_sort(SharedString::from("S_DMS"), SectionSort::Alpha, cx);
    });
    sidebar.read_with(vcx, |s, _| {
        let ch_menu = s.section_menu_input(
            SharedString::from("S_CHANNELS"),
            Some("S_CHANNELS"),
            "Channels".into(),
            &[],
        );
        assert_eq!(ch_menu.sort, SectionSort::Priority);
        let dm_menu = s.section_menu_input(
            SharedString::from("S_DMS"),
            Some("S_DMS"),
            "Direct messages".into(),
            &[],
        );
        assert_eq!(
            dm_menu.sort,
            SectionSort::Alpha,
            "per-section override must take precedence over global Priority"
        );
    });
}

#[gpui::test]
fn step_section_follows_rendered_visual_order_across_starred_custom_private_and_dms(
    cx: &mut gpui::TestAppContext,
) {
    use slackless_core::api::ConversationCounts;
    use slackless_core::types::{Ts, User};

    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });

    let mut fx = crate::fixtures::load();
    fx.sample = false;
    fx.messages.clear();
    fx.counts.clear();
    fx.notify_levels.clear();
    fx.collapsed_sections.clear();

    let u_old = UserId::from("U0P110_OLD");
    let u_new = UserId::from("U0P110_NEW");
    fx.users_mut().extend([
        User {
            id: u_old.clone(),
            name: "amy".into(),
            real_name: Some("Amy".into()),
            ..Default::default()
        },
        User {
            id: u_new.clone(),
            name: "zara".into(),
            real_name: Some("Zara".into()),
            ..Default::default()
        },
    ]);

    let mk_ch = |id: &str, name: &str, is_private: bool| Conversation {
        id: ChannelId::from(id),
        name: Some(name.into()),
        is_channel: !is_private,
        is_group: is_private,
        is_private,
        ..Default::default()
    };
    let c_star = mk_ch("C0STAR", "starred-top", false);
    let c_custom_z = mk_ch("C0CUST_Z", "zulu", false);
    let c_custom_a = mk_ch("C0CUST_A", "alpha", false);
    let c_pub_b = mk_ch("C0PUB_B", "beta", false);
    let c_pub_a = mk_ch("C0PUB_A", "aardvark", false);
    let c_priv_z = mk_ch("C0PRIV_Z", "secret-z", true);
    let c_priv_a = mk_ch("C0PRIV_A", "secret-a", true);
    let d_old = Conversation {
        id: ChannelId::from("D0OLD"),
        is_im: true,
        is_open: true,
        user: Some(u_old),
        ..Default::default()
    };
    let d_new = Conversation {
        id: ChannelId::from("D0NEW"),
        is_im: true,
        is_open: true,
        user: Some(u_new),
        ..Default::default()
    };

    fx.counts.insert(
        d_old.id.clone(),
        ConversationCounts {
            id: d_old.id.clone(),
            latest: Some(Ts::from("1700000100.000000")),
            ..Default::default()
        },
    );
    fx.counts.insert(
        d_new.id.clone(),
        ConversationCounts {
            id: d_new.id.clone(),
            latest: Some(Ts::from("1700000900.000000")),
            ..Default::default()
        },
    );

    fx.channels = vec![
        c_star.clone(),
        c_custom_z.clone(),
        c_custom_a.clone(),
        c_pub_b.clone(),
        c_pub_a.clone(),
        c_priv_z.clone(),
        c_priv_a.clone(),
    ];
    fx.dms = vec![d_old.clone(), d_new.clone()];
    // Custom section lists `zulu` before `alpha` in raw `channel_ids`, so Alpha sorting puts
    // `C0CUST_A` visually first!
    fx.sections = vec![
        ChannelSection {
            id: "S_CUSTOM".into(),
            name: "Team".into(),
            kind: SectionKind::Standard,
            emoji: String::new(),
            next_id: None,
            channel_ids: vec![c_custom_z.id.clone(), c_custom_a.id.clone()],
        },
        ChannelSection {
            id: "S_CHANNELS".into(),
            name: "Channels".into(),
            kind: SectionKind::Channels,
            emoji: String::new(),
            next_id: None,
            channel_ids: Vec::new(),
        },
        ChannelSection {
            id: "S_DMS".into(),
            name: "Direct messages".into(),
            kind: SectionKind::DirectMessages,
            emoji: String::new(),
            next_id: None,
            channel_ids: Vec::new(),
        },
    ];

    let selected = c_star.id.clone();
    let fx = Arc::new(fx);
    let mounted = std::rc::Rc::new(std::cell::RefCell::new(None));
    let slot = mounted.clone();
    let (_root, vcx) = cx.add_window_view(move |window, cx| {
        let entity = Sidebar::new(fx, selected, window, cx);
        *slot.borrow_mut() = Some(entity.clone());
        gpui_kit::component::Root::new(entity, window, cx)
    });
    let sidebar = mounted.borrow_mut().take().expect("mounted Sidebar");

    sidebar.update(vcx, |s, cx| {
        s.local_starred.insert(c_star.id.clone());
        s.set_home_prefs(
            HomePrefs {
                separate_private: true,
                ..Default::default()
            },
            cx,
        );
    });
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });

    let expected_heads = vec![
        c_star.id.clone(),
        c_custom_a.id.clone(),
        c_pub_a.id.clone(),
        c_priv_a.id.clone(),
        d_new.id.clone(),
    ];

    sidebar.read_with(vcx, |s, _| {
        assert_eq!(
            *s.section_heads.borrow(),
            expected_heads,
            "rendered section heads must match visual order across Starred, custom, Channels, Private channels, and DMs"
        );

        // Forward stepping visits every section's visually first row and wraps cleanly.
        let mut cur = expected_heads[0].clone();
        let mut forward_visited = Vec::new();
        for _ in 0..expected_heads.len() {
            cur = s
                .step_section(&cur, true)
                .expect("forward step_section must find next section head");
            forward_visited.push(cur.clone());
        }
        let expected_forward = vec![
            c_custom_a.id.clone(),
            c_pub_a.id.clone(),
            c_priv_a.id.clone(),
            d_new.id.clone(),
            c_star.id.clone(),
        ];
        assert_eq!(forward_visited, expected_forward);

        // Backward stepping visits every section's visually first row in exact reverse order.
        let mut cur = expected_heads[0].clone();
        let mut backward_visited = Vec::new();
        for _ in 0..expected_heads.len() {
            cur = s
                .step_section(&cur, false)
                .expect("backward step_section must find previous section head");
            backward_visited.push(cur.clone());
        }
        let expected_backward = vec![
            d_new.id.clone(),
            c_priv_a.id.clone(),
            c_pub_a.id.clone(),
            c_custom_a.id.clone(),
            c_star.id.clone(),
        ];
        assert_eq!(backward_visited, expected_backward);

        // Stepping from a non-head row inside the custom section (`c_custom_z`).
        assert_eq!(
            s.step_section(&c_custom_z.id, true),
            Some(c_pub_a.id.clone()),
            "forward from non-head custom row jumps to next section's head"
        );
        assert_eq!(
            s.step_section(&c_custom_z.id, false),
            Some(c_custom_a.id.clone()),
            "backward from non-head custom row jumps to current section's visually first row"
        );
    });
}

#[gpui::test]
fn explicit_mark_unread_and_non_conversation_views_do_not_suppress_selected(
    cx: &mut gpui::TestAppContext,
) {
    use slackless_core::api::ConversationCounts;

    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });
    let mut fx = crate::fixtures::load();
    fx.sample = false;
    fx.messages.clear();
    fx.counts.clear();
    let ch0 = fx.channels[0].id.clone();
    fx.counts.insert(
        ch0.clone(),
        ConversationCounts {
            id: ch0.clone(),
            has_unreads: true,
            mention_count: 2,
            ..Default::default()
        },
    );
    let fx = Arc::new(fx);

    let mounted = std::rc::Rc::new(std::cell::RefCell::new(None));
    let slot = mounted.clone();
    let init_fx = fx.clone();
    let init_sel = ch0.clone();
    let (_root, vcx) = cx.add_window_view(move |window, cx| {
        let entity = Sidebar::new(init_fx, init_sel, window, cx);
        *slot.borrow_mut() = Some(entity.clone());
        gpui_kit::component::Root::new(entity, window, cx)
    });
    let sidebar = mounted.borrow_mut().take().expect("mounted Sidebar");

    // While actively showing `ch0`, its unread count is suppressed.
    sidebar.read_with(vcx, |s, _| {
        let conv = fx.conversation(&ch0).unwrap();
        assert_eq!(s.unread_in(conv, None), Unread::default());
        assert!(!s.unread_ids().contains(&ch0));
    });

    // (a) Explicitly marking the currently open channel unread turns it unread & adds it to `unread_ids()`.
    sidebar.update(vcx, |s, cx| s.mark_unread(&ch0, cx));
    sidebar.read_with(vcx, |s, _| {
        let conv = fx.conversation(&ch0).unwrap();
        assert_eq!(
            s.unread_in(conv, None),
            Unread {
                count: 1,
                mentions: 2,
            }
        );
        assert!(s.unread_ids().contains(&ch0));
    });

    // Re-selecting clears `explicit_unread` and suppresses `ch0` again.
    sidebar.update(vcx, |s, cx| s.select_row(ch0.clone(), cx));
    sidebar.read_with(vcx, |s, _| {
        let conv = fx.conversation(&ch0).unwrap();
        assert_eq!(s.unread_in(conv, None), Unread::default());
        assert!(!s.unread_ids().contains(&ch0));
    });

    // Marking unread then switching workspaces clears `explicit_unread`.
    sidebar.update(vcx, |s, cx| {
        s.mark_unread(&ch0, cx);
        s.set_workspace(1, cx);
    });
    sidebar.read_with(vcx, |s, _| {
        assert!(!s.explicit_unread.contains(&ch0));
        let conv = fx.conversation(&ch0).unwrap();
        assert_eq!(s.unread_in(conv, None), Unread::default());
    });

    // (b) While viewing `HomePage::Unreads` or `NavItem::Activity`, `self.selected` is NOT suppressed.
    sidebar.update(vcx, |s, cx| s.set_home_page(Some(HomePage::Unreads), cx));
    sidebar.read_with(vcx, |s, _| {
        let conv = fx.conversation(&ch0).unwrap();
        assert_eq!(s.unread_in(conv, None).count, 1);
        assert!(s.unread_ids().contains(&ch0));
    });

    sidebar.update(vcx, |s, cx| {
        s.set_home_page(None, cx);
        s.show_nav(NavItem::Activity, cx);
    });
    sidebar.read_with(vcx, |s, _| {
        let conv = fx.conversation(&ch0).unwrap();
        assert_eq!(s.unread_in(conv, None).count, 1);
        assert!(s.unread_ids().contains(&ch0));
    });

    // Returning to Home with no HomePage active suppresses `self.selected` again.
    sidebar.update(vcx, |s, cx| s.show_nav(NavItem::Home, cx));
    sidebar.read_with(vcx, |s, _| {
        let conv = fx.conversation(&ch0).unwrap();
        assert_eq!(s.unread_in(conv, None), Unread::default());
    });
}

#[gpui::test]
fn unreads_section_renders_unread_conversations_once_without_duplicate_unread_markers(
    cx: &mut gpui::TestAppContext,
) {
    use slackless_core::api::ConversationCounts;

    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });
    let base = crate::fixtures::load();
    let ch_selected = base.channels[0].id.clone();
    let ch_unread_custom = base.channels[1].id.clone();
    let ch_unread_plain = base.channels[2].id.clone();
    let dm_unread = base.dms[0].id.clone();
    let vip_handle = base.dms[0]
        .user
        .as_ref()
        .and_then(|u| base.user(u))
        .map(|u| u.name.clone())
        .expect("vip handle");
    drop(base);

    let build_fx = |with_sections: bool| {
        let mut fx = crate::fixtures::load();
        fx.sample = false;
        fx.messages.clear();
        fx.counts.clear();
        fx.notify_levels.clear();
        for id in [&ch_unread_custom, &ch_unread_plain, &dm_unread] {
            fx.counts.insert(
                id.clone(),
                ConversationCounts {
                    id: id.clone(),
                    has_unreads: true,
                    mention_count: 1,
                    ..Default::default()
                },
            );
        }
        fx.sections = if with_sections {
            vec![
                ChannelSection {
                    id: "S_STARS".into(),
                    name: "Starred".into(),
                    kind: SectionKind::Stars,
                    emoji: String::new(),
                    next_id: None,
                    channel_ids: vec![ch_unread_plain.clone()],
                },
                ChannelSection {
                    id: "S_CUSTOM".into(),
                    name: "Custom".into(),
                    kind: SectionKind::Standard,
                    emoji: String::new(),
                    next_id: None,
                    channel_ids: vec![ch_unread_custom.clone()],
                },
                ChannelSection {
                    id: "S_CHANNELS".into(),
                    name: "Channels".into(),
                    kind: SectionKind::Channels,
                    emoji: String::new(),
                    next_id: None,
                    channel_ids: Vec::new(),
                },
                ChannelSection {
                    id: "S_DMS".into(),
                    name: "Direct messages".into(),
                    kind: SectionKind::DirectMessages,
                    emoji: String::new(),
                    next_id: None,
                    channel_ids: Vec::new(),
                },
            ]
        } else {
            Vec::new()
        };
        Arc::new(fx)
    };
    let fx = build_fx(true);

    let mounted = std::rc::Rc::new(std::cell::RefCell::new(None));
    let slot = mounted.clone();
    let init_fx = fx.clone();
    let init_sel = ch_selected.clone();
    let (_root, vcx) = cx.add_window_view(move |window, cx| {
        let entity = Sidebar::new(init_fx, init_sel, window, cx);
        *slot.borrow_mut() = Some(entity.clone());
        gpui_kit::component::Root::new(entity, window, cx)
    });
    let sidebar = mounted.borrow_mut().take().expect("mounted Sidebar");

    // 1. Server-sections path + VIPs + Stars + Custom: each unread appears once (only in Unreads).
    sidebar.update(vcx, |s, cx| {
        s.set_vip_users(vip_handle.clone(), cx);
        s.set_home_prefs(
            HomePrefs {
                unreads_section: true,
                ..Default::default()
            },
            cx,
        );
        let children = s.section_list(None, cx);
        let unread_child_count = children
            .iter()
            .filter(|(_, kind)| matches!(kind, ListChild::Unread(_)))
            .count();
        assert_eq!(
            unread_child_count, 3,
            "each of the 3 unread conversations must emit ListChild::Unread exactly once"
        );
        // Starred section had only `ch_unread_plain` so it is omitted; VIPs had only `dm_unread` so it is omitted.
        // Under default HomePrefs (`sort: 0` = Alpha), `"home-unreads-section"` sorts `D0ALICE` ("alice lind")
        // ahead of `C0ENG` ("engineering") and `C0RANDOM` ("random").
        let heads = s.section_heads.borrow();
        assert_eq!(heads.first(), Some(&dm_unread));
        assert!(
            !heads.iter().skip(1).any(|id| {
                *id == ch_unread_custom || *id == ch_unread_plain || *id == dm_unread
            }),
            "unread conversations must not appear as heads of lower sections"
        );
    });

    // 2. Default (`sections.is_empty()`) path: same guarantee with `local_starred` + Channels + DMs.
    let fx_no_sections = build_fx(false);
    sidebar.update(vcx, |s, cx| {
        s.set_fixtures(fx_no_sections, cx);
        s.local_starred.insert(ch_unread_plain.clone());
        let children = s.section_list(None, cx);
        let unread_child_count = children
            .iter()
            .filter(|(_, kind)| matches!(kind, ListChild::Unread(_)))
            .count();
        assert_eq!(
            unread_child_count, 3,
            "default sections path must emit ListChild::Unread once per unread conversation"
        );
    });
}

#[gpui::test]
fn pending_star_optimistic_move_and_external_connect_section_routing(
    cx: &mut gpui::TestAppContext,
) {
    use slackless_core::types::TeamId;

    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });
    let mut fx = crate::fixtures::load();
    fx.sample = false;
    fx.messages.clear();
    fx.counts.clear();
    fx.notify_levels.clear();
    let ch_selected = fx.channels[0].id.clone();
    let ch_to_star = fx.channels[1].id.clone();
    let ch_already_starred = fx.channels[2].id.clone();

    // A Slack Connect channel where `is_ext_shared` is false but `connected_team_ids` is non-empty.
    let ch_connect_id = ChannelId::from("C0EXT_CONNECT_TEST");
    let ch_connect = Conversation {
        id: ch_connect_id.clone(),
        name: Some("partner-bridge".into()),
        is_channel: true,
        is_ext_shared: false,
        connected_team_ids: vec![TeamId::from("T0PARTNER")],
        ..Default::default()
    };
    assert!(ch_connect.is_external_connect());
    fx.channels = vec![
        fx.channels[0].clone(),
        fx.channels[1].clone(),
        fx.channels[2].clone(),
        ch_connect,
    ];
    fx.dms.clear();
    fx.sections = vec![
        ChannelSection {
            id: "S_STARS".into(),
            name: "Starred".into(),
            kind: SectionKind::Stars,
            emoji: String::new(),
            next_id: None,
            channel_ids: vec![ch_already_starred.clone()],
        },
        ChannelSection {
            id: "S_CHANNELS".into(),
            name: "Channels".into(),
            kind: SectionKind::Channels,
            emoji: String::new(),
            next_id: None,
            channel_ids: Vec::new(),
        },
        ChannelSection {
            id: "S_CONNECT".into(),
            name: "Slack Connect".into(),
            kind: SectionKind::SlackConnect,
            emoji: String::new(),
            next_id: None,
            channel_ids: Vec::new(),
        },
    ];
    let fx = Arc::new(fx);

    let mounted = std::rc::Rc::new(std::cell::RefCell::new(None));
    let slot = mounted.clone();
    let init_fx = fx.clone();
    let init_sel = ch_selected.clone();
    let (_root, vcx) = cx.add_window_view(move |window, cx| {
        let entity = Sidebar::new(init_fx, init_sel, window, cx);
        *slot.borrow_mut() = Some(entity.clone());
        gpui_kit::component::Root::new(entity, window, cx)
    });
    let sidebar = mounted.borrow_mut().take().expect("mounted Sidebar");

    sidebar.update(vcx, |s, cx| {
        // Channel in server Stars section exposes `from = Some(("S_STARS", "Starred"))`.
        let menu_input = s
            .channel_menu_input(&ch_already_starred, Some("S_STARS"))
            .expect("menu input for starred channel");
        assert_eq!(
            menu_input.from,
            Some(("S_STARS".to_owned(), "Starred".to_owned()))
        );

        // Before toggling: Stars has `ch_already_starred`, SlackConnect has `ch_connect_id`.
        let _ = s.section_list(None, cx);
        let heads = s.section_heads.borrow().clone();
        assert_eq!(
            heads.last(),
            Some(&ch_connect_id),
            "is_external_connect() channel must route into SectionKind::SlackConnect"
        );
        assert_eq!(heads.first(), Some(&ch_already_starred));

        // Optimistically unstar `ch_already_starred` and star `ch_to_star` before Slack answers.
        s.toggle_star(ch_already_starred.clone(), cx);
        s.toggle_star(ch_to_star.clone(), cx);
        let _ = s.section_list(None, cx);
        let heads_after = s.section_heads.borrow().clone();
        assert_eq!(
            heads_after.first(),
            Some(&ch_to_star),
            "pending_star(true) must optimistically place channel into server Stars section"
        );
        // `ch_already_starred` moved back out of Stars into Channels (no longer the Stars head).
        let rows_after: Vec<ChannelId> = s.rows.borrow().iter().map(|(id, _)| id.clone()).collect();
        assert_eq!(rows_after[0], ch_to_star);
        assert!(rows_after[1..].contains(&ch_already_starred));
        assert_eq!(heads_after.last(), Some(&ch_connect_id));
    });
}

#[gpui::test]
fn workspace_header_handles_oob_active_workspace_with_one_or_zero_workspaces(
    cx: &mut gpui::TestAppContext,
) {
    use slackless_core::types::{Team, TeamId};

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });

    // 1-workspace fixtures rendered with out-of-bounds `active_workspace = 1`.
    let mut fx_one = crate::fixtures::load();
    let only_team = Team {
        id: TeamId::from("T0ONLY"),
        name: "Only Workspace".into(),
        ..Default::default()
    };
    fx_one.teams = vec![only_team.clone()];
    fx_one.set_rail_workspaces(vec![only_team]);
    let ch0 = fx_one.channels[0].id.clone();

    let slot = std::rc::Rc::new(std::cell::RefCell::new(None));
    let slot_in = slot.clone();
    let fx_one = Arc::new(fx_one);
    let sel = ch0.clone();
    let (_root, vcx) = cx.add_window_view(move |window, cx| {
        let entity = Sidebar::new(fx_one, sel, window, cx);
        *slot_in.borrow_mut() = Some(entity.clone());
        gpui_kit::component::Root::new(entity, window, cx)
    });
    let sidebar = slot.borrow_mut().take().expect("mounted Sidebar");

    vcx.update(|window, cx| {
        sidebar.update(cx, |s, cx| s.set_workspace(1, cx));
        let _ = window.draw(cx);
    });

    // 0-workspace fixtures (empty rail_workspaces and empty teams) with `active_workspace = 1`.
    let mut fx_zero = crate::fixtures::load();
    fx_zero.teams.clear();
    fx_zero.set_rail_workspaces(Vec::new());
    let fx_zero = Arc::new(fx_zero);
    vcx.update(|window, cx| {
        sidebar.update(cx, |s, cx| {
            s.set_fixtures(fx_zero, cx);
            s.set_workspace(1, cx);
        });
        let _ = window.draw(cx);
    });
}

#[gpui::test]
fn section_collapse_persists_in_section_prefs_and_merges_remote_deltas(
    cx: &mut gpui::TestAppContext,
) {
    use std::cell::RefCell;
    use std::rc::Rc;

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });

    let mut fx = crate::fixtures::load();
    fx.collapsed_sections = HashSet::from(["S_REMOTE_OLD".to_owned()]);
    let ch0 = fx.channels[0].id.clone();
    let fx = Arc::new(fx);

    let prefs_changed = Rc::new(RefCell::new(0usize));
    let prefs_sub = prefs_changed.clone();
    let slot = Rc::new(RefCell::new(None));
    let slot_in = slot.clone();
    let sel = ch0.clone();
    let (_root, vcx) = cx.add_window_view(move |window, cx| {
        let entity = Sidebar::new(fx, sel, window, cx);
        cx.subscribe(&entity, move |_, _, event: &SidebarEvent, _| {
            if matches!(event, SidebarEvent::SectionPrefsChanged) {
                *prefs_sub.borrow_mut() += 1;
            }
        })
        .detach();
        *slot_in.borrow_mut() = Some(entity.clone());
        gpui_kit::component::Root::new(entity, window, cx)
    });
    let sidebar = slot.borrow_mut().take().expect("mounted Sidebar");

    sidebar.update(vcx, |s, cx| {
        // Local toggle collapses "channels" and emits SectionPrefsChanged.
        s.toggle_section_collapsed(SharedString::from("channels"), cx);
        assert!(s.collapsed.contains("channels"));
        assert!(s.collapsed.contains("S_REMOTE_OLD"));
    });
    vcx.run_until_parked();
    assert_eq!(*prefs_changed.borrow(), 1);

    sidebar.update(vcx, |s, cx| {
        // Export -> legacy restore -> explicit clear -> restore round-trips collapsed sections.
        let exported = s.export_section_prefs();
        let exported_collapsed = exported
            .collapsed
            .as_ref()
            .expect("export_section_prefs must populate Some(collapsed)");
        assert!(exported_collapsed.contains("channels"));
        assert!(exported_collapsed.contains("S_REMOTE_OLD"));

        // Legacy pre-Wave-10 JSON without `"collapsed"` preserves existing collapsed sections.
        let legacy: crate::bridge::SectionPrefs =
            serde_json::from_str(r#"{"filters":{"channels":"Unreads"},"sorts":{}}"#)
                .expect("legacy section prefs json");
        assert_eq!(legacy.collapsed, None);
        s.restore_section_prefs(legacy, cx);
        assert!(
            s.collapsed.contains("S_REMOTE_OLD"),
            "legacy SectionPrefs without collapsed key must preserve Slack-synced collapsed_sections"
        );
        assert!(s.collapsed.contains("channels"));

        // Explicit empty `Some(HashSet::new())` clears collapsed; restoring `exported` brings them back.
        s.restore_section_prefs(
            crate::bridge::SectionPrefs {
                collapsed: Some(HashSet::new()),
                ..Default::default()
            },
            cx,
        );
        assert!(s.collapsed.is_empty());
        s.restore_section_prefs(exported, cx);
        assert!(s.collapsed.contains("channels"));
        assert!(s.collapsed.contains("S_REMOTE_OLD"));

        // Remote snapshot removes S_REMOTE_OLD and adds S_REMOTE_NEW without wiping local "channels".
        let mut next = crate::fixtures::load();
        next.collapsed_sections = HashSet::from(["S_REMOTE_NEW".to_owned()]);
        s.set_fixtures(Arc::new(next), cx);
        assert!(
            s.collapsed.contains("channels"),
            "local collapse toggle must survive remote collapsed_sections delta"
        );
        assert!(
            s.collapsed.contains("S_REMOTE_NEW"),
            "remote addition must be merged into collapsed"
        );
        assert!(
            !s.collapsed.contains("S_REMOTE_OLD"),
            "remote removal must be removed from collapsed"
        );
    });
}

#[gpui::test]
fn set_latest_bubbles_older_dm_first_in_recency_and_priority_and_revives_dormant(
    cx: &mut gpui::TestAppContext,
) {
    use slackless_core::api::ConversationCounts;
    use slackless_core::types::{ConversationProperties, Ts};

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });

    let mut fx = crate::fixtures::load();
    fx.messages.clear();
    fx.counts.clear();
    fx.latest.clear();
    let selected = fx.channels[0].id.clone();
    let older_dm = fx.dms[0].id.clone();
    let newer_dm = fx.dms[1].id.clone();
    fx.counts.insert(
        older_dm.clone(),
        ConversationCounts {
            id: older_dm.clone(),
            latest: Some(Ts::from("1700000100.000100")),
            ..Default::default()
        },
    );
    fx.counts.insert(
        newer_dm.clone(),
        ConversationCounts {
            id: newer_dm.clone(),
            latest: Some(Ts::from("1700000200.000100")),
            ..Default::default()
        },
    );
    let mut dormant_props = ConversationProperties::default();
    dormant_props
        .extra
        .insert("is_dormant".to_owned(), serde_json::Value::Bool(true));
    fx.dms[0].properties = Some(dormant_props);
    let dms_snapshot = [fx.dms[0].clone(), fx.dms[1].clone()];

    let fx = Arc::new(fx);
    let slot = std::rc::Rc::new(std::cell::RefCell::new(None));
    let slot_in = slot.clone();
    let (_root, vcx) = cx.add_window_view(move |window, cx| {
        let entity = Sidebar::new(fx, selected, window, cx);
        *slot_in.borrow_mut() = Some(entity.clone());
        gpui_kit::component::Root::new(entity, window, cx)
    });
    let sidebar = slot.borrow_mut().take().expect("mounted Sidebar");

    sidebar.update(vcx, |s, cx| {
        let key = SharedString::from("dms");
        let mut rows: Vec<&Conversation> = dms_snapshot.iter().collect();
        s.sort_section_rows(&key, true, &mut rows, None);
        assert_eq!(rows[0].id, newer_dm);

        // Fresh message on `older_dm` bubbles it ahead of `newer_dm` in Recency and Priority,
        // and revives its dormant flag without waiting for a full snapshot refresh.
        let now_secs = 1_750_000_000i64;
        assert!(s.is_dormant_at(&dms_snapshot[0], now_secs));
        let newest_msg = Message {
            ts: Ts::from(format!("{}.000200", now_secs - 60)),
            text: "just arrived".into(),
            ..Default::default()
        };
        s.set_latest(older_dm.clone(), Some(newest_msg), cx);

        let mut recency_rows: Vec<&Conversation> = dms_snapshot.iter().collect();
        s.sort_section_rows(&key, true, &mut recency_rows, None);
        assert_eq!(
            recency_rows[0].id, older_dm,
            "fresh_latest must bubble older DM first under Recency"
        );

        s.set_section_sort(key.clone(), SectionSort::Priority, cx);
        let mut priority_rows: Vec<&Conversation> = dms_snapshot.iter().collect();
        s.sort_section_rows(&key, true, &mut priority_rows, None);
        assert_eq!(
            priority_rows[0].id, older_dm,
            "fresh_latest must bubble older DM first under Priority"
        );
        assert!(
            !s.is_dormant_at(&dms_snapshot[0], now_secs),
            "fresh_latest inside 30 days must revive dormant conversation"
        );
    });
}

#[gpui::test]
fn sidebar_section_fixes_vip_dedup_optional_sorts_local_star_dnd_and_monotonic_ids(
    cx: &mut gpui::TestAppContext,
) {
    use slackless_core::api::ConversationCounts;
    use slackless_core::types::Ts;

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });

    let mut fx = crate::fixtures::load();
    fx.messages.clear();
    fx.counts.clear();
    fx.latest.clear();
    fx.notify_levels.clear();
    let ch0 = fx.channels[0].id.clone(); // general
    let ch1 = fx.channels[1].id.clone(); // random
    let ch2 = fx.channels[2].id.clone(); // engineering
    let dm0 = fx.dms[0].id.clone(); // Alice
    let dm1 = fx.dms[1].id.clone(); // Bob
    let alice_handle = fx.dms[0]
        .user
        .as_ref()
        .and_then(|u| fx.user(u))
        .map(|u| u.name.clone())
        .expect("alice handle");
    let bob_handle = fx.dms[1]
        .user
        .as_ref()
        .and_then(|u| fx.user(u))
        .map(|u| u.name.clone())
        .expect("bob handle");
    // Give Bob a newer timestamp than Alice so Recency puts Bob first in VIPs.
    fx.counts.insert(
        dm0.clone(),
        ConversationCounts {
            id: dm0.clone(),
            latest: Some(Ts::from("1700000100.000100")),
            ..Default::default()
        },
    );
    fx.counts.insert(
        dm1.clone(),
        ConversationCounts {
            id: dm1.clone(),
            latest: Some(Ts::from("1700000200.000100")),
            ..Default::default()
        },
    );
    // Mark `ch1` ("random") and `ch2` ("engineering") unread so Alpha sorts engineering < random.
    fx.counts.insert(
        ch1.clone(),
        ConversationCounts {
            id: ch1.clone(),
            has_unreads: true,
            ..Default::default()
        },
    );
    fx.counts.insert(
        ch2.clone(),
        ConversationCounts {
            id: ch2.clone(),
            has_unreads: true,
            ..Default::default()
        },
    );
    let fx = Arc::new(fx);

    let slot = std::rc::Rc::new(std::cell::RefCell::new(None));
    let slot_in = slot.clone();
    let sel = ch0.clone();
    let (_root, vcx) = cx.add_window_view(move |window, cx| {
        let entity = Sidebar::new(fx, sel, window, cx);
        *slot_in.borrow_mut() = Some(entity.clone());
        gpui_kit::component::Root::new(entity, window, cx)
    });
    let sidebar = slot.borrow_mut().take().expect("mounted Sidebar");

    // 1. drop_target / drop_accepts accept drops into "local-starred".
    let local_star_key = SharedString::from("local-starred");
    assert_eq!(
        drop_target(None, &local_star_key),
        Some(Some("local-starred".to_owned()))
    );
    assert!(accepts_dms(None, &local_star_key));

    sidebar.update(vcx, |s, cx| {
        // 2. VIP DMs are sorted by Recency (Bob before Alice) and deduplicated out of "dms":
        //    enabling VIPs adds only the VIPs section header (+1 child), never duplicate DM rows.
        let baseline_children = s.section_list(None, cx).len();
        s.set_vip_users(format!("{alice_handle}, {bob_handle}"), cx);
        let vip_children = s.section_list(None, cx).len();
        assert_eq!(
            vip_children,
            baseline_children + 1,
            "VIP DMs must be excluded from Direct messages bucket instead of rendering twice"
        );
        let rows: Vec<ChannelId> = s.rows.borrow().iter().map(|(id, _)| id.clone()).collect();
        assert_eq!(rows[0], dm1, "VIP section must sort by Recency (Bob first)");
        assert_eq!(rows[1], dm0);

        // 3. Unreads section sorts rows (Alpha: engineering before random).
        s.set_vip_users(String::new(), cx);
        s.set_home_prefs(
            HomePrefs {
                unreads_section: true,
                ..Default::default()
            },
            cx,
        );
        let _ = s.section_list(None, cx);
        let rows: Vec<ChannelId> = s.rows.borrow().iter().map(|(id, _)| id.clone()).collect();
        assert_eq!(
            rows[0], ch2,
            "Unreads section must sort Alpha (#engineering first)"
        );
        assert_eq!(rows[1], ch1);

        // 4. Local-starred sorts rows and supports drag-and-drop into/out of "local-starred".
        s.set_home_prefs(HomePrefs::default(), cx);
        s.move_channel(ch1.clone(), None, Some("local-starred".to_owned()), cx);
        s.move_channel(ch2.clone(), None, Some("local-starred".to_owned()), cx);
        assert!(s.local_starred.contains(&ch1));
        assert!(s.local_starred.contains(&ch2));
        let _ = s.section_list(None, cx);
        let rows: Vec<ChannelId> = s.rows.borrow().iter().map(|(id, _)| id.clone()).collect();
        assert_eq!(
            rows[0], ch2,
            "local-starred must sort Alpha (#engineering before #random)"
        );
        assert_eq!(rows[1], ch1);
        // Dragging out of local-starred onto default bucket unstars it.
        s.move_channel(ch2.clone(), Some("local-starred".to_owned()), None, cx);
        assert!(!s.local_starred.contains(&ch2));

        // 5. Monotonic local section IDs: create -> create -> delete -> create never collides.
        s.add_section("First".into(), cx);
        s.add_section("Second".into(), cx);
        let id1 = s.section_set()[0].id.clone();
        let id2 = s.section_set()[1].id.clone();
        assert_ne!(id1, id2);
        s.delete_section_local(&id1, cx);
        s.add_section("Third".into(), cx);
        let ids: Vec<String> = s.section_set().iter().map(|sec| sec.id.clone()).collect();
        assert_eq!(ids.len(), 2);
        assert_ne!(
            ids[0], ids[1],
            "monotonic local section IDs must never collide after delete: {ids:?}"
        );
        assert_ne!(ids[1], id1, "deleted local section ID must not be reused");
    });
}

#[gpui::test]
fn dms_tab_populates_rows_for_stepping_focus_dot_and_collapsed_chevron(
    cx: &mut gpui::TestAppContext,
) {
    use gpui_kit::assets::IconName;
    use slackless_core::api::ConversationCounts;
    use slackless_core::types::Ts;

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });

    let mut fx = crate::fixtures::load();
    fx.messages.clear();
    fx.counts.clear();
    fx.latest.clear();
    let ch0 = fx.channels[0].id.clone();
    let dm_old = fx.dms[0].id.clone();
    let dm_new = fx.dms[1].id.clone();
    fx.latest.insert(
        dm_old.clone(),
        Message {
            ts: Ts::from("1700000100.000100"),
            text: "older".into(),
            ..Default::default()
        },
    );
    fx.latest.insert(
        dm_new.clone(),
        Message {
            ts: Ts::from("1700000500.000100"),
            text: "newer".into(),
            ..Default::default()
        },
    );
    fx.counts.insert(
        dm_new.clone(),
        ConversationCounts {
            id: dm_new.clone(),
            has_unreads: true,
            dm_count: 3,
            ..Default::default()
        },
    );
    let fx = Arc::new(fx);

    let slot = std::rc::Rc::new(std::cell::RefCell::new(None));
    let slot_in = slot.clone();
    let win = cx.open_window(
        gpui::size(gpui::px(340.), gpui::px(900.)),
        move |window, cx| {
            let entity = Sidebar::new(fx, ch0, window, cx);
            *slot_in.borrow_mut() = Some(entity.clone());
            gpui_kit::component::Root::new(entity, window, cx)
        },
    );
    let sidebar = slot.borrow_mut().take().expect("mounted Sidebar");
    let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);

    // 1. Switch to DMs tab and draw: `rows` & `section_heads` populate in recency order.
    vcx.update(|window, cx| {
        sidebar.update(cx, |s, cx| s.show_nav(NavItem::Dms, cx));
        let _ = window.draw(cx);
    });
    sidebar.read_with(&vcx, |s, _| {
        assert_eq!(s.section_heads.borrow().first(), Some(&dm_new));
        assert_eq!(
            s.step(&dm_new, true, false),
            Some(dm_old.clone()),
            "step() on DMs tab must walk DMs in recency order"
        );
        assert!(matches!(s.dm_header_chevron(), IconName::ChevronDown));
    });
    let dm_pill_sel: &'static str = Box::leak(format!("dm-count-pill-{dm_new}").into_boxed_str());
    let dm_dot_sel: &'static str = Box::leak(format!("dm-focus-dot-{dm_new}").into_boxed_str());
    assert!(
        vcx.debug_bounds(dm_pill_sel).is_some(),
        "normal mode DM row must render count_pill"
    );
    assert!(vcx.debug_bounds(dm_dot_sel).is_none());

    // 2. Focus Mode swaps count_pill for subtle focus_dot in dm_row().
    vcx.update(|window, cx| {
        sidebar.update(cx, |s, cx| {
            s.self_state.focus_until = Some(i64::MAX);
            cx.notify();
        });
        let _ = window.draw(cx);
    });
    assert!(
        vcx.debug_bounds(dm_dot_sel).is_some(),
        "Focus Mode DM row must render focus_dot"
    );
    assert!(
        vcx.debug_bounds(dm_pill_sel).is_none(),
        "Focus Mode DM row must hide bright count_pill"
    );

    // 3. Collapsing DM list flips header chevron to ChevronRight.
    vcx.update(|window, cx| {
        sidebar.update(cx, |s, cx| {
            s.toggle_section_collapsed(SharedString::from("dm-list"), cx);
        });
        let _ = window.draw(cx);
    });
    sidebar.read_with(&vcx, |s, _| {
        assert!(matches!(s.dm_header_chevron(), IconName::ChevronRight));
    });
}

#[gpui::test]
fn muted_channels_sort_to_bottom_and_filter_box_handles_at_handle_escape_enter_and_empty_state(
    cx: &mut gpui::TestAppContext,
) {
    use gpui::Modifiers;
    use slackless_core::api::ConversationCounts;
    use slackless_core::types::Ts;
    use std::cell::RefCell;
    use std::rc::Rc;

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });

    let mut fx = crate::fixtures::load();
    fx.messages.clear();
    fx.counts.clear();
    fx.notify_levels.clear();
    let ch_general = fx.channels[0].id.clone(); // general
    let ch_eng = fx.channels[2].id.clone(); // engineering (would be first alphabetically!)
    let ch_design = fx.channels[3].id.clone(); // design (muted WITH mention -> stays un-demoted)
    let dm_alice = fx.dms[0].id.clone();
    let alice_handle = fx.dms[0]
        .user
        .as_ref()
        .and_then(|u| fx.user(u))
        .map(|u| u.name.clone())
        .expect("alice handle");

    fx.notify_levels.insert(ch_eng.clone(), NotifyLevel::Muted);
    fx.notify_levels
        .insert(ch_design.clone(), NotifyLevel::Muted);
    fx.counts.insert(
        ch_eng.clone(),
        ConversationCounts {
            id: ch_eng.clone(),
            has_unreads: true,
            mention_count: 0,
            latest: Some(Ts::from("1700009999.000100")),
            ..Default::default()
        },
    );
    fx.counts.insert(
        ch_design.clone(),
        ConversationCounts {
            id: ch_design.clone(),
            has_unreads: true,
            mention_count: 2,
            latest: Some(Ts::from("1700000500.000100")),
            ..Default::default()
        },
    );
    let chs_snapshot = [
        fx.channels[0].clone(),
        fx.channels[1].clone(),
        fx.channels[2].clone(),
        fx.channels[3].clone(),
    ];
    let fx = Arc::new(fx);

    let selected_events = Rc::new(RefCell::new(Vec::<ChannelId>::new()));
    let sel_sub = selected_events.clone();
    let slot = Rc::new(RefCell::new(None));
    let slot_in = slot.clone();
    let sel = ch_general.clone();
    let win = cx.open_window(
        gpui::size(gpui::px(340.), gpui::px(900.)),
        move |window, cx| {
            let entity = Sidebar::new(fx, sel, window, cx);
            cx.subscribe(&entity, move |_, _, event: &SidebarEvent, _| {
                if let SidebarEvent::SelectConversation(id) = event {
                    sel_sub.borrow_mut().push(id.clone());
                }
            })
            .detach();
            *slot_in.borrow_mut() = Some(entity.clone());
            gpui_kit::component::Root::new(entity, window, cx)
        },
    );
    let sidebar = slot.borrow_mut().take().expect("mounted Sidebar");
    let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);

    // 1. Muted without mentions sorts to bottom in Alpha, Recency, and Priority;
    //    muted with mentions stays un-demoted.
    vcx.update(|window, cx| {
        sidebar.update(cx, |s, cx| {
            s.home_prefs.show_muted = true;
            let key = SharedString::from("channels");
            for sort in [
                SectionSort::Alpha,
                SectionSort::Recency,
                SectionSort::Priority,
            ] {
                s.set_section_sort(key.clone(), sort, cx);
                let mut rows: Vec<&Conversation> = chs_snapshot.iter().collect();
                s.sort_section_rows(&key, false, &mut rows, None);
                assert_eq!(
                    rows.last().map(|c| &c.id),
                    Some(&ch_eng),
                    "muted channel without mentions must sort last under {sort:?}"
                );
                assert_ne!(
                    rows.last().map(|c| &c.id),
                    Some(&ch_design),
                    "muted channel WITH mentions must not be demoted under {sort:?}"
                );
            }
            s.set_section_sort(key, SectionSort::Alpha, cx);
        });
        let _ = window.draw(cx);
    });
    let muted_sel: &'static str =
        Box::leak(format!("sidebar-muted-channels-{ch_eng}").into_boxed_str());
    assert!(
        vcx.debug_bounds(muted_sel).is_some(),
        "muted channel row must render BellOff trailing icon"
    );

    // 2. `@handle` matches DM by user handle, hides 0-match Channels section, shows clear button,
    //    and Enter opens the top matching DM.
    vcx.update(|window, cx| {
        sidebar.update(cx, |s, cx| {
            s.find.update(cx, |input, cx| {
                input.set_value(format!("@{alice_handle}"), window, cx);
            });
            s.find_query = format!("@{alice_handle}");
            cx.notify();
        });
        let _ = window.draw(cx);
    });
    assert!(
        vcx.debug_bounds("section-channels").is_none(),
        "0-match Channels section must be hidden while filtering"
    );
    assert!(
        vcx.debug_bounds("sidebar-find-clear").is_some(),
        "clear X button must appear when filter is non-empty"
    );
    sidebar.read_with(&vcx, |s, _| {
        assert_eq!(
            s.top_find_match(false),
            Some(dm_alice.clone()),
            "@handle query must resolve matching DM as top find match"
        );
        assert!(
            s.rows.borrow().iter().all(|(id, _)| *id == dm_alice),
            "@handle query must only list matching DM"
        );
    });
    // Pressing Enter inside the find input opens the top match.
    vcx.update(|window, cx| {
        sidebar.update(cx, |s, cx| s.focus_find(window, cx));
        let _ = window.draw(cx);
    });
    vcx.simulate_keystrokes("enter");
    vcx.run_until_parked();
    assert_eq!(
        selected_events.borrow().last(),
        Some(&dm_alice),
        "PressEnter in find box must open the top matching conversation"
    );

    // 3. Escape clears the non-empty filter box.
    vcx.simulate_keystrokes("escape");
    vcx.run_until_parked();
    assert!(
        sidebar.read_with(&vcx, |s, _| s.find_query.is_empty()),
        "Escape in sidebar find box must clear query"
    );

    // 4. Non-empty query with 0 matches renders "No conversations match" empty state,
    //    and clicking clear X resets it.
    vcx.update(|window, cx| {
        sidebar.update(cx, |s, cx| {
            s.find.update(cx, |input, cx| {
                input.set_value("zzzz-no-match", window, cx);
            });
            s.find_query = "zzzz-no-match".into();
            cx.notify();
        });
        let _ = window.draw(cx);
    });
    assert!(
        vcx.debug_bounds("sidebar-find-empty").is_some(),
        "0-match filter query must show 'No conversations match' empty state"
    );
    let clear_pt = vcx
        .debug_bounds("sidebar-find-clear")
        .expect("sidebar-find-clear button")
        .center();
    vcx.simulate_click(clear_pt, Modifiers::default());
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    assert!(sidebar.read_with(&vcx, |s, _| s.find_query.is_empty()));
    assert!(vcx.debug_bounds("sidebar-find-empty").is_none());
}

#[gpui::test]
fn starred_and_custom_section_vip_dm_renders_only_in_vip_section(cx: &mut gpui::TestAppContext) {
    use std::cell::RefCell;
    use std::rc::Rc;

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });

    let make_fx = || {
        let mut f = crate::fixtures::load();
        f.sections.clear();
        f.collapsed_sections.clear();
        f.notify_levels.clear();
        f
    };
    let fx = make_fx();
    let sel = fx.channels[0].id.clone();
    let ch1 = fx.channels[1].id.clone();
    let (vip_dm, vip_handle) = fx
        .dms
        .iter()
        .find_map(|dm| {
            let uid = dm.user.as_ref()?;
            let user = fx.user(uid)?;
            if !user.is_bot {
                Some((dm.id.clone(), user.name.clone()))
            } else {
                None
            }
        })
        .expect("human 1:1 DM in fixtures");
    let fx_local = Arc::new(fx);

    let slot = Rc::new(RefCell::new(None));
    let slot_in = slot.clone();
    let (_root, vcx) = cx.add_window_view(move |window, cx| {
        let entity = Sidebar::new(fx_local, sel, window, cx);
        *slot_in.borrow_mut() = Some(entity.clone());
        gpui_kit::component::Root::new(entity, window, cx)
    });
    let sidebar = slot.borrow_mut().take().expect("mounted Sidebar");

    // 1. No server sections: locally starring the VIP DM alone hides `local-starred` and renders
    //    the DM only under `home-vip-section`.
    vcx.update(|window, cx| {
        sidebar.update(cx, |s, cx| {
            s.active_only = false;
            s.local_starred.insert(vip_dm.clone());
            let before_len = s.section_list(None, cx).len();
            s.set_vip_users(vip_handle.clone(), cx);
            let after_len = s.section_list(None, cx).len();
            assert_eq!(
                after_len, before_len,
                "moving sole local-starred VIP DM to home-vip-section must not add duplicate rows"
            );
            assert_eq!(
                s.rows.borrow().first().map(|(id, _)| id),
                Some(&vip_dm),
                "VIP DM must render first in home-vip-section"
            );
        });
        let _ = window.draw(cx);
    });
    assert!(
        vcx.debug_bounds("section-home-vip-section").is_some(),
        "home-vip-section must render for starred VIP DM"
    );
    assert!(
        vcx.debug_bounds("section-local-starred").is_none(),
        "local-starred must not render when its only item is already in home-vip-section"
    );

    // 2. When local-starred also contains a regular channel, local-starred renders only that
    //    channel and does not duplicate the VIP DM.
    sidebar.update(vcx, |s, cx| {
        s.set_vip_users(String::new(), cx);
        s.local_starred.insert(ch1.clone());
        let without_vip_len = s.section_list(None, cx).len();
        s.set_vip_users(vip_handle.clone(), cx);
        let with_vip_len = s.section_list(None, cx).len();
        assert_eq!(
            with_vip_len,
            without_vip_len + 1,
            "enabling VIP must only add the VIP section header (+1), never duplicate the VIP DM in local-starred"
        );
    });

    // 3. Server Stars section containing ONLY the VIP DM: VIP DM appears only in
    //    `home-vip-section` and server Stars collapses away rather than duplicating it.
    let mut fx_server = make_fx();
    fx_server.sections = vec![
        ChannelSection {
            id: "S_STARS".into(),
            name: "Starred".into(),
            kind: SectionKind::Stars,
            emoji: String::new(),
            next_id: None,
            channel_ids: vec![vip_dm.clone()],
        },
        ChannelSection {
            id: "S_CH".into(),
            name: "Channels".into(),
            kind: SectionKind::Channels,
            emoji: String::new(),
            next_id: None,
            channel_ids: Vec::new(),
        },
        ChannelSection {
            id: "S_DM".into(),
            name: "Direct messages".into(),
            kind: SectionKind::DirectMessages,
            emoji: String::new(),
            next_id: None,
            channel_ids: Vec::new(),
        },
    ];
    let fx_server = Arc::new(fx_server);
    vcx.update(|window, cx| {
        sidebar.update(cx, |s, cx| {
            s.set_vip_users(String::new(), cx);
            s.set_fixtures(fx_server, cx);
            let baseline_len = s.section_list(None, cx).len();
            s.set_vip_users(vip_handle.clone(), cx);
            let vip_len = s.section_list(None, cx).len();
            assert_eq!(
                vip_len, baseline_len,
                "server Stars section with only the VIP DM must collapse away when moved to home-vip-section"
            );
        });
        let _ = window.draw(cx);
    });
    assert!(
        vcx.debug_bounds("section-home-vip-section").is_some(),
        "home-vip-section must render with server sections"
    );
    assert!(
        vcx.debug_bounds("section-S_STARS").is_none(),
        "server Stars section must not duplicate the VIP DM"
    );

    // 4. Custom Standard section claiming the VIP DM: enabling VIPs moves the DM out of the
    //    custom section into `home-vip-section` (only +1 for the VIP header, never +2).
    let mut fx_custom = make_fx();
    fx_custom.sections = vec![
        ChannelSection {
            id: "S_STARS".into(),
            name: "Starred".into(),
            kind: SectionKind::Stars,
            emoji: String::new(),
            next_id: None,
            channel_ids: vec![ch1],
        },
        ChannelSection {
            id: "S_CUSTOM".into(),
            name: "Custom".into(),
            kind: SectionKind::Standard,
            emoji: String::new(),
            next_id: None,
            channel_ids: vec![vip_dm],
        },
        ChannelSection {
            id: "S_CH".into(),
            name: "Channels".into(),
            kind: SectionKind::Channels,
            emoji: String::new(),
            next_id: None,
            channel_ids: Vec::new(),
        },
        ChannelSection {
            id: "S_DM".into(),
            name: "Direct messages".into(),
            kind: SectionKind::DirectMessages,
            emoji: String::new(),
            next_id: None,
            channel_ids: Vec::new(),
        },
    ];
    let fx_custom = Arc::new(fx_custom);
    sidebar.update(vcx, |s, cx| {
        s.set_vip_users(String::new(), cx);
        s.set_fixtures(fx_custom, cx);
        let baseline_len = s.section_list(None, cx).len();
        s.set_vip_users(vip_handle, cx);
        let vip_len = s.section_list(None, cx).len();
        assert_eq!(
            vip_len,
            baseline_len + 1,
            "custom Standard section must not duplicate a VIP DM already in home-vip-section"
        );
    });
}
