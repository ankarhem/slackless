use super::orgs::{created_on, filter_choices, team_icon_url};
use super::*;
use slackless_core::types::{Team, TeamId, User};

fn team(id: &str, name: &str) -> Team {
    Team {
        id: TeamId::from(id),
        name: name.to_owned(),
        domain: name.to_lowercase(),
        ..Default::default()
    }
}

fn user(id: &str, team: Option<&str>) -> User {
    User {
        id: UserId::from(id),
        team_id: team.map(TeamId::from),
        ..Default::default()
    }
}

#[test]
fn orgs_count_members_per_team_with_own_first() {
    let own = TeamId::from("T0ACME");
    let members = ["U1", "U2", "UE1", "UE2", "UE3", "UU"]
        .map(UserId::from)
        .to_vec();
    let users = [
        user("U1", Some("T0ACME")),
        user("U2", Some("T0ACME")),
        user("UE1", Some("T0ZETA")),
        user("UE2", Some("T0KLARNA")),
        user("UE3", Some("T0ZETA")),
        // UU has no profile: an own-workspace person waiting on `users.info`.
    ];
    let teams = vec![
        team("T0KLARNA", "Klarna"),
        team("T0ZETA", "Zeta"),
        team("T0ACME", "Acme"),
    ];

    let lines = orgs(&own, &members, users.iter(), &teams);
    let summary: Vec<(&str, u32)> = lines
        .iter()
        .map(|line| (line.team.name.as_str(), line.members))
        .collect();
    assert_eq!(
        summary,
        [("Acme", 3), ("Klarna", 1), ("Zeta", 2)],
        "own org first (with the unprofiled member), connected by name"
    );
}

#[test]
fn orgs_skip_bots_and_members_of_unknown_teams() {
    let own = TeamId::from("T0ACME");
    let members = ["U1", "UBOT", "UE1"].map(UserId::from).to_vec();
    let users = [
        user("U1", Some("T0ACME")),
        User {
            id: UserId::from("UBOT"),
            is_bot: true,
            ..Default::default()
        },
        user("UE1", Some("T0GHOST")),
    ];
    let teams = vec![team("T0ACME", "Acme")];

    let lines = orgs(&own, &members, users.iter(), &teams);
    assert_eq!(lines.len(), 1, "the bot never lists, T0GHOST has no record");
    assert_eq!((lines[0].team.name.as_str(), lines[0].members), ("Acme", 1));
}

#[test]
fn listed_members_keep_unknowns_and_drop_bots() {
    let members = ["U1", "UBOT", "UGONE", "UU", "USLACKBOT"]
        .map(UserId::from)
        .to_vec();
    let users = [
        user("U1", Some("T1")),
        User {
            id: UserId::from("UBOT"),
            is_bot: true,
            ..Default::default()
        },
        User {
            id: UserId::from("UGONE"),
            deleted: true,
            ..Default::default()
        },
    ];
    let profiles = profiles_by_id(users.iter());
    let listed: Vec<&UserId> = members
        .iter()
        .filter(|member| is_listed(member, &profiles))
        .collect();
    assert_eq!(listed, [&UserId::from("U1"), &UserId::from("UU")]);
}

#[test]
fn created_on_formats_slacks_date() {
    assert_eq!(created_on(1_593_043_200), "June 25, 2020");
    assert_eq!(created_on(0), "January 1, 1970");
    assert_eq!(created_on(1_633_305_600), "October 4, 2021");
}

#[test]
fn team_icon_url_picks_the_smallest_size() {
    let mut record = team("T1", "Acme");
    record.icon = Some(crate::blockkit::serde_json::json!({
        "image_default": true,
        "image_34": "https://img.example/34.png",
        "image_132": "https://img.example/132.png"
    }));
    assert_eq!(
        team_icon_url(&record).as_deref(),
        Some("https://img.example/34.png")
    );
    let bare = team("T2", "Bare");
    assert_eq!(team_icon_url(&bare), None, "no icon object, no url");
}

#[test]
fn filter_choices_follow_slacks_order_and_counts() {
    let mut fixtures = crate::fixtures::load();
    fixtures.set_rail_workspaces(vec![team("T0OTHER", "Other"), team("T0ACME", "Acme Corp")]);
    fixtures.teams = vec![
        team("T0ACME", "Acme Corp"),
        team("T0KLARNA", "Klarna"),
        team("T0ZETA", "Zeta"),
    ];
    let row = |team: Option<&str>, manager: bool, guest: bool| MemberRow {
        id: UserId::from("U1"),
        name: "A Person".to_owned(),
        key: "a person".to_owned(),
        team: team.map(TeamId::from),
        handle: None,
        job: None,
        emoji: None,
        manager,
        guest,
    };
    let rows = vec![
        row(None, true, false),
        row(None, false, false),
        row(None, false, true),
        row(Some("T0ZETA"), false, false),
        row(Some("T0KLARNA"), false, false),
        row(Some("T0ZETA"), false, false),
        row(Some("T0KLARNA"), false, true),
    ];
    let choices = filter_choices(&fixtures, &rows);
    let got: Vec<(&str, usize)> = choices
        .iter()
        .map(|choice| (choice.label.as_ref(), choice.count))
        .collect();
    assert_eq!(
        got,
        [
            ("All", 7),
            ("External organizations", 3),
            ("Channel Managers", 1),
            ("Members", 1),
            ("Guests", 2),
            ("Acme Corp", 3),
            ("Zeta", 2),
            ("Klarna", 2),
        ]
    );
    // An internal channel: neither the external choice nor the "People from" group.
    let internal = filter_choices(&fixtures, &rows[..3]);
    let labels: Vec<&str> = internal
        .iter()
        .map(|choice| choice.label.as_ref())
        .collect();
    assert_eq!(labels, ["All", "Channel Managers", "Members", "Guests"]);
}

#[test]
fn orgs_count_external_member_via_profile_team_and_normalize_channel_slug() {
    let own = TeamId::from("T0ACME");
    let members = [UserId::from("U1"), UserId::from("UE_PROFILE")];
    let users = [
        user("U1", Some("T0ACME")),
        User {
            id: UserId::from("UE_PROFILE"),
            team_id: None,
            profile: slackless_core::types::Profile {
                team: Some(TeamId::from("T0ZETA")),
                ..Default::default()
            },
            ..Default::default()
        },
    ];
    let teams = vec![team("T0ACME", "Acme"), team("T0ZETA", "Zeta")];
    let lines = orgs(&own, &members, users.iter(), &teams);
    let summary: Vec<(&str, u32)> = lines
        .iter()
        .map(|l| (l.team.name.as_str(), l.members))
        .collect();
    assert_eq!(summary, [("Acme", 1), ("Zeta", 1)]);

    assert_eq!(
        normalize_channel_slug("#My New--Channel! "),
        "my-new-channel"
    );
    assert_eq!(normalize_channel_slug("---"), "");
    assert_eq!(normalize_channel_slug(&"a".repeat(100)).len(), 80);
}

#[gpui_kit::gpui::test]
fn channel_details_clears_local_overrides_resets_vanished_filter_and_guards_info(
    cx: &mut gpui_kit::TestAppContext,
) {
    cx.update(gpui_kit::init);
    let mut fixtures = crate::fixtures::load();
    let ch = ChannelId::from("C_CONN");
    let other_ch = ChannelId::from("C_OTHER");
    let u_own = UserId::from("U_OWN");
    let u_ext = UserId::from("U_EXT");
    fixtures.teams = vec![team("T0ACME", "Acme"), team("T0ZETA", "Zeta")];
    fixtures.set_rail_workspaces(vec![team("T0ACME", "Acme")]);
    fixtures.users_mut().extend([
        User {
            id: u_own.clone(),
            name: "own".into(),
            team_id: Some(TeamId::from("T0ACME")),
            ..Default::default()
        },
        User {
            id: u_ext.clone(),
            name: "ext".into(),
            team_id: Some(TeamId::from("T0ZETA")),
            ..Default::default()
        },
    ]);
    fixtures.channels.push(slackless_core::types::Conversation {
        id: ch.clone(),
        name: Some("connect".into()),
        is_channel: true,
        is_member: true,
        connected_team_ids: vec![TeamId::from("T0ZETA")],
        pending_connected_team_ids: vec![TeamId::from("T0PENDING")],
        ..Default::default()
    });
    let fx = Arc::new(fixtures);
    let mounted = std::rc::Rc::new(std::cell::RefCell::new(None));
    let slot = mounted.clone();
    let (_root, vcx) = cx.add_window_view(move |window, cx| {
        let entity = ChannelDetails::new(fx.clone(), window, cx);
        *slot.borrow_mut() = Some(entity.clone());
        gpui_kit::component::Root::new(entity, window, cx)
    });
    let details = mounted.borrow_mut().take().expect("ChannelDetails");

    details.update(vcx, |d, cx| {
        d.open(
            Arc::clone(&d.fixtures),
            ch.clone(),
            vec![u_own.clone(), u_ext.clone()],
            false,
            DetailsTab::Members,
            cx,
        );
        // `connected_team_ids` alone triggers org breakdown (`is_external_connect()`).
        assert_eq!(d.orgs.len(), 2);

        // Select external org filter, then remove external member -> must reset filter to All.
        d.member_filter = MemberFilter::Team(Some(TeamId::from("T0ZETA")));
        d.set_conversation_info(&other_ch, vec![], cx);
        assert_eq!(d.members.len(), 2, "other channel info must be ignored");

        d.set_conversation_info(&ch, vec![u_own.clone()], cx);
        assert_eq!(
            d.member_filter,
            MemberFilter::All,
            "vanished org choice must reset member_filter to All"
        );

        // Optimistic local overrides are cleared on `set_fixtures` refresh.
        d.local_name = Some("renamed".into());
        d.local_topic = Some("new topic".into());
        d.local_purpose = Some("new purpose".into());
        d.set_fixtures(Arc::clone(&d.fixtures), cx);
        assert!(d.local_name.is_none());
        assert!(d.local_topic.is_none());
        assert!(d.local_purpose.is_none());
    });

    // Click About tab button, enter Name inline editor via Edit button click, save rename -> emits Rename,
    // then click Members tab button and verify tab switches back.
    let emitted = std::rc::Rc::new(std::cell::RefCell::new(Vec::<String>::new()));
    let em_sub = emitted.clone();
    vcx.update(|window, cx| {
        cx.subscribe(&details, move |_, ev: &ChannelDetailsEvent, _| {
            if let ChannelDetailsEvent::Rename { name, .. } = ev {
                em_sub.borrow_mut().push(name.clone());
            }
        })
        .detach();
        details.update(cx, |d, cx| {
            d.set_managers(&ch, vec![u_own.clone()], cx);
        });
        let _ = window.draw(cx);
    });
    let about_pt = vcx
        .debug_bounds("details-tab-About")
        .expect("About tab must render")
        .center();
    vcx.simulate_click(about_pt, gpui::Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(details.read(cx).tab == DetailsTab::About);
    });
    let edit_pt = vcx
        .debug_bounds("details-edit-Name")
        .expect("Edit name button must render on About tab")
        .center();
    vcx.simulate_click(edit_pt, gpui::Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(
            details.read(cx).editing.as_ref().is_some_and(
                |e| e.field == EditField::Name && matches!(e.draft, EditDraft::SingleLine(_))
            ),
            "clicking Edit on Channel name must open single-line InputState Name editor"
        );
        details.update(cx, |d, cx| {
            if let Some(ed) = &d.editing {
                ed.draft.set_value("connect-v2", window, cx);
            }
            d.save_edit(cx);
        });
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
    assert_eq!(
        emitted.borrow().as_slice(),
        ["connect-v2"],
        "saving edited channel name must emit ChannelDetailsEvent::Rename('connect-v2')"
    );
    let members_pt = vcx
        .debug_bounds("details-tab-Members")
        .expect("Members tab must render")
        .center();
    vcx.simulate_click(members_pt, gpui::Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(details.read(cx).tab == DetailsTab::Members);
        // Edit Topic & Description fields via inline edit state and verify local_topic / local_purpose update.
        details.update(cx, |d, cx| {
            d.tab = DetailsTab::About;
            d.edit(EditField::Topic, window, cx);
            if let Some(ed) = &d.editing {
                assert!(matches!(ed.draft, EditDraft::MultiLine(_)));
                ed.draft.set_value("Q4 launch", window, cx);
            }
            d.save_edit(cx);
            d.edit(EditField::Description, window, cx);
            if let Some(ed) = &d.editing {
                assert!(matches!(ed.draft, EditDraft::MultiLine(_)));
                ed.draft.set_value("Cross-org rollout", window, cx);
            }
            d.save_edit(cx);
        });
        let _ = window.draw(cx);
        assert_eq!(details.read(cx).local_topic.as_deref(), Some("Q4 launch"));
        assert_eq!(
            details.read(cx).local_purpose.as_deref(),
            Some("Cross-org rollout")
        );
    });

    // Pending connected teams + member filter dropdown + clicking member row emits OpenProfile,
    // and inline field_card Cancel button closes edit mode without mutating topic.
    let profile_ev = std::rc::Rc::new(std::cell::RefCell::new(Vec::<UserId>::new()));
    let prof_sub = profile_ev.clone();
    vcx.update(|window, cx| {
        cx.subscribe(&details, move |_, ev: &ChannelDetailsEvent, _| {
            if let ChannelDetailsEvent::OpenProfile(uid) = ev {
                prof_sub.borrow_mut().push(uid.clone());
            }
        })
        .detach();
        details.update(cx, |d, cx| {
            d.tab = DetailsTab::About;
            d.edit(EditField::Topic, window, cx);
        });
        let _ = window.draw(cx);
    });
    let cancel_pt = vcx
        .debug_bounds("details-cancel-Topic")
        .expect("Topic cancel button must render while editing")
        .center();
    vcx.simulate_click(cancel_pt, gpui::Modifiers::default());
    vcx.run_until_parked();
    assert!(
        details.read_with(vcx, |d, _| d.editing.is_none()),
        "clicking Cancel on topic editor must clear editing state"
    );

    let members_pt = vcx
        .debug_bounds("details-tab-Members")
        .expect("Members tab")
        .center();
    vcx.simulate_click(members_pt, gpui::Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    assert!(
        vcx.debug_bounds("details-member-filter").is_some(),
        "external connect channel must render member org filter dropdown"
    );
    let filter_pt = vcx
        .debug_bounds("details-member-filter")
        .expect("details-member-filter")
        .center();
    vcx.simulate_click(filter_pt, gpui::Modifiers::default());
    vcx.run_until_parked();
    vcx.simulate_keystrokes("escape");
    vcx.run_until_parked();
    let row0 = vcx
        .debug_bounds("details-member-0")
        .expect("first member row must render")
        .center();
    vcx.simulate_click(row0, gpui::Modifiers::default());
    vcx.run_until_parked();
    assert!(
        !profile_ev.borrow().is_empty(),
        "clicking member row must emit ChannelDetailsEvent::OpenProfile"
    );

    // Restore external member so external org badge renders, click Huddle & Notify controls,
    // and exercise tab management policy lines (`admins` vs `everyone`) on About tab.
    let huddle_channels: std::rc::Rc<std::cell::RefCell<Vec<ChannelId>>> =
        std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let hud_sub = huddle_channels.clone();
    let notify_levels_seen: std::rc::Rc<std::cell::RefCell<Vec<NotifyLevel>>> =
        std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let notify_sub = notify_levels_seen.clone();
    vcx.update(|window, cx| {
        cx.subscribe(&details, move |_, ev: &ChannelDetailsEvent, _| match ev {
            ChannelDetailsEvent::StartHuddle(channel) => {
                hud_sub.borrow_mut().push(channel.clone());
            }
            ChannelDetailsEvent::SetNotifyLevel { level, .. } => {
                notify_sub.borrow_mut().push(*level);
            }
            _ => {}
        })
        .detach();
        details.update(cx, |d, cx| {
            d.set_conversation_info(&ch, vec![u_own.clone(), u_ext.clone()], cx);
            d.tab = DetailsTab::Members;
        });
        let _ = window.draw(cx);
    });
    assert!(
        vcx.debug_bounds("details-ext-org-badge").is_some(),
        "external member row must render external org badge"
    );
    let huddle_pt = vcx
        .debug_bounds("details-huddle")
        .expect("details-huddle button")
        .center();
    vcx.simulate_click(huddle_pt, gpui::Modifiers::default());
    vcx.run_until_parked();
    assert_eq!(
        huddle_channels.borrow().as_slice(),
        std::slice::from_ref(&ch),
        "clicking details-huddle must emit ChannelDetailsEvent::StartHuddle with the dialog's channel"
    );
    let notify_pt = vcx
        .debug_bounds("details-notify")
        .expect("details-notify dropdown")
        .center();
    vcx.simulate_click(notify_pt, gpui::Modifiers::default());
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    vcx.simulate_keystrokes("down down enter");
    vcx.run_until_parked();
    assert_eq!(
        notify_levels_seen.borrow().as_slice(),
        &[NotifyLevel::Mentions],
        "selecting 'Just mentions' must emit SetNotifyLevel(Mentions)"
    );

    for who_val in ["admins", "everyone"] {
        vcx.update(|window, cx| {
            let mut next = crate::fixtures::load();
            next.teams = vec![team("T0ACME", "Acme"), team("T0ZETA", "Zeta")];
            next.set_rail_workspaces(vec![team("T0ACME", "Acme")]);
            let mut conv = Conversation {
                id: ch.clone(),
                name: Some("connect-shared".into()),
                is_channel: true,
                is_ext_shared: true,
                connected_team_ids: vec![TeamId::from("T0ACME"), TeamId::from("T0ZETA")],
                ..Default::default()
            };
            conv.properties
                .get_or_insert_with(Default::default)
                .extra
                .insert("who_can_manage_tabs".into(), serde_json::json!(who_val));
            next.channels.push(conv);
            details.update(cx, |d, cx| {
                d.set_fixtures(Arc::new(next), cx);
                d.tab = DetailsTab::About;
            });
            let _ = window.draw(cx);
        });
        assert!(
            vcx.debug_bounds("details-edit-Name").is_some(),
            "About tab must render cleanly with who_can_manage_tabs={who_val}"
        );
    }
}

#[gpui_kit::gpui::test]
fn channel_details_covers_general_mpim_privacy_archive_pending_and_large_member_list(
    cx: &mut gpui_kit::TestAppContext,
) {
    use slackless_core::types::{Conversation, Profile};

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });

    let mut fixtures = crate::fixtures::load();
    fixtures.teams = vec![
        team("T0ACME", "Acme"),
        team("T0ZETA", "Zeta"),
        team("T0PEND", "Pending Co"),
    ];
    fixtures.set_rail_workspaces(vec![team("T0ACME", "Acme")]);

    let mut member_ids = Vec::with_capacity(MAX_ROWS + 5);
    for ix in 0..(MAX_ROWS + 5) {
        let uid = UserId::from(format!("U_CD_{ix:03}"));
        let team_id = if ix == 1 { "T0ZETA" } else { "T0ACME" };
        let profile = if ix == 0 {
            Profile {
                display_name: Some("alice.m".into()),
                title: Some("Staff Engineer".into()),
                status_emoji: Some(":coffee:".into()),
                ..Default::default()
            }
        } else {
            Profile::default()
        };
        fixtures.users_mut().push(User {
            id: uid.clone(),
            name: format!("user{ix}"),
            real_name: Some(format!("Member {ix:03}")),
            team_id: Some(TeamId::from(team_id)),
            profile,
            ..Default::default()
        });
        member_ids.push(uid);
    }

    let c_gen = ChannelId::from("C_CD_GEN");
    let c_mpim = ChannelId::from("G_CD_MPIM");
    let c_priv_ext = ChannelId::from("C_CD_PEXT");
    let c_priv_org = ChannelId::from("C_CD_PORG");
    let c_priv_int = ChannelId::from("C_CD_PINT");
    let c_pub_mand = ChannelId::from("C_CD_MAND");
    let c_pub_org = ChannelId::from("C_CD_ORG");

    let mut priv_ext_conv = Conversation {
        id: c_priv_ext.clone(),
        name: Some("priv-ext".into()),
        is_channel: true,
        is_private: true,
        is_ext_shared: true,
        is_archived: true,
        is_member: true,
        connected_team_ids: vec![TeamId::from("T0ZETA")],
        pending_connected_team_ids: vec![TeamId::from("T0PEND")],
        ..Default::default()
    };
    priv_ext_conv.extra.insert(
        "properties".into(),
        serde_json::json!({ "posting_restricted_to": { "type": ["admin"] } }),
    );
    priv_ext_conv
        .properties
        .get_or_insert_with(Default::default)
        .extra
        .insert(
            "who_can_manage_tabs".into(),
            serde_json::json!({ "type": ["admins"] }),
        );

    fixtures.channels.extend([
        Conversation {
            id: c_gen.clone(),
            name: Some("general".into()),
            is_channel: true,
            is_general: true,
            is_member: true,
            ..Default::default()
        },
        priv_ext_conv,
        Conversation {
            id: c_priv_org.clone(),
            name: Some("priv-org".into()),
            is_channel: true,
            is_private: true,
            is_org_shared: true,
            is_member: true,
            ..Default::default()
        },
        Conversation {
            id: c_priv_int.clone(),
            name: Some("priv-int".into()),
            is_channel: true,
            is_private: true,
            is_member: true,
            ..Default::default()
        },
        Conversation {
            id: c_pub_mand.clone(),
            name: Some("org-mand".into()),
            is_channel: true,
            is_org_shared: true,
            is_org_mandatory: true,
            is_member: true,
            ..Default::default()
        },
        Conversation {
            id: c_pub_org.clone(),
            name: Some("org-open".into()),
            is_channel: true,
            is_org_shared: true,
            is_member: true,
            ..Default::default()
        },
    ]);
    fixtures.dms.push(Conversation {
        id: c_mpim.clone(),
        name: Some("mpdm-a--b-1".into()),
        is_mpim: true,
        is_private: true,
        is_member: true,
        ..Default::default()
    });

    let fx = Arc::new(fixtures);
    let mounted = std::rc::Rc::new(std::cell::RefCell::new(None));
    let slot = mounted.clone();
    let fx_in = fx.clone();
    let (_root, vcx) = cx.add_window_view(move |window, cx| {
        let entity = ChannelDetails::new(fx_in, window, cx);
        *slot.borrow_mut() = Some(entity.clone());
        gpui_kit::component::Root::new(entity, window, cx)
    });
    let details = mounted.borrow_mut().take().expect("ChannelDetails");

    // General channel: default-channel note + inline Name editor shows admin rename warning.
    vcx.update(|window, cx| {
        details.update(cx, |d, cx| {
            d.open(
                fx.clone(),
                c_gen.clone(),
                Vec::new(),
                false,
                DetailsTab::About,
                cx,
            );
        });
        let _ = window.draw(cx);
    });
    assert!(vcx.debug_bounds("details-edit-Name").is_some());
    vcx.update(|window, cx| {
        details.update(cx, |d, cx| d.edit(EditField::Name, window, cx));
        let _ = window.draw(cx);
        assert!(
            details
                .read(cx)
                .editing
                .as_ref()
                .is_some_and(|e| e.field == EditField::Name)
        );
        details.update(cx, |d, cx| {
            d.editing = None;
            cx.notify();
        });
    });

    // MPIM renders Group DM card with no Edit button on name.
    vcx.update(|window, cx| {
        details.update(cx, |d, cx| {
            d.open(
                fx.clone(),
                c_mpim.clone(),
                Vec::new(),
                false,
                DetailsTab::About,
                cx,
            );
        });
        let _ = window.draw(cx);
    });
    assert!(
        vcx.debug_bounds("details-edit-Name").is_none(),
        "MPIM Group DM card must not show Rename Edit button"
    );

    // Privacy note & permission variants across private/external/archived/org-shared channels.
    for ch_id in [
        &c_priv_ext,
        &c_priv_org,
        &c_priv_int,
        &c_pub_mand,
        &c_pub_org,
    ] {
        vcx.update(|window, cx| {
            details.update(cx, |d, cx| {
                d.open(
                    fx.clone(),
                    ch_id.clone(),
                    member_ids[..2].to_vec(),
                    false,
                    DetailsTab::About,
                    cx,
                );
            });
            let _ = window.draw(cx);
        });
        assert!(
            vcx.debug_bounds("details-edit-Name").is_some(),
            "channel {ch_id} About tab must render cleanly"
        );
    }

    // Large member list (> MAX_ROWS) renders truncation note, handle/job rows, and selects an org filter.
    vcx.update(|window, cx| {
        details.update(cx, |d, cx| {
            d.open(
                fx.clone(),
                c_priv_ext.clone(),
                member_ids.clone(),
                false,
                DetailsTab::Members,
                cx,
            );
        });
        let _ = window.draw(cx);
        let d = details.read(cx);
        assert_eq!(d.rows.len(), MAX_ROWS + 5);
        assert!(
            d.rows.iter().any(|r| r.handle.is_some() && r.job.is_some()),
            "member row with distinct display_name and title must populate handle and job"
        );
    });

    let filter_pt = vcx
        .debug_bounds("details-member-filter")
        .expect("details-member-filter")
        .center();
    vcx.simulate_click(filter_pt, gpui::Modifiers::default());
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    vcx.simulate_keystrokes("down down enter");
    vcx.run_until_parked();
    assert_ne!(
        details.read_with(vcx, |d, _| d.member_filter.clone()),
        MemberFilter::All,
        "picking an org from details-member-filter must update member_filter"
    );
}

#[gpui_kit::gpui::test]
fn channel_details_open_clears_stale_member_filter_text(cx: &mut gpui_kit::TestAppContext) {
    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });

    let mut fixtures = crate::fixtures::load();
    let ch_a = ChannelId::from("C_FILT_A");
    let ch_b = ChannelId::from("C_FILT_B");
    let u_alice = UserId::from("U_FILT_ALICE");
    let u_bob = UserId::from("U_FILT_BOB");
    fixtures.users_mut().extend([
        User {
            id: u_alice.clone(),
            name: "alice".into(),
            real_name: Some("Alice Filter".into()),
            ..Default::default()
        },
        User {
            id: u_bob.clone(),
            name: "bob".into(),
            real_name: Some("Bob Filter".into()),
            ..Default::default()
        },
    ]);
    fixtures.channels.extend([
        Conversation {
            id: ch_a.clone(),
            name: Some("alpha".into()),
            is_channel: true,
            is_member: true,
            ..Default::default()
        },
        Conversation {
            id: ch_b.clone(),
            name: Some("beta".into()),
            is_channel: true,
            is_member: true,
            ..Default::default()
        },
    ]);
    let fx = Arc::new(fixtures);
    let mounted = std::rc::Rc::new(std::cell::RefCell::new(None));
    let slot = mounted.clone();
    let fx_in = fx.clone();
    let (_root, vcx) = cx.add_window_view(move |window, cx| {
        let entity = ChannelDetails::new(fx_in, window, cx);
        *slot.borrow_mut() = Some(entity.clone());
        gpui_kit::component::Root::new(entity, window, cx)
    });
    let details = mounted.borrow_mut().take().expect("ChannelDetails");

    // Open channel A, type a member filter ("alice").
    vcx.update(|window, cx| {
        details.update(cx, |d, cx| {
            d.open(
                fx.clone(),
                ch_a.clone(),
                vec![u_alice.clone(), u_bob.clone()],
                false,
                DetailsTab::Members,
                cx,
            );
            d.filter
                .update(cx, |state, cx| state.set_value("alice", window, cx));
            assert_eq!(d.needle(cx), "alice");
        });
        let _ = window.draw(cx);
    });

    // Reopen on channel B: `needle` must immediately clear on frame 0, and after the deferred
    // update runs the underlying textarea value itself must be empty so all members render.
    vcx.update(|window, cx| {
        details.update(cx, |d, cx| {
            d.open(
                fx.clone(),
                ch_b.clone(),
                vec![u_alice.clone(), u_bob.clone()],
                false,
                DetailsTab::Members,
                cx,
            );
            assert_eq!(
                d.needle(cx),
                "",
                "stale filter text must not filter the newly opened channel on frame 0"
            );
        });
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        let d = details.read(cx);
        assert_eq!(
            d.filter.read(cx).value().as_str(),
            "",
            "reopening ChannelDetails must clear the Find people textarea value"
        );
        assert!(!d.clear_filter_pending);
    });
    assert!(
        vcx.debug_bounds("details-member-1").is_some(),
        "both members must render once stale filter text is cleared"
    );
}
