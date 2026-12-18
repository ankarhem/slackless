use super::*;
use crate::StoreError;
use crate::query::{SearchFilters, SearchSort};
use crate::types::message::BotIcons;
use crate::types::{
    Attachment, Edited, File, FileId, Profile, Reaction, SectionKind, TopicPurpose, UserId,
};

fn ws() -> TeamId {
    TeamId::from("T1")
}

#[test]
fn lists_conversations_and_users_per_workspace() {
    let mut store = Store::open_in_memory().unwrap();
    let conv = |id: &str, name: &str| Conversation {
        id: ChannelId::from(id),
        name: Some(name.into()),
        ..Default::default()
    };
    store
        .upsert_conversation(&ws(), &conv("C2", "random"))
        .unwrap();
    store
        .upsert_conversation(&ws(), &conv("C1", "general"))
        .unwrap();
    store
        .upsert_conversation(&TeamId::from("T2"), &conv("C9", "other"))
        .unwrap();
    let ana = User {
        id: UserId::from("U1"),
        ..Default::default()
    };
    store.upsert_user(&ws(), &ana).unwrap();

    let ids: Vec<_> = store
        .conversations(&ws())
        .unwrap()
        .into_iter()
        .map(|c| c.id)
        .collect();
    assert_eq!(ids, [ChannelId::from("C1"), ChannelId::from("C2")]);
    let users: Vec<_> = store
        .users(&ws())
        .unwrap()
        .into_iter()
        .map(|u| u.id)
        .collect();
    assert_eq!(users, [UserId::from("U1")]);
    assert!(store.users(&TeamId::from("T2")).unwrap().is_empty());

    // A row whose JSON no longer decodes (a field type tightened by an upgrade) is skipped
    // instead of failing the whole list.
    store
        .conn
        .execute(
            r#"INSERT INTO "user" (workspace_id, id, name, is_bot, deleted, json, updated_at)
               VALUES (?1, 'U2', 'stale', 0, 0, '{"id": 2}', 0)"#,
            params![ws().as_str()],
        )
        .unwrap();
    let users: Vec<_> = store
        .users(&ws())
        .unwrap()
        .into_iter()
        .map(|u| u.id)
        .collect();
    assert_eq!(users, [UserId::from("U1")]);
}

fn general() -> ChannelId {
    ChannelId::from("C1")
}

fn msg(ts: &str, user: &str, text: &str) -> Message {
    Message {
        ts: Ts::from(ts),
        user: Some(UserId::from(user)),
        text: text.into(),
        ..Default::default()
    }
}

#[test]
fn local_state_round_trips_per_workspace() {
    let mut store = Store::open_in_memory().unwrap();
    let (a, b) = (TeamId::from("T1"), TeamId::from("T2"));
    assert_eq!(store.local(&a, "last_conversation").unwrap(), None);
    store.set_local(&a, "last_conversation", "C1").unwrap();
    store.set_local(&a, "last_conversation", "C2").unwrap();
    assert_eq!(
        store.local(&a, "last_conversation").unwrap().as_deref(),
        Some("C2")
    );
    assert_eq!(store.local(&b, "last_conversation").unwrap(), None);
}

#[test]
fn migrate_is_idempotent() {
    let mut store = Store::open_in_memory().unwrap();
    assert_eq!(store.schema_version().unwrap(), schema::SCHEMA_VERSION);
    store.migrate().unwrap();
    store.migrate().unwrap();
    assert_eq!(store.schema_version().unwrap(), schema::SCHEMA_VERSION);
    let tables: i64 = store
        .conn
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE name IN
             ('message_revision','message_current','message_fts','conversation','user',
              'team','channel_section','custom_emoji','prefs','local_state','offline_queue',
              'outbox','bot_profile','huddle_transcript','huddle_transcript_fts',
              'file_transcript','message_file','channel_history_floor')",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(tables, 18);
    let legacy_reaction: i64 = store
        .conn
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE name = 'reaction'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(legacy_reaction, 0);
}

#[test]
fn sections_follow_the_next_id_chain_and_append_leftovers() {
    let mut store = Store::open_in_memory().unwrap();
    let section = |id: &str, next: Option<&str>| ChannelSection {
        id: id.to_owned(),
        name: format!("section {id}"),
        kind: SectionKind::Standard,
        emoji: "rocket".to_owned(),
        next_id: next.map(str::to_owned),
        channel_ids: vec![ChannelId::from("C1"), ChannelId::from("D1")],
    };
    // Stored order c, b, a, d: a points at b and d at c, so a is the only section nothing
    // points at. Display: the chain a -> b, then leftovers c, d in stored order.
    store
        .replace_sections(
            &ws(),
            &[
                section("c", None),
                section("b", None),
                section("a", Some("b")),
                section("d", Some("c")),
            ],
        )
        .unwrap();

    let sections = store.sections(&ws()).unwrap();
    let ids: Vec<_> = sections.iter().map(|s| s.id.as_str()).collect();
    assert_eq!(ids, ["a", "b", "c", "d"]);
    assert_eq!(sections[0].name, "section a");
    assert_eq!(sections[0].emoji, "rocket");
    assert_eq!(
        sections[0].channel_ids,
        [ChannelId::from("C1"), ChannelId::from("D1")]
    );

    // A second replace swaps the whole set: stale sections disappear by omission.
    store
        .replace_sections(&ws(), &[section("e", None)])
        .unwrap();
    let ids: Vec<_> = store
        .sections(&ws())
        .unwrap()
        .into_iter()
        .map(|s| s.id)
        .collect();
    assert_eq!(ids, ["e".to_owned()]);
    assert!(store.sections(&TeamId::from("T2")).unwrap().is_empty());
}

#[test]
fn custom_emoji_resolves_aliases_and_drops_unresolvable() {
    let mut store = Store::open_in_memory().unwrap();
    let url = "https://emoji.example/party.png";
    store
        .replace_custom_emoji(
            &ws(),
            &[
                ("yay".to_owned(), "alias:party".to_owned()),
                ("party".to_owned(), url.to_owned()),
                ("meh".to_owned(), "alias:gone".to_owned()),
                ("empty".to_owned(), "alias:".to_owned()),
                ("loop".to_owned(), "alias:loop".to_owned()),
                ("ping".to_owned(), "alias:pong".to_owned()),
                ("pong".to_owned(), "alias:ping".to_owned()),
                ("chain".to_owned(), "alias:yay".to_owned()),
                ("plusone".to_owned(), "alias:thumbsup".to_owned()),
                ("plusone_chain".to_owned(), "alias:plusone".to_owned()),
            ],
        )
        .unwrap();

    // `custom_emoji` keeps only real image URLs (in name order); `chain` resolves through `yay`
    // to `party`; aliases of standard emoji, dangling and cyclic aliases are omitted.
    assert_eq!(
        store.custom_emoji(&ws()).unwrap(),
        vec![
            ("chain".to_owned(), url.to_owned()),
            ("party".to_owned(), url.to_owned()),
            ("yay".to_owned(), url.to_owned()),
        ]
    );
    assert!(store.custom_emoji(&TeamId::from("T2")).unwrap().is_empty());

    // `custom_emoji_entries` also reports aliases whose chain ends at a standard emoji
    // (including alias-of-alias), while dangling-to-nothing and cyclic aliases still drop.
    let standard = |name: &str| name == "thumbsup";
    assert_eq!(
        store.custom_emoji_entries(&ws(), standard).unwrap(),
        vec![
            ("chain".to_owned(), CustomEmoji::Image(url.to_owned())),
            ("party".to_owned(), CustomEmoji::Image(url.to_owned())),
            (
                "plusone".to_owned(),
                CustomEmoji::Alias("thumbsup".to_owned()),
            ),
            (
                "plusone_chain".to_owned(),
                CustomEmoji::Alias("thumbsup".to_owned()),
            ),
            ("yay".to_owned(), CustomEmoji::Image(url.to_owned())),
        ]
    );
    assert!(
        store
            .custom_emoji_entries(&TeamId::from("T2"), standard)
            .unwrap()
            .is_empty()
    );
    // An alias of a standard emoji is an emoji too (the caller knows the standard table).
    for (name, known) in [
        ("party", true),
        ("yay", true),
        ("chain", true),
        ("plusone", true),
        ("plusone_chain", true),
        ("meh", false),
        ("empty", false),
        ("loop", false),
        ("ping", false),
        ("pong", false),
        ("unknown", false),
        ("thumbsup", false),
    ] {
        assert_eq!(
            store.has_custom_emoji(&ws(), name, standard).unwrap(),
            known,
            "{name}"
        );
    }
    assert!(
        !store
            .has_custom_emoji(&TeamId::from("T2"), "party", standard)
            .unwrap()
    );
}

#[test]
fn team_and_prefs_round_trip() {
    let mut store = Store::open_in_memory().unwrap();
    assert!(store.team(&ws()).unwrap().is_none());
    assert!(store.prefs(&ws()).unwrap().is_none());

    let team = |name: &str| Team {
        id: TeamId::from("T1"),
        name: name.to_owned(),
        domain: "acme".to_owned(),
        ..Default::default()
    };
    store.upsert_team(&ws(), &team("Acme")).unwrap();
    store.upsert_team(&ws(), &team("Acme Inc")).unwrap();
    assert_eq!(store.team(&ws()).unwrap().unwrap().name, "Acme Inc");

    let prefs = serde_json::json!({"display_real_names": true});
    store.replace_prefs(&ws(), &prefs).unwrap();
    assert_eq!(store.prefs(&ws()).unwrap(), Some(prefs));
}

#[test]
fn connected_teams_list_behind_the_own_team() {
    let mut store = Store::open_in_memory().unwrap();
    assert!(store.teams(&ws()).unwrap().is_empty());

    let team = |id: &str, name: &str| Team {
        id: TeamId::from(id),
        name: name.to_owned(),
        domain: name.to_lowercase(),
        ..Default::default()
    };
    // The external org sorts before the own id, so a plain scan would shadow it.
    store.upsert_team(&ws(), &team("T0AEXT", "Zeta")).unwrap();
    store
        .upsert_team(&ws(), &team(ws().as_str(), "Acme"))
        .unwrap();
    store.upsert_team(&ws(), &team("T0BEXT", "Beta")).unwrap();

    assert_eq!(
        store.team(&ws()).unwrap().unwrap().name,
        "Acme",
        "the own record stays answerable with connected teams stored beside it"
    );
    let names: Vec<_> = store
        .teams(&ws())
        .unwrap()
        .into_iter()
        .map(|team| team.name)
        .collect();
    assert_eq!(names, ["Acme", "Beta", "Zeta"], "own first, then by name");
}

#[test]
fn member_team_ids_lists_only_external_distinct_teams() {
    let mut store = Store::open_in_memory().unwrap();
    let user = |id: &str, team: Option<&str>| User {
        id: UserId::from(id),
        team_id: team.map(TeamId::from),
        ..Default::default()
    };
    store.upsert_user(&ws(), &user("U1", Some("T1"))).unwrap();
    store
        .upsert_user(&ws(), &user("U2", Some("T0EXT")))
        .unwrap();
    store
        .upsert_user(&ws(), &user("U3", Some("T0EXT")))
        .unwrap();
    store.upsert_user(&ws(), &user("U4", None)).unwrap();

    let members = ["U1", "U2", "U3", "U4", "U9", "USLACKBOT"]
        .map(UserId::from)
        .to_vec();
    assert_eq!(
        store.member_team_ids(&ws(), &members).unwrap(),
        vec![TeamId::from("T0EXT")],
        "own team, duplicates, missing profiles and USLACKBOT never list"
    );
}

#[test]
fn upsert_round_trips_through_channel_history() {
    let mut store = Store::open_in_memory().unwrap();
    let first = msg("1700000000.000100", "U1", "first");
    let second = msg("1700000001.000200", "U2", "second");
    let mut reply = msg("1700000002.000300", "U1", "in thread");
    reply.thread_ts = Some(first.ts.clone());
    for m in [&second, &first, &reply] {
        store.upsert_message(&ws(), &general(), m).unwrap();
    }
    // Re-observing a message is a no-op for the log.
    store.upsert_message(&ws(), &general(), &first).unwrap();

    let history = store.channel_history(&ws(), &general(), None, 50).unwrap();
    let texts: Vec<_> = history.iter().map(|m| m.message.text.as_str()).collect();
    assert_eq!(texts, ["first", "second"]);
    assert_eq!(history[0].message.channel, Some(general()));
    assert!(!history[0].deleted);
    assert_eq!(history[0].message.ts, first.ts);

    let older = store
        .channel_history(&ws(), &general(), Some(&second.ts), 50)
        .unwrap();
    assert_eq!(older.len(), 1);
    let thread = store.thread_replies(&ws(), &general(), &first.ts).unwrap();
    assert_eq!(thread.len(), 2);
    assert_eq!(
        store.revisions(&ws(), &general(), &first.ts).unwrap().len(),
        1
    );
}

/// The forward and range reads a detached far-back view pages with: bounds are exclusive above
/// and after, inclusive at `min_ts`; thread replies and other channels never count.
#[test]
fn forward_and_range_history_reads_respect_bounds_order_and_channel_level_rows() {
    let mut store = Store::open_in_memory().unwrap();
    let other = ChannelId::from("C0OTHER");
    let ts = |n: u32| Ts::from(format!("17000000{n:02}.000100").as_str());
    for n in [3, 1, 4, 2] {
        let m = msg(ts(n).as_str(), "U1", &format!("m{n}"));
        store.upsert_message(&ws(), &general(), &m).unwrap();
    }
    let mut reply = msg(ts(5).as_str(), "U1", "reply");
    reply.thread_ts = Some(ts(2));
    store.upsert_message(&ws(), &general(), &reply).unwrap();
    let stray = msg(ts(0).as_str(), "U1", "elsewhere");
    store.upsert_message(&ws(), &other, &stray).unwrap();

    let after = |from: u32, limit| -> Vec<String> {
        (store
            .channel_history_after(&ws(), &general(), &ts(from), limit)
            .unwrap())
        .into_iter()
        .map(|m| m.message.text)
        .collect()
    };
    assert_eq!(after(2, 50), ["m3", "m4"]);
    assert_eq!(after(1, 2), ["m2", "m3"]);
    assert!(after(4, 50).is_empty());

    let oldest = store.oldest_channel_message(&ws(), &general()).unwrap();
    assert_eq!(oldest, Some(ts(1)));
    let none = store.oldest_channel_message(&ws(), &ChannelId::from("C0EMPTY"));
    assert_eq!(none.unwrap(), None);

    for (min, before, limit, expected) in [
        (1, None, 50, 4),
        (2, Some(4), 50, 2),
        (2, Some(2), 50, 0),
        (1, None, 3, 3),
        (5, None, 50, 0),
    ] {
        let before = before.map(ts);
        let count = store
            .count_channel_messages_in_range(&ws(), &general(), &ts(min), before.as_ref(), limit)
            .unwrap();
        assert_eq!(count, expected, "min {min} before {before:?} limit {limit}");
    }

    let mut by_ts: Vec<String> = (store
        .messages_by_ts(&ws(), &general(), &[ts(4), ts(0), ts(5), ts(9)])
        .unwrap())
    .into_iter()
    .map(|m| m.message.text)
    .collect();
    by_ts.sort();
    assert_eq!(by_ts, ["m4", "reply"]);
    assert!(
        store
            .messages_by_ts(&ws(), &general(), &[])
            .unwrap()
            .is_empty()
    );
}

#[test]
fn latest_messages_picks_each_channels_newest_top_level() {
    let mut store = Store::open_in_memory().unwrap();
    let (dm1, dm2) = (ChannelId::from("D1"), ChannelId::from("D2"));
    let older = msg("1700000000.000100", "U1", "older");
    let newest = msg("1700000002.000200", "U2", "newest");
    let mut reply = msg("1700000003.000300", "U1", "in thread");
    reply.thread_ts = Some(newest.ts.clone());
    for m in [&older, &newest, &reply] {
        store.upsert_message(&ws(), &dm1, m).unwrap();
    }
    store
        .upsert_message(&ws(), &dm2, &msg("1700000001.000100", "U2", "other dm"))
        .unwrap();
    // Another workspace's message must not leak into the batch.
    store
        .upsert_message(
            &TeamId::from("T2"),
            &dm1,
            &msg("1800000000.000000", "U1", "elsewhere"),
        )
        .unwrap();

    let latest = store
        .latest_messages(&ws(), &[dm1.clone(), dm2.clone(), ChannelId::from("D3")])
        .unwrap();
    assert_eq!(
        latest.len(),
        2,
        "only the asked channels; empty D3 stays absent"
    );
    assert_eq!(
        latest[&dm1].message.text, "newest",
        "a reply is not top-level"
    );
    assert!(!latest[&dm1].deleted);
    assert_eq!(latest[&dm1].message.channel, Some(dm1.clone()));
    assert_eq!(latest[&dm2].message.text, "other dm");

    // A deleted message is never the latest: dm2's only message gone, it has none.
    store
        .record_deletion(&ws(), &dm2, &Ts::from("1700000001.000100"), None, None)
        .unwrap();
    let latest = store
        .latest_messages(&ws(), &[dm1.clone(), dm2.clone()])
        .unwrap();
    assert!(!latest.contains_key(&dm2));
    assert!(latest.contains_key(&dm1));

    assert!(store.latest_messages(&ws(), &[]).unwrap().is_empty());
}

#[test]
fn multi_row_reads_skip_a_stored_row_that_no_longer_decodes() {
    let mut store = Store::open_in_memory().unwrap();
    let fresh = msg("1700000001.000100", "U1", "fresh rocket");
    store.upsert_message(&ws(), &general(), &fresh).unwrap();
    // Rows an older build wrote before `reply_count` became a `u32`: one older than `fresh` in
    // C1, and the newest (only) message of D1.
    let stale = Ts::from("1700000000.000100");
    let dm = ChannelId::from("D1");
    for (channel, ts) in [("C1", stale.as_str()), ("D1", "1700000002.000100")] {
        let json = format!(r#"{{"ts":"{ts}","text":"stale rocket","reply_count":"many"}}"#);
        store
            .conn
            .execute(
                "INSERT INTO message_current
                 (workspace_id, channel_id, ts, ts_key, edit_ts, user_id, text, file_names,
                  deleted, has_link, has_file, is_pinned, reply_count, json, updated_at)
                 VALUES ('T1', ?1, ?2, ?3, '', 'U1', 'stale rocket', '', 0, 0, 0, 0, NULL, ?4, 100)",
                params![channel, ts, ts_key(&Ts::from(ts)), json],
            )
            .unwrap();
    }

    let texts = |found: Vec<StoredMessage>| -> Vec<String> {
        found.into_iter().map(|m| m.message.text).collect()
    };
    // In order: channel_history, search, latest_messages over C1 and D1, and messages_by_keys
    // over both C1 rows. Each keeps the message that still decodes.
    let found = [
        store
            .channel_history(&ws(), &general(), None, 10)
            .map(texts),
        store
            .search(&ws(), &SearchQuery::parse("rocket"), 10)
            .map(texts),
        store
            .latest_messages(&ws(), &[general(), dm])
            .map(|m| texts(m.into_values().collect())),
        store
            .messages_by_keys(&ws(), &[(general(), fresh.ts.clone()), (general(), stale)])
            .map(|m| texts(m.into_values().collect())),
    ]
    .map(|read| read.map_err(|error| error.to_string()));
    let fresh_only: [Result<Vec<String>, String>; 4] =
        std::array::from_fn(|_| Ok(vec!["fresh rocket".to_owned()]));
    assert_eq!(found, fresh_only);
}

#[test]
fn member_counts_split_humans_apps_and_drop_the_gone() {
    let mut store = Store::open_in_memory().unwrap();
    let user = |id: &str, bot: bool, deleted: bool| User {
        id: UserId::from(id),
        is_bot: bot,
        deleted,
        ..Default::default()
    };
    store.upsert_user(&ws(), &user("U1", false, false)).unwrap();
    store
        .upsert_user(&ws(), &user("UBOT", true, false))
        .unwrap();
    store
        .upsert_user(&ws(), &user("UDEADBOT", true, true))
        .unwrap();
    store
        .upsert_user(&ws(), &user("UGONE", false, true))
        .unwrap();

    let members = [
        "U1",
        "UBOT",
        "UDEADBOT",
        "UGONE",
        // No stored profile: an unknown person is still a person.
        "UEXT",
        // The workspace bot is neither a human nor an app.
        "USLACKBOT",
    ]
    .map(UserId::from)
    .to_vec();

    assert_eq!(
        store.member_counts(&ws(), &members).unwrap(),
        MemberCounts { humans: 2, apps: 1 }
    );
    // Another workspace's profiles never leak in: everyone is an unknown human there.
    assert_eq!(
        store.member_counts(&TeamId::from("T2"), &members).unwrap(),
        MemberCounts { humans: 5, apps: 0 }
    );
    assert_eq!(
        store
            .member_counts(&ws(), &[UserId::from("USLACKBOT")])
            .unwrap(),
        MemberCounts::default()
    );
}

#[test]
fn channels_with_messages_counts_deleted_ones_as_stored() {
    let mut store = Store::open_in_memory().unwrap();
    let dm1 = ChannelId::from("D1");
    store
        .upsert_message(&ws(), &dm1, &msg("1700000000.000100", "U1", "only one"))
        .unwrap();
    let dm2 = ChannelId::from("D2");
    store
        .upsert_message(&ws(), &dm2, &msg("1700000001.000100", "U1", "soon gone"))
        .unwrap();
    store
        .record_deletion(&ws(), &dm2, &Ts::from("1700000001.000100"), None, None)
        .unwrap();

    let asked = [dm1.clone(), dm2.clone(), ChannelId::from("D3")];
    assert_eq!(
        store.channels_with_messages(&ws(), &asked).unwrap(),
        [dm1, dm2].into_iter().collect(),
        "D2's deleted message still means its history was fetched once"
    );
    assert!(store.channels_with_messages(&ws(), &[]).unwrap().is_empty());
}

#[test]
fn set_channel_memberships_flips_channel_rows_only_and_only_once() {
    let mut store = Store::open_in_memory().unwrap();
    let channel = |id: &str, member: bool, private: bool| Conversation {
        id: ChannelId::from(id),
        is_channel: !private,
        is_private: private,
        is_member: member,
        ..Default::default()
    };
    store
        .upsert_conversation(&ws(), &channel("C1", false, false))
        .unwrap();
    store
        .upsert_conversation(&ws(), &channel("C2", true, false))
        .unwrap();
    store
        .upsert_conversation(&ws(), &channel("C3", true, true))
        .unwrap();
    store
        .upsert_conversation(
            &ws(),
            &Conversation {
                id: ChannelId::from("M1"),
                is_mpim: true,
                is_member: true,
                ..Default::default()
            },
        )
        .unwrap();

    let mut flipped = store
        .set_channel_memberships(&ws(), &[ChannelId::from("C1")])
        .unwrap();
    flipped.sort();
    assert_eq!(
        flipped,
        vec![
            ChannelId::from("C1"),
            ChannelId::from("C2"),
            ChannelId::from("C3"),
        ],
        "joiner up, both leavers down"
    );
    let read = |store: &Store, id: &str| {
        store
            .conversation(&ws(), &ChannelId::from(id))
            .unwrap()
            .unwrap_or_else(|| panic!("{id} stored"))
    };
    assert!(
        read(&store, "C1").is_member,
        "the json copy follows the column"
    );
    assert!(!read(&store, "C2").is_member);
    assert!(!read(&store, "C3").is_member);
    assert!(read(&store, "M1").is_member, "group DM rows are untouched");

    // An unchanged pass rewrites nothing: no flips, not even updated_at.
    let stamps = |store: &Store| -> Vec<(String, i64)> {
        let mut stmt = store
            .conn
            .prepare("SELECT id, updated_at FROM conversation ORDER BY id")
            .unwrap();
        let rows = stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))
            .unwrap();
        rows.collect::<rusqlite::Result<_>>().unwrap()
    };
    let before = stamps(&store);
    assert!(
        store
            .set_channel_memberships(&ws(), &[ChannelId::from("C1")])
            .unwrap()
            .is_empty()
    );
    assert_eq!(stamps(&store), before, "no churn when nothing flips");

    // An empty membership list resets every channel row.
    let flipped = store.set_channel_memberships(&ws(), &[]).unwrap();
    assert_eq!(flipped, vec![ChannelId::from("C1")]);
    assert!(!read(&store, "C1").is_member);
    assert!(read(&store, "M1").is_member);
}

#[test]
fn edit_appends_revision_and_updates_current() {
    let mut store = Store::open_in_memory().unwrap();
    let original = msg("1700000000.000100", "U1", "teh original");
    store.upsert_message(&ws(), &general(), &original).unwrap();
    let mut edited = msg("1700000000.000100", "U1", "the edited");
    edited.edited = Some(Edited {
        user: Some(UserId::from("U1")),
        ts: Ts::from("1700000050.000000"),
    });
    store.upsert_message(&ws(), &general(), &edited).unwrap();
    // A stale observation of the original must not roll the current state back.
    store.upsert_message(&ws(), &general(), &original).unwrap();

    let history = store.channel_history(&ws(), &general(), None, 10).unwrap();
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].message.text, "the edited");

    let revisions = store.revisions(&ws(), &general(), &original.ts).unwrap();
    let texts: Vec<_> = revisions.iter().map(|r| r.message.text.as_str()).collect();
    assert_eq!(texts, ["teh original", "the edited"]);
    assert_eq!(revisions[1].edit_ts, "1700000050.000000");

    // Search follows the current text only.
    assert!(
        store
            .search(&ws(), &SearchQuery::parse("teh"), 10)
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        store
            .search(&ws(), &SearchQuery::parse("edited"), 10)
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn deletion_keeps_original_content_in_log() {
    let mut store = Store::open_in_memory().unwrap();
    let original = msg("1700000000.000100", "U1", "secret plans");
    store.upsert_message(&ws(), &general(), &original).unwrap();
    store
        .record_deletion(
            &ws(),
            &general(),
            &original.ts,
            Some(&Ts::from("1700000099.000000")),
            None,
        )
        .unwrap();
    // Late history replay does not resurrect it.
    store.upsert_message(&ws(), &general(), &original).unwrap();

    let history = store.channel_history(&ws(), &general(), None, 10).unwrap();
    assert_eq!(history.len(), 1);
    assert!(history[0].deleted);
    assert_eq!(history[0].message.text, "secret plans");

    let revisions = store.revisions(&ws(), &general(), &original.ts).unwrap();
    assert_eq!(revisions.len(), 2);
    assert!(!revisions[0].deleted);
    assert_eq!(revisions[0].message.text, "secret plans");
    assert!(revisions[1].deleted);
    assert_eq!(revisions[1].message.text, "secret plans");

    // The log refuses mutation.
    assert!(
        store
            .conn
            .execute("DELETE FROM message_revision", [])
            .is_err()
    );
    assert!(
        store
            .search(&ws(), &SearchQuery::parse("secret"), 10)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn fts_search_with_modifiers() {
    let mut store = Store::open_in_memory().unwrap();
    store
        .upsert_conversation(
            &ws(),
            &Conversation {
                id: general(),
                name: Some("general".into()),
                is_channel: true,
                ..Default::default()
            },
        )
        .unwrap();
    store
        .upsert_user(
            &ws(),
            &User {
                id: UserId::from("U2"),
                name: "ana".into(),
                ..Default::default()
            },
        )
        .unwrap();
    let mut deploy = msg(
        "1704153600.000100",
        "U2",
        "Deploying the rocket today https://x.io",
    );
    deploy.reactions = vec![Reaction {
        name: "rocket".into(),
        count: 1,
        users: vec![UserId::from("U1")],
    }];
    let mut report = msg("1704240000.000100", "U1", "rocket report attached");
    report.files = vec![File {
        id: FileId::from("F1"),
        name: Some("launch-metrics.pdf".into()),
        ..Default::default()
    }];
    store.upsert_message(&ws(), &general(), &deploy).unwrap();
    store.upsert_message(&ws(), &general(), &report).unwrap();
    store
        .upsert_message(
            &ws(),
            &ChannelId::from("C2"),
            &msg("1704240001.0", "U2", "rocket elsewhere"),
        )
        .unwrap();

    let texts = |q: &str| -> Vec<String> {
        store
            .search(&ws(), &SearchQuery::parse(q), 10)
            .unwrap()
            .into_iter()
            .map(|m| m.message.text)
            .collect()
    };
    assert_eq!(texts("deploying").len(), 1);
    assert_eq!(texts("rocket").len(), 3);
    assert_eq!(texts("rocket in:general").len(), 2);
    assert_eq!(
        texts("rocket in:#general from:@ana"),
        ["Deploying the rocket today https://x.io"]
    );
    assert_eq!(texts("rocket in:C2 from:U2"), ["rocket elsewhere"]);
    assert_eq!(texts("launch"), ["rocket report attached"]);
    assert_eq!(texts("has:file").len(), 1);
    assert_eq!(
        texts("has:link"),
        ["Deploying the rocket today https://x.io"]
    );
    assert_eq!(texts("has:reaction").len(), 1);
    assert_eq!(
        texts("rocket after:2024-01-02 in:general"),
        ["rocket report attached"]
    );
    assert_eq!(
        texts("rocket before:2024-01-03"),
        ["Deploying the rocket today https://x.io"]
    );
    assert!(texts("nonexistentword").is_empty());
    assert!(
        texts(r#"rocket" OR "x"#).is_empty(),
        "FTS syntax in input is literal"
    );
}

#[test]
fn filter_chip_constraints() {
    let mut store = Store::open_in_memory().unwrap();
    store
        .upsert_conversation(
            &ws(),
            &Conversation {
                id: general(),
                name: Some("general".into()),
                is_channel: true,
                ..Default::default()
            },
        )
        .unwrap();
    let mut mention = msg("1704153600.000100", "U2", "ping <@U1> about the rocket");
    mention.thread_ts = Some(Ts::from("1704153600.000000"));
    let plain = msg("1704240000.000100", "U1", "plain rocket");
    let top = msg("1704240010.000100", "U2", "top-level rocket <@U2>");
    store.upsert_message(&ws(), &general(), &mention).unwrap();
    store.upsert_message(&ws(), &general(), &plain).unwrap();
    store.upsert_message(&ws(), &general(), &top).unwrap();

    let found = |filters: SearchFilters| -> Vec<String> {
        let mut query = SearchQuery::parse("rocket");
        query.filters = filters;
        store
            .search(&ws(), &query, 10)
            .unwrap()
            .into_iter()
            .map(|m| m.message.text)
            .collect()
    };
    let threads = SearchFilters {
        threads_only: true,
        ..Default::default()
    };
    assert_eq!(found(threads), ["ping <@U1> about the rocket"]);
    let mentions_me = SearchFilters {
        includes_user: Some("U1".into()),
        ..Default::default()
    };
    assert_eq!(found(mentions_me), ["ping <@U1> about the rocket"]);
    let both = SearchFilters {
        includes_user: Some("U1".into()),
        threads_only: true,
        ..Default::default()
    };
    assert_eq!(found(both).len(), 1);
    let nobody = SearchFilters {
        includes_user: Some("U9".into()),
        ..Default::default()
    };
    assert!(found(nobody).is_empty());
}

#[test]
fn recent_messages_by_user_returns_newest_undeleted_for_user() {
    let mut store = Store::open_in_memory().unwrap();
    let m1 = msg("1700000001.000100", "U1", "first");
    let m2 = msg("1700000002.000100", "U2", "other user");
    let m3 = msg("1700000003.000100", "U1", "second");
    let m4 = msg("1700000004.000100", "U1", "deleted one");
    store.upsert_message(&ws(), &general(), &m1).unwrap();
    store.upsert_message(&ws(), &general(), &m2).unwrap();
    store
        .upsert_message(&ws(), &ChannelId::from("C2"), &m3)
        .unwrap();
    store.upsert_message(&ws(), &general(), &m4).unwrap();
    store
        .record_deletion(&ws(), &general(), &m4.ts, None, Some(&m4))
        .unwrap();

    let rows = store
        .recent_messages_by_user(&ws(), &UserId::from("U1"), 10)
        .unwrap();
    let texts: Vec<&str> = rows.iter().map(|r| r.message.text.as_str()).collect();
    assert_eq!(texts, ["second", "first"]);
}

#[test]
fn ts_key_is_numeric() {
    assert_eq!(
        ts_key(&Ts::from("1700000000.000100")),
        1_700_000_000_000_100
    );
    assert_eq!(ts_key(&Ts::from("1700000000.1")), 1_700_000_000_100_000);
    assert_eq!(ts_key(&Ts::from("1700000000")), 1_700_000_000_000_000);
}

#[test]
fn stats_vacuum_and_offline_queue_round_trip() {
    let mut store = Store::open_in_memory().unwrap();
    let m1 = msg("1700000001.000100", "U1", "hello storage");
    store.upsert_message(&ws(), &general(), &m1).unwrap();
    let id1 = store.enqueue_offline(&ws(), "{\"a\":1}").unwrap();
    let id2 = store.enqueue_offline(&ws(), "{\"b\":2}").unwrap();
    assert!(id2 > id1);

    let stats = store.stats(&ws()).unwrap();
    assert_eq!(stats.messages, 1);
    assert_eq!(stats.revisions, 1);
    assert_eq!(stats.offline_queued, 2);
    assert!(stats.db_bytes() > 0);
    let breakdown = store.storage_breakdown(&ws(), 5).unwrap();
    assert_eq!(breakdown.top_channels.len(), 1);
    assert_eq!(breakdown.top_channels[0].0, "C1");
    assert_eq!(breakdown.top_channels[0].2, 1);

    assert_eq!(
        store.list_offline(&ws()).unwrap(),
        vec![(id1, "{\"a\":1}".to_owned()), (id2, "{\"b\":2}".to_owned())]
    );
    store.delete_offline(&ws(), id1).unwrap();
    assert_eq!(
        store.list_offline(&ws()).unwrap(),
        vec![(id2, "{\"b\":2}".to_owned())]
    );
    store.clear_offline(&ws()).unwrap();
    assert!(store.list_offline(&ws()).unwrap().is_empty());

    let mut thread_root = msg("1700000002.000100", "U1", "thread starter");
    thread_root.reply_count = Some(3);
    store
        .upsert_message(&ws(), &general(), &thread_root)
        .unwrap();
    let threads = store.recent_threads(&ws(), None, 10).unwrap();
    assert_eq!(threads.len(), 1);
    assert_eq!(threads[0].message.text, "thread starter");
    assert!(
        store
            .recent_threads(&ws(), Some(&ChannelId::from("C9")), 10)
            .unwrap()
            .is_empty()
    );

    store.vacuum().unwrap();
}

#[test]
fn all_local_and_read_only_wal_reader_see_committed_writes() {
    let dir = std::env::temp_dir().join(format!("slackless-store-ro-test-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join("test.sqlite");
    let _ = std::fs::remove_file(&path);

    let mut writer = Store::open(&path).unwrap();
    let reader = Store::open_read_only(&path).unwrap();
    writer.set_local(&ws(), "font", "Lato").unwrap();
    writer.set_local(&ws(), "zoom", "3").unwrap();
    let all = reader.all_local(&ws()).unwrap();
    assert_eq!(all.get("font").map(String::as_str), Some("Lato"));
    assert_eq!(all.get("zoom").map(String::as_str), Some("3"));

    drop(reader);
    drop(writer);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn compressed_json_round_trips_and_vacuum_compacts_legacy_text() {
    let mut store = Store::open_in_memory().unwrap();
    let long_text = "Slackless archive payload compression test ".repeat(24);
    let m1 = msg("1700000100.000100", "U1", &long_text);
    store.upsert_message(&ws(), &general(), &m1).unwrap();

    // Untouched original lives in `message_current` as a compressed BLOB without duplicating
    // into `message_revision`, yet `revisions()` still returns the single original revision.
    let kind: String = store
        .conn
        .query_row(
            "SELECT typeof(json) FROM message_current WHERE ts = '1700000100.000100'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(kind, "blob");
    let rev_count: i64 = store
        .conn
        .query_row("SELECT count(*) FROM message_revision", [], |r| r.get(0))
        .unwrap();
    assert_eq!(rev_count, 0);
    let revs = store.revisions(&ws(), &general(), &m1.ts).unwrap();
    assert_eq!(revs.len(), 1);
    assert_eq!(revs[0].message.text, long_text);

    // Simulate a legacy uncompressed TEXT row and verify `vacuum()` compresses it in place.
    let legacy_json = serde_json::to_string(&m1).unwrap();
    store
        .conn
        .execute(
            "UPDATE message_current SET json = ?1 WHERE ts = '1700000100.000100'",
            params![legacy_json],
        )
        .unwrap();
    store.vacuum().unwrap();
    let kind_after: String = store
        .conn
        .query_row(
            "SELECT typeof(json) FROM message_current WHERE ts = '1700000100.000100'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(kind_after, "blob");
    let hist = store.channel_history(&ws(), &general(), None, 10).unwrap();
    assert_eq!(hist.len(), 1);
    assert_eq!(hist[0].message.text, long_text);
}

#[test]
fn chunked_in_queries_and_batch_upserts_handle_large_sets() {
    let mut store = Store::open_in_memory().unwrap();
    let n = 1_100usize;
    let users: Vec<User> = (0..n)
        .map(|i| User {
            id: UserId::from(format!("U{i:05}")),
            name: format!("user{i}"),
            is_bot: i.is_multiple_of(10),
            deleted: i.is_multiple_of(25),
            team_id: Some(if i.is_multiple_of(50) {
                TeamId::from("TEXTERNAL")
            } else {
                ws()
            }),
            ..Default::default()
        })
        .collect();
    let convs: Vec<Conversation> = (0..n)
        .map(|i| Conversation {
            id: ChannelId::from(format!("C{i:05}")),
            name: Some(format!("chan-{i}")),
            is_channel: true,
            is_member: i % 2 == 0,
            ..Default::default()
        })
        .collect();

    store.upsert_users(&ws(), &users).unwrap();
    store.upsert_conversations(&ws(), &convs).unwrap();

    let user_ids: Vec<UserId> = users.iter().map(|u| u.id.clone()).collect();
    let counts = store.member_counts(&ws(), &user_ids).unwrap();
    assert!(counts.humans > 0 && counts.apps > 0);
    let ext_teams = store.member_team_ids(&ws(), &user_ids).unwrap();
    assert_eq!(ext_teams, vec![TeamId::from("TEXTERNAL")]);

    let chan_ids: Vec<ChannelId> = convs.iter().map(|c| c.id.clone()).collect();
    let flags = store.member_flags(&ws(), &chan_ids).unwrap();
    assert_eq!(flags.len(), n / 2);

    // Flip memberships via temp-table path (> SQL_IN_CHUNK) so only odd channels are members.
    let odd_ids: Vec<ChannelId> = chan_ids
        .iter()
        .enumerate()
        .filter(|(i, _)| i % 2 == 1)
        .map(|(_, id)| id.clone())
        .collect();
    let flipped = store.set_channel_memberships(&ws(), &odd_ids).unwrap();
    assert_eq!(flipped.len(), n);
    assert_eq!(store.member_flags(&ws(), &chan_ids).unwrap().len(), n / 2);

    // Batch upsert_messages + single-row PK Store::message lookup + chunked channels_with_messages.
    let batch = vec![
        msg("1700001001.000100", "U00001", "batch one"),
        msg("1700001002.000100", "U00002", "batch two"),
    ];
    store.upsert_messages(&ws(), &chan_ids[0], &batch).unwrap();
    let found = store
        .message(&ws(), &chan_ids[0], &Ts::from("1700001002.000100"))
        .unwrap()
        .expect("single-row PK lookup finds stored message");
    assert_eq!(found.message.text, "batch two");
    let with_msgs = store.channels_with_messages(&ws(), &chan_ids).unwrap();
    assert_eq!(with_msgs.len(), 1);
    assert!(with_msgs.contains(&chan_ids[0]));
}

#[test]
fn ephemeral_messages_stay_uncompressed_through_vacuum_and_drop_ephemeral_removes_small_and_large()
{
    let mut store = Store::open_in_memory().unwrap();

    // Helper checks both first-class `is_ephemeral` field and legacy `extra["is_ephemeral"]`.
    let mut field_eph = msg("1700000001.000100", "U1", "ephemeral field");
    field_eph.is_ephemeral = true;
    assert!(is_ephemeral_message(&field_eph));

    let mut extra_eph = msg("1700000002.000100", "U1", "ephemeral extra");
    extra_eph
        .extra
        .insert("is_ephemeral".into(), serde_json::Value::Bool(true));
    assert!(is_ephemeral_message(&extra_eph));
    assert!(!is_ephemeral_message(&msg(
        "1700000003.000100",
        "U1",
        "normal"
    )));

    // 1. Large (>=160B) ephemeral message with an attachment (the exact case the bug broke).
    let mut large_eph = msg(
        "1700000010.000100",
        "U1",
        &"Only visible to you preview payload ".repeat(12),
    );
    large_eph.is_ephemeral = true;
    large_eph.attachments.push(Attachment {
        title: Some("Giphy preview".into()),
        text: Some("Click Send or Shuffle ".repeat(10)),
        from_url: Some("https://giphy.example/abc".into()),
        ..Default::default()
    });
    store.upsert_message(&ws(), &general(), &large_eph).unwrap();

    // 2. Small (<160B) ephemeral row stored directly as compact TEXT JSON.
    let small_eph_json = r#"{"ts":"1700000011.000100","text":"ephemeral hi","is_ephemeral":true}"#;
    assert!(small_eph_json.len() < 160);
    store
        .conn
        .execute(
            "INSERT INTO message_current
             (workspace_id, channel_id, ts, ts_key, edit_ts, user_id, text, file_names, deleted,
              has_link, has_file, is_pinned, reply_count, json, updated_at)
             VALUES
             ('T1','C1','1700000011.000100',1700000011000100,'','U1','ephemeral hi','',0,0,0,0,NULL,?1,100)",
            params![small_eph_json],
        )
        .unwrap();

    // 3. Large non-ephemeral legacy TEXT row (should be compressed by vacuum()).
    let large_normal = msg(
        "1700000012.000100",
        "U1",
        &"Regular archived channel message ".repeat(16),
    );
    store
        .upsert_message(&ws(), &general(), &large_normal)
        .unwrap();
    let legacy_normal_json = serde_json::to_string(&large_normal).unwrap();
    assert!(legacy_normal_json.len() >= 160);
    store
        .conn
        .execute(
            "UPDATE message_current SET json = ?1 WHERE ts = '1700000012.000100'",
            params![legacy_normal_json],
        )
        .unwrap();

    // 4. >=160B incompressible non-ephemeral row (random high-entropy ASCII so zlib cannot beat
    //    the 16-byte threshold; vacuum() must leave it as TEXT).
    let mut state: u64 = 0x9e37_79b9_7f4a_7c15;
    let alphabet: &[u8] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz!#$%&()*+,-./:;<=>?@[]^_`{|}~";
    let mut entropy = String::with_capacity(140);
    for _ in 0..140 {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        let idx = ((state >> 33) as usize) % alphabet.len();
        entropy.push(alphabet[idx] as char);
    }
    let incompressible_json = format!(r#"{{"ts":"1700000013.000100","text":"{entropy}"}}"#);
    assert!(incompressible_json.len() >= 160);
    assert!(
        matches!(
            encode_json_value(&incompressible_json, false),
            SqlValue::Text(_)
        ),
        "test fixture must be incompressible"
    );
    store
        .conn
        .execute(
            "INSERT INTO message_current
             (workspace_id, channel_id, ts, ts_key, edit_ts, user_id, text, file_names, deleted,
              has_link, has_file, is_pinned, reply_count, json, updated_at)
             VALUES
             ('T1','C1','1700000013.000100',1700000013000100,'','U1',?1,'',0,0,0,0,NULL,?2,100)",
            params![entropy, incompressible_json],
        )
        .unwrap();

    // 5. Ephemeral message in another workspace (must not be dropped when dropping T1).
    let mut other_ws_eph = msg("1700000014.000100", "U1", "other workspace ephemeral");
    other_ws_eph.is_ephemeral = true;
    store
        .upsert_message(&TeamId::from("T2"), &general(), &other_ws_eph)
        .unwrap();

    let json_type = |store: &Store, ts: &str| -> String {
        store
            .conn
            .query_row(
                "SELECT typeof(json) FROM message_current WHERE ts = ?1",
                [ts],
                |r| r.get(0),
            )
            .unwrap()
    };

    // Before vacuum: both ephemerals are stored as uncompressed TEXT.
    assert_eq!(json_type(&store, "1700000010.000100"), "text");
    assert_eq!(json_type(&store, "1700000011.000100"), "text");
    assert_eq!(json_type(&store, "1700000012.000100"), "text");
    assert_eq!(json_type(&store, "1700000013.000100"), "text");

    // Vacuum compresses the >=160B non-ephemeral row, but leaves both ephemerals & the
    // incompressible row as TEXT.
    store.vacuum().unwrap();
    assert_eq!(json_type(&store, "1700000010.000100"), "text");
    assert_eq!(json_type(&store, "1700000011.000100"), "text");
    assert_eq!(json_type(&store, "1700000012.000100"), "blob");
    assert_eq!(json_type(&store, "1700000013.000100"), "text");

    // drop_ephemeral removes both small and large ephemerals in T1, bumps revision, and keeps
    // non-ephemerals and T2 ephemerals intact.
    let rev_before = Store::message_revision();
    let dropped = store.drop_ephemeral(&ws()).unwrap();
    assert_eq!(dropped, 2);
    assert!(Store::message_revision() > rev_before);
    assert_eq!(store.drop_ephemeral(&ws()).unwrap(), 0);

    assert!(
        store
            .message(&ws(), &general(), &Ts::from("1700000010.000100"))
            .unwrap()
            .is_none()
    );
    assert!(
        store
            .message(&ws(), &general(), &Ts::from("1700000011.000100"))
            .unwrap()
            .is_none()
    );
    assert!(
        store
            .message(&ws(), &general(), &Ts::from("1700000012.000100"))
            .unwrap()
            .is_some()
    );
    assert!(
        store
            .message(&ws(), &general(), &Ts::from("1700000013.000100"))
            .unwrap()
            .is_some()
    );
    assert!(
        store
            .message(
                &TeamId::from("T2"),
                &general(),
                &Ts::from("1700000014.000100")
            )
            .unwrap()
            .is_some()
    );
}

#[test]
fn search_sorted_relevance_exclusions_wildcards_null_user_and_modifiers() {
    let mut store = Store::open_in_memory().unwrap();

    for (id, name) in [("C1", "general"), ("C2", "alerts"), ("C3", "deploys")] {
        store
            .upsert_conversation(
                &ws(),
                &Conversation {
                    id: ChannelId::from(id),
                    name: Some(name.into()),
                    is_channel: true,
                    ..Default::default()
                },
            )
            .unwrap();
    }

    store
        .upsert_user(
            &ws(),
            &User {
                id: UserId::from("UALICE"),
                name: "alice".into(),
                real_name: Some("Alice Lovelace".into()),
                profile: Profile {
                    display_name: Some("ally".into()),
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .unwrap();
    store
        .upsert_user(
            &ws(),
            &User {
                id: UserId::from("UBOB"),
                name: "bob".into(),
                real_name: Some("Bob Builder".into()),
                profile: Profile {
                    display_name: Some("bobby".into()),
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .unwrap();

    // Older message with dense "deploy" occurrences (should win BM25 Relevant sort).
    let mut dense = msg(
        "1704100000.000100",
        "UALICE",
        "deploy deploy deploy production deployment checklist",
    );
    dense.pinned_to = vec![ChannelId::from("C1")];
    store
        .upsert_message(&ws(), &ChannelId::from("C1"), &dense)
        .unwrap();

    // Newer message with a single "deploy" mention + staging exclusion test.
    let staging = msg(
        "1704200000.000100",
        "UBOB",
        "deploy to staging dry run complete",
    );
    store
        .upsert_message(&ws(), &ChannelId::from("C2"), &staging)
        .unwrap();

    // Bot/webhook message with user_id = None and attachment from_url link.
    let bot_from_url = Message {
        ts: Ts::from("1704300000.000100"),
        user: None,
        bot_id: Some(BotId::from("BHOOK")),
        text: "deploying release v2 automatically".into(),
        attachments: vec![Attachment {
            from_url: Some("https://ci.example/build/42".into()),
            ..Default::default()
        }],
        ..Default::default()
    };
    store
        .upsert_message(&ws(), &ChannelId::from("C3"), &bot_from_url)
        .unwrap();

    // Another message with attachment title_link only (no URL in text).
    let mut title_link_msg = msg("1704400000.000100", "UBOB", "quarterly notes ready");
    title_link_msg.attachments = vec![Attachment {
        title_link: Some("https://docs.example/q4".into()),
        ..Default::default()
    }];
    store
        .upsert_message(&ws(), &ChannelId::from("C1"), &title_link_msg)
        .unwrap();

    let run = |q: &str, sort: SearchSort| -> Vec<String> {
        store
            .search_sorted(&ws(), &SearchQuery::parse(q), sort, 20)
            .unwrap()
            .into_iter()
            .map(|m| m.message.ts.as_str().to_owned())
            .collect()
    };

    // SearchSort::Recent orders newest first; SearchSort::Relevant ranks denser BM25 match first.
    assert_eq!(
        run("deploy", SearchSort::Recent),
        vec!["1704200000.000100", "1704100000.000100"]
    );
    assert_eq!(
        run("deploy", SearchSort::Relevant),
        vec!["1704100000.000100", "1704200000.000100"]
    );

    // Prefix wildcard matches both "deploy" and "deploying".
    assert_eq!(
        run("deploy*", SearchSort::Recent),
        vec![
            "1704300000.000100",
            "1704200000.000100",
            "1704100000.000100"
        ]
    );

    // Positive + excluded FTS term and phrase.
    assert_eq!(
        run("deploy* -staging", SearchSort::Recent),
        vec!["1704300000.000100", "1704100000.000100"]
    );
    assert_eq!(
        run(r#"deploy -"dry run""#, SearchSort::Recent),
        vec!["1704100000.000100"]
    );

    // Negative-only FTS query excludes rows matching "staging" and keeps all others.
    assert_eq!(
        run("-staging", SearchSort::Recent),
        vec![
            "1704400000.000100",
            "1704300000.000100",
            "1704100000.000100"
        ]
    );

    // -from:@alice excludes Alice AND preserves the bot/webhook message (user_id IS NULL)!
    assert_eq!(
        run("-from:@alice", SearchSort::Recent),
        vec![
            "1704400000.000100",
            "1704300000.000100",
            "1704200000.000100"
        ]
    );
    // Multiple -from exclusions still preserve NULL user_id messages.
    assert_eq!(
        run("-from:@alice -from:@bob", SearchSort::Recent),
        vec!["1704300000.000100"]
    );

    // -in:#alerts excludes C2 while preserving C1 and C3.
    assert_eq!(
        run("-in:#alerts", SearchSort::Recent),
        vec![
            "1704400000.000100",
            "1704300000.000100",
            "1704100000.000100"
        ]
    );

    // Has::Pin matches pinned_to messages.
    assert_eq!(
        run("has:pin", SearchSort::Recent),
        vec!["1704100000.000100"]
    );

    // Has::Link matches attachments[].from_url AND attachments[].title_link.
    assert_eq!(
        run("has:link", SearchSort::Recent),
        vec!["1704400000.000100", "1704300000.000100"]
    );

    // Multi-value OR: in:C2 in:C3 matches either channel.
    assert_eq!(
        run("in:#alerts in:#deploys", SearchSort::Recent),
        vec!["1704300000.000100", "1704200000.000100"]
    );

    // from: matches display_name and real_name (case-insensitive), including quoted values.
    assert_eq!(
        run("from:@ALLY", SearchSort::Recent),
        vec!["1704100000.000100"]
    );
    assert_eq!(
        run(r#"from:"Bob Builder""#, SearchSort::Recent),
        vec!["1704400000.000100", "1704200000.000100"]
    );
    assert_eq!(
        run(r#"from:"alice lovelace""#, SearchSort::Recent),
        vec!["1704100000.000100"]
    );
}

#[test]
fn member_counts_deduplicates_within_chunk_and_across_chunk_boundary() {
    let mut store = Store::open_in_memory().unwrap();
    let mk_user = |id: &str, is_bot: bool, deleted: bool| User {
        id: UserId::from(id),
        is_bot,
        deleted,
        ..Default::default()
    };

    // Seed 520 unique users so members straddle SQL_IN_CHUNK (500):
    // - U0000..U0499: 450 active humans, 30 active bots, 20 deleted humans
    // - U0500..U0519: 10 active humans, 5 active bots, 5 deleted bots
    let mut users = Vec::new();
    for i in 0..500 {
        let (is_bot, deleted) = if i < 30 {
            (true, false)
        } else if i < 50 {
            (false, true)
        } else {
            (false, false)
        };
        users.push(mk_user(&format!("U{i:04}"), is_bot, deleted));
    }
    for i in 500..520 {
        let (is_bot, deleted) = if i < 505 {
            (true, false)
        } else if i < 510 {
            (true, true)
        } else {
            (false, false)
        };
        users.push(mk_user(&format!("U{i:04}"), is_bot, deleted));
    }
    store.upsert_users(&ws(), &users).unwrap();

    // 1. Within a single chunk: heavy duplication of human, bot, deleted, unknown, USLACKBOT.
    let single_chunk = [
        "U0000",
        "U0000",
        "U0000", // active bot x3
        "U0030",
        "U0030", // deleted human x2
        "U0505",
        "U0505", // deleted bot x2
        "U0100",
        "U0100", // active human x2
        "UUNKNOWN",
        "UUNKNOWN", // unknown human x2
        "USLACKBOT",
        "USLACKBOT", // built-in bot x2
    ]
    .map(UserId::from)
    .to_vec();
    assert_eq!(
        store.member_counts(&ws(), &single_chunk).unwrap(),
        MemberCounts { humans: 2, apps: 1 }
    );

    // 2. Across the SQL_IN_CHUNK = 500 boundary: include all 520 users + 3 unknown humans +
    //    USLACKBOT, PLUS duplicates of bots, deleted users, humans, and unknowns repeated at the
    //    beginning and end so the same IDs would fall into multiple chunks without deduplication.
    // Prepend duplicates of chunk-2 users (bots & deleted) into chunk 1.
    let mut big: Vec<UserId> = vec![
        UserId::from("U0500"),
        UserId::from("U0505"),
        UserId::from("U0000"),
        UserId::from("USLACKBOT"),
    ];
    for i in 0..520 {
        big.push(UserId::from(format!("U{i:04}")));
    }
    for u in ["UEXT1", "UEXT2", "UEXT3", "UEXT1"] {
        big.push(UserId::from(u));
    }
    // Append duplicates of chunk-1 bots/deleted/humans into chunk 2.
    for dup in [
        "U0000",
        "U0001",
        "U0030",
        "U0031",
        "U0100",
        "U0500",
        "U0505",
        "USLACKBOT",
    ] {
        big.push(UserId::from(dup));
    }
    assert!(big.len() > SQL_IN_CHUNK);

    // Expected unique totals:
    // - active humans: 450 + 10 + 3 unknown = 463
    // - active apps: 30 + 5 = 35
    // - deleted (20 humans + 5 bots) and USLACKBOT excluded
    assert_eq!(
        store.member_counts(&ws(), &big).unwrap(),
        MemberCounts {
            humans: 463,
            apps: 35,
        }
    );
}

#[test]
fn record_deletion_covers_compressed_unseen_edited_and_idempotency() {
    let mut store = Store::open_in_memory().unwrap();

    // 1. Deletion on a compressed BLOB message preserves decoded content without `previous`.
    let long_text = "Compressed body that survives deletion ".repeat(20);
    let compressed = msg("1700000100.000100", "U1", &long_text);
    store
        .upsert_message(&ws(), &general(), &compressed)
        .unwrap();
    let stored_type: String = store
        .conn
        .query_row(
            "SELECT typeof(json) FROM message_current WHERE ts = '1700000100.000100'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(stored_type, "blob");

    store
        .record_deletion(
            &ws(),
            &general(),
            &compressed.ts,
            Some(&Ts::from("1700000100.000900")),
            None,
        )
        .unwrap();
    let cur = store
        .message(&ws(), &general(), &compressed.ts)
        .unwrap()
        .unwrap();
    assert!(cur.deleted);
    assert_eq!(cur.message.text, long_text);
    let revs = store.revisions(&ws(), &general(), &compressed.ts).unwrap();
    assert_eq!(revs.len(), 2);
    assert!(!revs[0].deleted);
    assert_eq!(revs[0].message.text, long_text);
    assert!(revs[1].deleted);
    assert_eq!(revs[1].message.text, long_text);

    // 2. Deletion on an unseen message with `previous: Some`.
    let unseen_prev = msg("1700000200.000100", "U2", "never seen before delete");
    store
        .record_deletion(
            &ws(),
            &general(),
            &unseen_prev.ts,
            Some(&Ts::from("1700000200.000500")),
            Some(&unseen_prev),
        )
        .unwrap();
    let cur = store
        .message(&ws(), &general(), &unseen_prev.ts)
        .unwrap()
        .unwrap();
    assert!(cur.deleted);
    assert_eq!(cur.message.text, "never seen before delete");
    let revs = store.revisions(&ws(), &general(), &unseen_prev.ts).unwrap();
    assert_eq!(revs.len(), 1);
    assert!(revs[0].deleted);

    // 3. Deletion on an unseen message with `previous: None`.
    let ghost_ts = Ts::from("1700000300.000100");
    store
        .record_deletion(
            &ws(),
            &general(),
            &ghost_ts,
            Some(&Ts::from("1700000300.000500")),
            None,
        )
        .unwrap();
    let ghost = store
        .message(&ws(), &general(), &ghost_ts)
        .unwrap()
        .unwrap();
    assert!(ghost.deleted);
    assert_eq!(ghost.message.ts, ghost_ts);
    assert!(ghost.message.text.is_empty());
    assert_eq!(
        store.revisions(&ws(), &general(), &ghost_ts).unwrap().len(),
        1
    );

    // 4. Deletion on an already-edited message produces 3 revisions, and duplicate deletion with
    //    the same event_ts is idempotent.
    let v1 = msg("1700000400.000100", "U1", "draft v1");
    let mut v2 = msg("1700000400.000100", "U1", "edited v2");
    v2.edited = Some(Edited {
        user: Some(UserId::from("U1")),
        ts: Ts::from("1700000400.000200"),
    });
    store.upsert_message(&ws(), &general(), &v1).unwrap();
    store.upsert_message(&ws(), &general(), &v2).unwrap();
    let del_ev = Ts::from("1700000400.000300");
    store
        .record_deletion(&ws(), &general(), &v1.ts, Some(&del_ev), None)
        .unwrap();
    // Duplicate deletion event is idempotent.
    store
        .record_deletion(&ws(), &general(), &v1.ts, Some(&del_ev), None)
        .unwrap();

    let revs = store.revisions(&ws(), &general(), &v1.ts).unwrap();
    assert_eq!(revs.len(), 3);
    assert_eq!(
        revs.iter()
            .map(|r| (r.edit_ts.as_str(), r.deleted, r.message.text.as_str()))
            .collect::<Vec<_>>(),
        vec![
            ("", false, "draft v1"),
            ("1700000400.000200", false, "edited v2"),
            ("1700000400.000300", true, "edited v2"),
        ]
    );
}

#[test]
fn thread_broadcast_appears_in_channel_history_and_latest_messages() {
    let mut store = Store::open_in_memory().unwrap();
    let root = msg("1700001000.000100", "U1", "thread root");
    let mut normal_reply = msg("1700001001.000100", "U2", "regular reply");
    normal_reply.thread_ts = Some(root.ts.clone());
    let mut broadcast_reply = msg("1700001002.000100", "U2", "also sent to channel");
    broadcast_reply.thread_ts = Some(root.ts.clone());
    broadcast_reply.subtype = Some(MessageSubtype::ThreadBroadcast);
    let mut later_reply = msg("1700001003.000100", "U1", "later regular reply");
    later_reply.thread_ts = Some(root.ts.clone());

    store
        .upsert_messages(
            &ws(),
            &general(),
            &[root.clone(), normal_reply, broadcast_reply, later_reply],
        )
        .unwrap();

    let history = store.channel_history(&ws(), &general(), None, 20).unwrap();
    let hist_texts: Vec<&str> = history.iter().map(|m| m.message.text.as_str()).collect();
    assert_eq!(hist_texts, ["thread root", "also sent to channel"]);

    let latest = store.latest_messages(&ws(), &[general()]).unwrap();
    assert_eq!(latest[&general()].message.text, "also sent to channel");

    let thread = store.thread_replies(&ws(), &general(), &root.ts).unwrap();
    assert_eq!(thread.len(), 4);
}

#[test]
fn same_edit_ts_upsert_updates_reactions_reply_count_and_pinned_without_duplicate_revisions() {
    let mut store = Store::open_in_memory().unwrap();
    let mut m = msg("1700002000.000100", "U1", "status update");
    m.reactions = vec![Reaction {
        name: "thumbsup".into(),
        count: 2,
        users: vec![UserId::from("U1"), UserId::from("U2")],
    }];
    m.reply_count = Some(1);
    m.pinned_to = vec![general()];
    store.upsert_message(&ws(), &general(), &m).unwrap();

    let rev_table_count = |store: &Store| -> i64 {
        store
            .conn
            .query_row("SELECT count(*) FROM message_revision", [], |r| r.get(0))
            .unwrap()
    };
    assert_eq!(rev_table_count(&store), 0);
    assert_eq!(
        store
            .search(&ws(), &SearchQuery::parse("has:reaction"), 10)
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        store
            .search(&ws(), &SearchQuery::parse("has:pin"), 10)
            .unwrap()
            .len(),
        1
    );

    // Re-upsert with the same edit_ts (""): clear reactions, bump reply_count, unpin.
    m.reactions.clear();
    m.reply_count = Some(5);
    m.pinned_to.clear();
    store.upsert_message(&ws(), &general(), &m).unwrap();

    assert_eq!(rev_table_count(&store), 0);
    assert_eq!(store.revisions(&ws(), &general(), &m.ts).unwrap().len(), 1);
    let stored = store.message(&ws(), &general(), &m.ts).unwrap().unwrap();
    assert!(stored.message.reactions.is_empty());
    assert_eq!(stored.message.reply_count, Some(5));
    assert!(stored.message.pinned_to.is_empty());
    assert!(
        store
            .search(&ws(), &SearchQuery::parse("has:reaction"), 10)
            .unwrap()
            .is_empty()
    );
    assert!(
        store
            .search(&ws(), &SearchQuery::parse("has:pin"), 10)
            .unwrap()
            .is_empty()
    );

    // Edit once (now 2 revisions), then update metadata again with the same non-empty edit_ts.
    m.text = "status update edited".into();
    m.edited = Some(Edited {
        user: Some(UserId::from("U1")),
        ts: Ts::from("1700002000.000500"),
    });
    store.upsert_message(&ws(), &general(), &m).unwrap();
    assert_eq!(rev_table_count(&store), 2);

    m.reply_count = Some(9);
    m.pinned_to = vec![general()];
    store.upsert_message(&ws(), &general(), &m).unwrap();
    assert_eq!(rev_table_count(&store), 2);
    let stored = store.message(&ws(), &general(), &m.ts).unwrap().unwrap();
    assert_eq!(stored.message.reply_count, Some(9));
    assert_eq!(stored.message.pinned_to, vec![general()]);
}

/// Pins a stored message's `updated_at` (unix seconds) so page-vs-live ordering is exact.
fn pin_updated_at(store: &Store, ts: &str, at: i64) {
    store
        .conn
        .execute(
            "UPDATE message_current SET updated_at = ?1
             WHERE workspace_id = 'T1' AND channel_id = 'C1' AND ts = ?2",
            params![at, ts],
        )
        .unwrap();
}

#[test]
fn history_page_requested_before_a_live_write_does_not_clobber_it() {
    let mut store = Store::open_in_memory().unwrap();
    let m = msg("1700003000.000100", "U1", "status update");
    store.upsert_message(&ws(), &general(), &m).unwrap();

    // A live reaction lands while a history page is in flight; the page (same edit key, no
    // reaction) is stored afterwards.
    let mut live = m.clone();
    live.reactions = vec![Reaction {
        name: "eyes".into(),
        count: 1,
        users: vec![UserId::from("U2")],
    }];
    store.upsert_message(&ws(), &general(), &live).unwrap();
    pin_updated_at(&store, "1700003000.000100", 1_700_000_000);

    store
        .upsert_history_page(
            &ws(),
            &general(),
            std::slice::from_ref(&m),
            1_700_000_000 - 1,
        )
        .unwrap();
    let stored = store.message(&ws(), &general(), &m.ts).unwrap().unwrap();
    assert_eq!(
        stored.message.reactions.len(),
        1,
        "a page requested before the live write must not wipe the live row"
    );
    assert_eq!(
        store.revisions(&ws(), &general(), &m.ts).unwrap().len(),
        1,
        "a skipped page copy leaves no revision churn"
    );

    // A page requested after the live write still replaces the row.
    store
        .upsert_history_page(
            &ws(),
            &general(),
            std::slice::from_ref(&m),
            1_700_000_000 + 1,
        )
        .unwrap();
    let stored = store.message(&ws(), &general(), &m.ts).unwrap().unwrap();
    assert!(stored.message.reactions.is_empty());

    // A newer `edited.ts` on the page wins even when the row was written after the request.
    let mut edited = m;
    edited.text = "status update edited".into();
    edited.edited = Some(Edited {
        user: Some(UserId::from("U1")),
        ts: Ts::from("1700003000.000500"),
    });
    store
        .upsert_history_page(&ws(), &general(), std::slice::from_ref(&edited), 1)
        .unwrap();
    let stored = store
        .message(&ws(), &general(), &edited.ts)
        .unwrap()
        .unwrap();
    assert_eq!(stored.message.text, "status update edited");
}

#[test]
fn history_page_tombstones_top_level_messages_it_omits_except_replies_ephemeral_hidden_and_live_rows()
 {
    let mut store = Store::open_in_memory().unwrap();
    let mut reply = msg("1700003102.000100", "U2", "thread reply");
    reply.thread_ts = Some(Ts::from("1700003101.000100"));
    let mut ephemeral = msg("1700003103.000100", "U2", "giphy preview");
    ephemeral.is_ephemeral = true;
    let mut hidden = msg("1700003104.000100", "U2", "metadata row");
    hidden.hidden = true;
    store
        .upsert_messages(
            &ws(),
            &general(),
            &[
                msg("1700003101.000100", "U1", "thread root"),
                reply,
                ephemeral,
                hidden,
                msg(
                    "1700003105.000100",
                    "U2",
                    "touched by a live event during the fetch",
                ),
                msg("1700003106.000100", "U1", "deleted on Slack while offline"),
                msg("1700003110.000100", "U1", "older than the page"),
            ],
        )
        .unwrap();
    // Requested after every stored row was written, except the one a live event touched at the
    // moment of the request.
    let fetched_at = now_epoch_secs() + 1000;
    pin_updated_at(&store, "1700003105.000100", fetched_at);

    let page = [
        msg("1700003101.000100", "U1", "thread root"),
        msg("1700003107.000100", "U3", "new in the page"),
    ];
    assert_eq!(
        store
            .upsert_history_page(&ws(), &general(), &page, fetched_at)
            .unwrap(),
        1
    );

    let deleted_ts = Ts::from("1700003106.000100");
    let deleted = store
        .message(&ws(), &general(), &deleted_ts)
        .unwrap()
        .unwrap();
    assert!(deleted.deleted);
    assert_eq!(deleted.message.text, "deleted on Slack while offline");
    let revs = store.revisions(&ws(), &general(), &deleted_ts).unwrap();
    assert_eq!(revs.len(), 2);
    assert!(!revs[0].deleted);
    assert!(revs[1].deleted);
    for ts in [
        "1700003101.000100",
        "1700003102.000100",
        "1700003103.000100",
        "1700003104.000100",
        "1700003105.000100",
        "1700003107.000100",
        "1700003110.000100",
    ] {
        assert!(
            !store
                .message(&ws(), &general(), &Ts::from(ts))
                .unwrap()
                .unwrap()
                .deleted,
            "{ts} must stay undeleted"
        );
    }

    // The same page again tombstones nothing, and an empty page does nothing.
    assert_eq!(
        store
            .upsert_history_page(&ws(), &general(), &page, fetched_at)
            .unwrap(),
        0
    );
    assert_eq!(
        store
            .upsert_history_page(&ws(), &general(), &[], fetched_at + 2)
            .unwrap(),
        0
    );

    // A replies page (one thread) never reconciles the rest of the channel it overlaps...
    let mut page_reply = msg("1700003108.000100", "U2", "new reply");
    page_reply.thread_ts = Some(Ts::from("1700003101.000100"));
    store
        .upsert_replies_page(
            &ws(),
            &general(),
            &[msg("1700003101.000100", "U1", "thread root"), page_reply],
            fetched_at + 3,
        )
        .unwrap();
    let spared = store
        .message(&ws(), &general(), &Ts::from("1700003105.000100"))
        .unwrap()
        .unwrap();
    assert!(
        !spared.deleted,
        "absence from a replies page says nothing about other messages"
    );

    // ...while a later history page that still omits the row catches up with it: the
    // timestamp guard only covers a page's own fetch window.
    let later = [
        msg("1700003101.000100", "U1", "thread root"),
        msg("1700003107.000100", "U3", "new in the page"),
        msg("1700003108.000100", "U2", "new reply"),
    ];
    assert_eq!(
        store
            .upsert_history_page(&ws(), &general(), &later, fetched_at + 4)
            .unwrap(),
        1
    );
    assert!(
        store
            .message(&ws(), &general(), &Ts::from("1700003105.000100"))
            .unwrap()
            .unwrap()
            .deleted
    );
}

#[test]
fn merge_conversation_reads_and_writes_under_one_write_lock() {
    let dir = MaintTempDir(
        std::env::temp_dir().join(format!("slackless-store-merge-lock-{}", std::process::id())),
    );
    let path = dir.0.join("merge.sqlite");
    std::fs::create_dir_all(&dir.0).unwrap();
    let mut store = Store::open(&path).unwrap();
    let base = Conversation {
        id: general(),
        name: Some("general".into()),
        is_channel: true,
        topic: Some(TopicPurpose {
            value: "Original topic".into(),
            ..Default::default()
        }),
        ..Default::default()
    };
    store.upsert_conversation(&ws(), &base).unwrap();

    // A second writer (the CLI against the GUI) holds the write lock with an uncommitted rename
    // and commits the moment `store` contends for the lock. The merge must read under that same
    // lock, so the rename is its base instead of being silently reverted.
    let mut other = Some(Connection::open(&path).unwrap());
    other
        .as_mut()
        .unwrap()
        .execute_batch(
            "BEGIN IMMEDIATE;
             UPDATE conversation SET json = json_set(json, '$.name', 'renamed-elsewhere')
             WHERE workspace_id = 'T1' AND id = 'C1';",
        )
        .unwrap();
    store
        .conn
        .busy_handler(Some(Box::new(move |_attempts| {
            if let Some(other) = other.take() {
                other.execute_batch("COMMIT").unwrap();
                return true;
            }
            false
        })))
        .unwrap();

    let fresh = Conversation {
        id: general(),
        num_members: Some(42),
        ..Default::default()
    };
    store.merge_conversation(&ws(), &fresh).unwrap();

    let merged = store.conversation(&ws(), &general()).unwrap().unwrap();
    assert_eq!(
        merged.name.as_deref(),
        Some("renamed-elsewhere"),
        "the other writer's committed row must be the merge base"
    );
    assert_eq!(merged.num_members, Some(42));
    assert_eq!(
        merged.topic.as_ref().map(|t| t.value.as_str()),
        Some("Original topic")
    );
}

#[test]
fn ts_key_handles_malformed_and_utf8_fractional_parts() {
    // Non-ASCII character straddling byte index 6 must not panic.
    assert_eq!(
        ts_key(&Ts::from("1700000000.12345é")),
        1_700_000_000_000_000
    );
    assert_eq!(ts_key(&Ts::from("1700000000.🚀🎉")), 1_700_000_000_000_000);
    assert_eq!(
        ts_key(&Ts::from("1700000000.12🚀345")),
        1_700_000_000_000_000
    );
    assert_eq!(
        ts_key(&Ts::from("1700000000.123456789")),
        1_700_000_000_123_456
    );
    assert_eq!(ts_key(&Ts::from("1700000000.-1")), 1_700_000_000_000_000);
    assert_eq!(ts_key(&Ts::from("not-a-ts.abc")), 0);
    assert_eq!(ts_key(&Ts::from("not-a-ts.123456")), 0);
    assert_eq!(ts_key(&Ts::from("")), 0);
    assert_eq!(parse_ts_key(&Ts::from("not-a-ts.123456")), None);
    assert_eq!(parse_ts_key(&Ts::from("-1700000000.000100")), None);
    assert_eq!(
        parse_ts_key(&Ts::from("1700000000.000100")),
        Some(1_700_000_000_000_100)
    );
}

#[test]
fn display_order_handles_cycles_self_loops_and_dangling_next_id() {
    let sec = |id: &str, next: Option<&str>| ChannelSection {
        id: id.to_owned(),
        name: id.to_owned(),
        kind: SectionKind::Standard,
        emoji: String::new(),
        next_id: next.map(str::to_owned),
        channel_ids: Vec::new(),
    };
    let ids = |sections: Vec<ChannelSection>| -> Vec<String> {
        sections.into_iter().map(|s| s.id).collect()
    };

    // Full cycle (a -> b -> a): no unreferenced head -> falls back to stored order.
    assert_eq!(
        ids(display_order(vec![
            sec("a", Some("b")),
            sec("b", Some("a")),
        ])),
        vec!["a", "b"]
    );

    // Partial cycle (a -> b -> c -> b) with unreached leftover d: head is a, stops at cycle guard.
    assert_eq!(
        ids(display_order(vec![
            sec("c", Some("b")),
            sec("d", Some("d")),
            sec("a", Some("b")),
            sec("b", Some("c")),
        ])),
        vec!["a", "b", "c", "d"]
    );

    // Standalone self-loop (a -> a): every section is referenced -> stored order.
    assert_eq!(ids(display_order(vec![sec("a", Some("a"))])), vec!["a"]);

    // Self-loop alongside an unreferenced head (b -> None, a -> a).
    assert_eq!(
        ids(display_order(vec![sec("a", Some("a")), sec("b", None)])),
        vec!["b", "a"]
    );

    // Dangling next_id (a -> missing): follows a, stops at missing, appends leftover b.
    assert_eq!(
        ids(display_order(vec![
            sec("a", Some("missing")),
            sec("b", None)
        ])),
        vec!["a", "b"]
    );
}

#[test]
fn bot_profiles_round_trip_workspace_isolation_and_corrupt_json_tolerance() {
    let mut store = Store::open_in_memory().unwrap();
    let bot_a = BotProfile {
        id: BotId::from("B1"),
        app_id: Some("A1".into()),
        name: "DeployBot".into(),
        icons: Some(BotIcons {
            image_48: Some("https://img.example/bot.png".into()),
            ..Default::default()
        }),
        ..Default::default()
    };
    let bot_b = BotProfile {
        id: BotId::from("B2"),
        name: "OtherWsBot".into(),
        ..Default::default()
    };

    store
        .upsert_bot_profile(&ws(), &BotId::from("B1"), &bot_a)
        .unwrap();
    store
        .upsert_bot_profile(&TeamId::from("T2"), &BotId::from("B2"), &bot_b)
        .unwrap();

    // Update existing profile in place.
    let mut updated_a = bot_a.clone();
    updated_a.name = "DeployBot v2".into();
    store
        .upsert_bot_profile(&ws(), &BotId::from("B1"), &updated_a)
        .unwrap();

    // Insert a corrupt JSON row directly; bot_profiles() must skip it without failing.
    store
        .conn
        .execute(
            "INSERT INTO bot_profile (workspace_id, bot_id, json, updated_at)
             VALUES ('T1', 'BCORRUPT', '{not-valid-json', 100)",
            [],
        )
        .unwrap();

    let t1_bots = store.bot_profiles(&ws()).unwrap();
    assert_eq!(t1_bots.len(), 1);
    assert_eq!(t1_bots[&BotId::from("B1")].name, "DeployBot v2");

    let t2_bots = store.bot_profiles(&TeamId::from("T2")).unwrap();
    assert_eq!(t2_bots.len(), 1);
    assert_eq!(t2_bots[&BotId::from("B2")].name, "OtherWsBot");
}

#[test]
fn merge_conversation_inserts_new_and_overlays_preserving_stored_fields() {
    let mut store = Store::open_in_memory().unwrap();

    // New insert when conversation is absent.
    let initial = Conversation {
        id: general(),
        name: Some("general".into()),
        is_channel: true,
        is_member: true,
        unread_count: Some(7),
        topic: Some(TopicPurpose {
            value: "Original topic".into(),
            ..Default::default()
        }),
        members: vec![UserId::from("U1"), UserId::from("U2")],
        ..Default::default()
    };
    store.merge_conversation(&ws(), &initial).unwrap();
    let stored = store.conversation(&ws(), &general()).unwrap().unwrap();
    assert_eq!(stored, initial);

    // Partial overlay from conversations.info: carries num_members + new name, omits
    // is_member/unread_count/topic/members (which must be preserved).
    let fresh = Conversation {
        id: general(),
        name: Some("general-renamed".into()),
        num_members: Some(42),
        purpose: Some(TopicPurpose {
            value: "Company announcements".into(),
            ..Default::default()
        }),
        ..Default::default()
    };
    store.merge_conversation(&ws(), &fresh).unwrap();
    let merged = store.conversation(&ws(), &general()).unwrap().unwrap();
    assert_eq!(merged.name.as_deref(), Some("general-renamed"));
    assert_eq!(merged.num_members, Some(42));
    assert_eq!(
        merged.purpose.as_ref().map(|p| p.value.as_str()),
        Some("Company announcements")
    );
    assert!(merged.is_member, "omitted false flag must not erase true");
    assert_eq!(merged.unread_count, Some(7));
    assert_eq!(
        merged.topic.as_ref().map(|t| t.value.as_str()),
        Some("Original topic")
    );
    assert_eq!(merged.members, vec![UserId::from("U1"), UserId::from("U2")]);
}

#[test]
fn open_read_only_rejects_writes_and_open_rejects_future_schema() {
    let dir = std::env::temp_dir().join(format!(
        "slackless-store-ro-writes-test-{}",
        std::process::id()
    ));
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join("readonly.sqlite");
    let _ = std::fs::remove_file(&path);

    let mut writer = Store::open(&path).unwrap();
    writer.set_local(&ws(), "theme", "dark").unwrap();
    writer
        .upsert_message(&ws(), &general(), &msg("1700000000.000100", "U1", "hello"))
        .unwrap();

    let mut reader = Store::open_read_only(&path).unwrap();
    assert_eq!(
        reader.local(&ws(), "theme").unwrap().as_deref(),
        Some("dark")
    );
    // Multi-query read transactions must work cleanly on read-only handles.
    assert_eq!(reader.stats(&ws()).unwrap().messages, 1);
    assert_eq!(
        reader
            .storage_breakdown(&ws(), 5)
            .unwrap()
            .top_channels
            .len(),
        1
    );
    assert_eq!(
        reader.latest_messages(&ws(), &[general()]).unwrap().len(),
        1
    );
    assert_eq!(reader.digest_since(&ws(), 0, 10).unwrap().len(), 1);

    assert!(matches!(
        reader.set_local(&ws(), "theme", "light"),
        Err(StoreError::ReadOnly)
    ));
    assert!(matches!(
        reader.upsert_message(&ws(), &general(), &msg("1700000001.000100", "U1", "nope")),
        Err(StoreError::ReadOnly)
    ));
    assert!(matches!(
        reader.enqueue_offline(&ws(), "{}"),
        Err(StoreError::ReadOnly)
    ));
    assert!(matches!(reader.vacuum(), Err(StoreError::ReadOnly)));
    assert!(matches!(
        reader.delete_huddle_transcript(&ws(), "R0CALL"),
        Err(StoreError::ReadOnly)
    ));
    assert!(matches!(
        reader.upsert_file_transcript(&ws(), &FileId::from("F1"), "parakeet-v3", "hello"),
        Err(StoreError::ReadOnly)
    ));
    assert!(matches!(
        reader.delete_file_transcript(&ws(), &FileId::from("F1")),
        Err(StoreError::ReadOnly)
    ));

    drop(reader);

    // Bump user_version past SCHEMA_VERSION and verify both Store::open and Store::open_read_only
    // return FutureSchema.
    let future = schema::SCHEMA_VERSION + 2;
    writer
        .conn
        .pragma_update(None, "user_version", future)
        .unwrap();
    drop(writer);

    for res in [Store::open(&path), Store::open_read_only(&path)] {
        let err = match res {
            Ok(_) => panic!("expected FutureSchema error"),
            Err(err) => err,
        };
        assert!(
            matches!(
                err,
                StoreError::FutureSchema {
                    found,
                    supported,
                } if found == future && supported == schema::SCHEMA_VERSION
            ),
            "expected FutureSchema, got {err:?}"
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn archive_read_apis_cover_channels_dms_users_resolve_digest_and_malformed_prefs() {
    use crate::types::Latest;

    let mut store = Store::open_in_memory().unwrap();
    let ws1 = TeamId::from("T1");
    let ws2 = TeamId::from("T2");

    let mk_user =
        |id: &str, name: &str, display: Option<&str>, real: Option<&str>, bot: bool, del: bool| {
            User {
                id: UserId::from(id),
                name: name.into(),
                real_name: real.map(str::to_owned),
                profile: Profile {
                    display_name: display.map(str::to_owned),
                    real_name: real.map(str::to_owned),
                    ..Default::default()
                },
                is_bot: bot,
                deleted: del,
                ..Default::default()
            }
        };

    store
        .upsert_users(
            &ws1,
            &[
                mk_user(
                    "U1",
                    "alice",
                    Some("Alice Display"),
                    Some("Alice Real"),
                    false,
                    false,
                ),
                mk_user("U2", "bob", Some(""), Some("Bob Real"), false, false),
                mk_user("U3", "carol", Some(""), Some(""), false, false),
                mk_user("U4", "zbot", Some("Zeta Bot"), None, true, false),
                mk_user("U5", "former", Some("Former Member"), None, false, true),
            ],
        )
        .unwrap();

    store
        .upsert_conversations(
            &ws1,
            &[
                Conversation {
                    id: ChannelId::from("C_ENG"),
                    name: Some("Engineering".into()),
                    is_channel: true,
                    is_member: true,
                    topic: Some(TopicPurpose {
                        value: "Build".into(),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                Conversation {
                    id: ChannelId::from("C_ALPHA"),
                    name: Some("alpha".into()),
                    is_channel: true,
                    is_private: true,
                    is_archived: true,
                    is_member: false,
                    ..Default::default()
                },
                Conversation {
                    id: ChannelId::from("C_UNNAMED"),
                    name: None,
                    is_channel: true,
                    is_member: true,
                    ..Default::default()
                },
                Conversation {
                    id: ChannelId::from("C_BOB"),
                    name: Some("bob".into()),
                    is_channel: true,
                    is_member: true,
                    ..Default::default()
                },
                Conversation {
                    id: ChannelId::from("D_ALICE"),
                    is_im: true,
                    user: Some(UserId::from("U1")),
                    latest: Some(Latest::Ts(Ts::from("1700000300.000000"))),
                    ..Default::default()
                },
                Conversation {
                    id: ChannelId::from("D_BOB"),
                    is_im: true,
                    user: Some(UserId::from("U2")),
                    latest: None,
                    ..Default::default()
                },
                Conversation {
                    id: ChannelId::from("G_MPIM"),
                    name: Some("mpdm-a--b".into()),
                    is_mpim: true,
                    latest: Some(Latest::Ts(Ts::from("1700000500.000000"))),
                    ..Default::default()
                },
            ],
        )
        .unwrap();

    // Channels sorted case-insensitively with unnamed last.
    let channels = store.list_channels(&ws1).unwrap();
    let ch_ids: Vec<&str> = channels.iter().map(|c| c.id.as_str()).collect();
    assert_eq!(ch_ids, ["C_ALPHA", "C_BOB", "C_ENG", "C_UNNAMED"]);
    assert_eq!(channels[0].label(), "#alpha");
    assert_eq!(channels[2].topic.as_deref(), Some("Build"));
    assert_eq!(channels[3].label(), "C_UNNAMED");

    // DMs sorted by latest_secs desc with None last.
    let dms = store.list_dms(&ws1).unwrap();
    let dm_ids: Vec<&str> = dms.iter().map(|d| d.id.as_str()).collect();
    assert_eq!(dm_ids, ["G_MPIM", "D_ALICE", "D_BOB"]);
    assert_eq!(dms[0].latest_secs, Some(1_700_000_500));
    assert_eq!(dms[2].latest_secs, None);

    // channel_names omits unnamed conversations.
    let names = store.channel_names(&ws1).unwrap();
    assert_eq!(names.get("C_ENG").map(String::as_str), Some("Engineering"));
    assert!(!names.contains_key("C_UNNAMED"));

    // conversation_summary direct PK lookup.
    assert_eq!(
        store
            .conversation_summary(&ws1, &ChannelId::from("C_ENG"))
            .unwrap()
            .unwrap()
            .name
            .as_deref(),
        Some("Engineering")
    );
    assert!(
        store
            .conversation_summary(&ws1, &ChannelId::from("C_NOPE"))
            .unwrap()
            .is_none()
    );

    // resolve_channel precedence: exact id -> case-insensitive name -> IM by user handle/display/real.
    assert_eq!(
        store.resolve_channel(&ws1, "C_ENG").unwrap().map(|c| c.id),
        Some(ChannelId::from("C_ENG"))
    );
    assert_eq!(
        store
            .resolve_channel(&ws1, "#engineering")
            .unwrap()
            .map(|c| c.id),
        Some(ChannelId::from("C_ENG"))
    );
    assert_eq!(
        store.resolve_channel(&ws1, "bob").unwrap().map(|c| c.id),
        Some(ChannelId::from("C_BOB"))
    );
    assert_eq!(
        store.resolve_channel(&ws1, "@alice").unwrap().map(|c| c.id),
        Some(ChannelId::from("D_ALICE"))
    );
    assert_eq!(
        store
            .resolve_channel(&ws1, "Bob Real")
            .unwrap()
            .map(|c| c.id),
        Some(ChannelId::from("D_BOB"))
    );
    assert!(store.resolve_channel(&ws1, "#missing").unwrap().is_none());

    // user_display & list_users.
    assert_eq!(
        store
            .user_display(&ws1, &UserId::from("U1"))
            .unwrap()
            .as_deref(),
        Some("Alice Display")
    );
    assert_eq!(
        store
            .user_display(&ws1, &UserId::from("U2"))
            .unwrap()
            .as_deref(),
        Some("Bob Real")
    );
    assert_eq!(
        store
            .user_display(&ws1, &UserId::from("U3"))
            .unwrap()
            .as_deref(),
        Some("carol")
    );
    assert_eq!(
        store.user_display(&ws1, &UserId::from("U99")).unwrap(),
        None
    );
    // The batch labels follow the same rule.
    let labels = store.user_labels(&ws1).unwrap();
    assert_eq!(
        ["U1", "U2", "U3"].map(|id| labels.get(&UserId::from(id)).map(String::as_str)),
        [Some("Alice Display"), Some("Bob Real"), Some("carol")]
    );

    let active_users: Vec<String> = store
        .list_users(&ws1, None, false)
        .unwrap()
        .into_iter()
        .map(|u| u.id.as_str().to_owned())
        .collect();
    assert_eq!(active_users, ["U1", "U2", "U3", "U4"]);
    let all_users: Vec<String> = store
        .list_users(&ws1, None, true)
        .unwrap()
        .into_iter()
        .map(|u| u.id.as_str().to_owned())
        .collect();
    assert_eq!(all_users, ["U1", "U2", "U3", "U5", "U4"]);
    assert_eq!(
        store.list_users(&ws1, Some("@alice"), false).unwrap().len(),
        1
    );

    // Messages, latest_ts (skips deleted), message_count, workspace isolation, digest_since.
    store
        .upsert_messages(
            &ws1,
            &ChannelId::from("C_ENG"),
            &[
                msg("1700000050.000000", "U1", "before cutoff"),
                msg("1700000100.000000", "U1", "at cutoff"),
                msg("1700000200.000000", "U2", "second author"),
                msg("1700000250.000000", "U1", "to be deleted"),
            ],
        )
        .unwrap();
    store
        .record_deletion(
            &ws1,
            &ChannelId::from("C_ENG"),
            &Ts::from("1700000250.000000"),
            Some(&Ts::from("1700000251.000000")),
            None,
        )
        .unwrap();
    store
        .upsert_messages(
            &ws1,
            &ChannelId::from("D_ALICE"),
            &[
                msg("1700000150.000000", "U1", "dm one"),
                msg(
                    "1700000300.000000",
                    "U1",
                    &format!("hi\t\n{}", "é".repeat(130)),
                ),
            ],
        )
        .unwrap();
    store
        .upsert_message(
            &ws2,
            &ChannelId::from("C_OTHER"),
            &msg("1700000999.000000", "U1", "other"),
        )
        .unwrap();

    assert_eq!(store.message_count(&ws1).unwrap(), 6);
    assert_eq!(store.message_count(&ws2).unwrap(), 1);
    assert_eq!(
        store.latest_ts(&ws1, &ChannelId::from("C_ENG")).unwrap(),
        Some(Ts::from("1700000200.000000"))
    );
    assert_eq!(
        store.latest_ts(&ws1, &ChannelId::from("C_ALPHA")).unwrap(),
        None
    );

    let digest = store.digest_since(&ws1, 1_700_000_100, 10).unwrap();
    assert_eq!(digest.len(), 2);
    assert_eq!(digest[0].channel, ChannelId::from("D_ALICE"));
    assert_eq!(digest[0].label, "@Alice Display");
    assert_eq!(digest[0].message_count, 2);
    assert_eq!(digest[0].latest_text.chars().count(), 120);
    assert!(digest[0].latest_text.ends_with('…'));
    assert_eq!(digest[1].channel, ChannelId::from("C_ENG"));
    assert_eq!(digest[1].label, "#Engineering");
    assert_eq!(digest[1].author_count, 2);

    // Malformed prefs JSON in SQLite returns StoreError::Json from Store::prefs.
    store
        .conn
        .execute(
            "INSERT OR REPLACE INTO prefs (workspace_id, json, updated_at) VALUES (?1, ?2, 0)",
            params!["T_BAD", "{not valid json"],
        )
        .unwrap();
    assert!(matches!(
        store.prefs(&TeamId::from("T_BAD")),
        Err(StoreError::Json(_))
    ));
}

#[test]
fn recent_messages_by_subtype_lists_one_workspaces_newest_undeleted_across_channels() {
    let mut store = Store::open_in_memory().unwrap();
    let huddle = |ts: &str| Message {
        ts: Ts::from(ts),
        subtype: Some(MessageSubtype::HuddleThread),
        ..Default::default()
    };
    let c2 = ChannelId::from("C2");
    for (channel, message) in [
        (&general(), huddle("1700000001.000100")),
        (&c2, huddle("1700000003.000100")),
        (&general(), huddle("1700000005.000100")),
        (&general(), msg("1700000006.000100", "U1", "not a huddle")),
    ] {
        store.upsert_message(&ws(), channel, &message).unwrap();
    }
    let gone = huddle("1700000007.000100");
    store.upsert_message(&ws(), &general(), &gone).unwrap();
    store
        .record_deletion(&ws(), &general(), &gone.ts, None, Some(&gone))
        .unwrap();
    store
        .upsert_message(
            &TeamId::from("T2"),
            &general(),
            &huddle("1700000009.000100"),
        )
        .unwrap();

    let newest = |limit| -> Vec<(ChannelId, Ts)> {
        store
            .recent_messages_by_subtype(&ws(), &MessageSubtype::HuddleThread, limit)
            .unwrap()
            .into_iter()
            .map(|row| (row.channel, row.message.ts))
            .collect()
    };
    let expected = [
        (general(), Ts::from("1700000005.000100")),
        (c2.clone(), Ts::from("1700000003.000100")),
        (general(), Ts::from("1700000001.000100")),
    ];
    assert_eq!(newest(10), expected);
    assert_eq!(newest(2), expected[..2]);
}

#[test]
fn search_date_filters_enforce_exact_utc_midnight_boundaries_leap_days_and_rollover() {
    let mut store = Store::open_in_memory().unwrap();
    let ch = general();

    // Seed messages at exact UTC boundaries:
    // - 2024-02-28T23:59:59Z = 1709164799
    // - 2024-02-29T00:00:00Z = 1709164800 (leap day start)
    // - 2024-02-29T23:59:59Z = 1709251199 (leap day end)
    // - 2024-03-01T00:00:00Z = 1709251200
    // - 2025-12-31T23:59:59Z = 1767225599 (year rollover before midnight)
    // - 2026-01-01T00:00:00Z = 1767225600 (year rollover midnight)
    // - 2026-01-01T23:59:59Z = 1767311999 (exact second before 2026-01-02)
    // - 2026-01-02T00:00:00Z = 1767312000 (exact midnight of 2026-01-02)
    // - 2026-01-02T23:59:59Z = 1767398399
    // - 2026-01-03T00:00:00Z = 1767398400
    let fixtures = [
        ("1709164799.999999", "feb28-end"),
        ("1709164800.000000", "leap-start"),
        ("1709251199.999999", "leap-end"),
        ("1709251200.000000", "mar01-start"),
        ("1767225599.999999", "y2025-end"),
        ("1767225600.000000", "y2026-start"),
        ("1767311999.999999", "jan01-end"),
        ("1767312000.000000", "jan02-start"),
        ("1767398399.999999", "jan02-end"),
        ("1767398400.000000", "jan03-start"),
    ];
    let msgs: Vec<Message> = fixtures
        .iter()
        .map(|(ts, tag)| msg(ts, "U1", &format!("marker {tag}")))
        .collect();
    store.upsert_messages(&ws(), &ch, &msgs).unwrap();

    let tags = |q: &str| -> Vec<String> {
        store
            .search(&ws(), &SearchQuery::parse(q), 50)
            .unwrap()
            .into_iter()
            .map(|m| m.message.text.trim_start_matches("marker ").to_owned())
            .collect()
    };

    // Exact midnight exclusivity for `before:2026-01-02`:
    // includes 2026-01-01T23:59:59Z, excludes 2026-01-02T00:00:00Z.
    let before_jan02 = tags("marker before:2026-01-02");
    assert!(before_jan02.contains(&"jan01-end".to_owned()));
    assert!(!before_jan02.contains(&"jan02-start".to_owned()));
    assert_eq!(before_jan02.len(), 7);

    // Exact midnight exclusivity for `after:2026-01-01`:
    // excludes 2026-01-01T23:59:59Z, includes 2026-01-02T00:00:00Z.
    let after_jan01 = tags("marker after:2026-01-01");
    assert_eq!(after_jan01, vec!["jan03-start", "jan02-end", "jan02-start"]);

    // Combined range isolating exactly one calendar day (2026-01-02).
    assert_eq!(
        tags("marker after:2026-01-01 before:2026-01-03"),
        vec!["jan02-end", "jan02-start"]
    );

    // Adjacent exclusive bounds (`after:2026-01-01 before:2026-01-02`) yield empty.
    assert!(tags("marker after:2026-01-01 before:2026-01-02").is_empty());

    // Leap day isolation: strictly after 2024-02-28 and strictly before 2024-03-01.
    assert_eq!(
        tags("marker after:2024-02-28 before:2024-03-01"),
        vec!["leap-end", "leap-start"]
    );
    // `before:2024-02-29` excludes leap-start, keeps feb28-end.
    assert_eq!(tags("marker before:2024-02-29"), vec!["feb28-end"]);
    // `after:2024-02-29 before:2024-03-02` includes mar01-start, excludes leap-end.
    assert_eq!(
        tags("marker after:2024-02-29 before:2024-03-02"),
        vec!["mar01-start"]
    );

    // Year rollover isolation: strictly after 2025-12-31 and before 2026-01-02 => 2026-01-01 only.
    assert_eq!(
        tags("marker after:2025-12-31 before:2026-01-02"),
        vec!["jan01-end", "y2026-start"]
    );
    // Strictly before 2026-01-01 includes 2025-12-31T23:59:59Z, excludes 2026-01-01T00:00:00Z.
    let before_2026 = tags("marker before:2026-01-01");
    assert_eq!(before_2026.first().map(String::as_str), Some("y2025-end"));
    assert!(!before_2026.contains(&"y2026-start".to_owned()));

    // Invalid dates (non-leap Feb 29, Feb 31, month 0/13) do not parse as filters and stay free text.
    for bad in [
        "2025-02-29",
        "1900-02-29",
        "2026-02-31",
        "2026-13-01",
        "2026-00-10",
    ] {
        let q = SearchQuery::parse(&format!("marker before:{bad}"));
        assert_eq!(q.filters.before, None);
        assert!(store.search(&ws(), &q, 10).unwrap().is_empty());
    }
}

#[test]
#[ignore = "benchmark; run with --release -- --ignored --nocapture"]
fn bench_ingest_and_fts_10k_messages() {
    use std::time::Instant;

    let mut store = Store::open_in_memory().unwrap();
    let workspace = TeamId::from("TBENCH");

    let channel_names = [
        ("C00", "general"),
        ("C01", "engineering"),
        ("C02", "ops"),
        ("C03", "deploys"),
        ("C04", "design"),
        ("C05", "alerts"),
        ("C06", "security"),
        ("C07", "backend"),
        ("C08", "frontend"),
        ("C09", "random"),
    ];
    let conversations: Vec<Conversation> = channel_names
        .iter()
        .map(|(id, name)| Conversation {
            id: ChannelId::from(*id),
            name: Some((*name).to_owned()),
            is_channel: true,
            is_member: true,
            ..Default::default()
        })
        .collect();
    store
        .upsert_conversations(&workspace, &conversations)
        .unwrap();

    let users: Vec<User> = (0..20)
        .map(|i| User {
            id: UserId::from(format!("U{i:02}")),
            name: format!("user{i:02}"),
            real_name: Some(format!("Engineer {i:02}")),
            profile: Profile {
                display_name: Some(format!("eng{i:02}")),
                ..Default::default()
            },
            ..Default::default()
        })
        .collect();
    store.upsert_users(&workspace, &users).unwrap();

    let topics = [
        "kubernetes cluster autoscaler tuned for peak latency",
        "postgres vacuum completed on shard primary replica",
        "sqlite fts5 index rebuild finished without regressions",
        "canary deploy rolled out cleanly across us-east nodes",
        "grafana dashboard updated with p99 checkout timings",
        "webrtc audio jitter buffer calibrated for huddles",
        "auth keychain migration verified on macos arm64",
        "ci pipeline cache hit rate climbed to ninety percent",
        "tls certificate rotation scheduled ahead of expiry",
        "incident postmortem action items assigned to owners",
    ];

    // Base timestamp: 2026-01-01T00:00:00Z = 1_767_225_600.
    // 10,000 messages spaced 300s apart (~34.7 days: 2026-01-01 through 2026-02-04).
    const TOTAL_MESSAGES: usize = 10_000;
    const BASE_SECS: i64 = 1_767_225_600;
    const STEP_SECS: i64 = 300;
    const BATCH_SIZE: usize = 200;

    let mut per_channel: Vec<(ChannelId, Vec<Message>)> = channel_names
        .iter()
        .map(|(id, _)| {
            (
                ChannelId::from(*id),
                Vec::with_capacity(TOTAL_MESSAGES / 10),
            )
        })
        .collect();

    let mut expected_ops_u03_postmortem = 0usize;
    let mut expected_dense_ts = String::new();
    let mut expected_sparse_newer_ts = String::new();

    for i in 0..TOTAL_MESSAGES {
        let ch_idx = i % channel_names.len();
        let user_idx = (i / channel_names.len() + ch_idx) % 20;
        let secs = BASE_SECS + (i as i64) * STEP_SECS;
        let ts_str = format!("{secs}.{:06}", i % 1_000_000);
        let topic = topics[i % topics.len()];

        // Inject deterministic benchmark needles for exact accuracy checks:
        // 1. Dense BM25 needle vs newer sparse needle for "hypernova".
        let text = if i == 1_234 {
            expected_dense_ts = ts_str.clone();
            "hypernova hypernova hypernova cluster rollout hypernova checklist".to_owned()
        } else if i == 9_876 {
            expected_sparse_newer_ts = ts_str.clone();
            "quick mention of hypernova in weekly sync".to_owned()
        } else if ch_idx == 2 && user_idx == 3 && (i / 200) % 2 == 0 {
            // In #ops (C02) by U03 (user03) with unique needle (25 deterministic matches).
            expected_ops_u03_postmortem += 1;
            format!("ops_postmortem_needle #{i}: {topic} https://status.example/{i}")
        } else if i.is_multiple_of(17) {
            format!("msg #{i}: {topic} https://docs.example/runbook/{i}")
        } else {
            format!("msg #{i}: {topic}")
        };

        let mut m = Message {
            ts: Ts::from(ts_str),
            user: Some(UserId::from(format!("U{user_idx:02}"))),
            text,
            ..Default::default()
        };
        if i.is_multiple_of(23) {
            m.files.push(File {
                id: FileId::from(format!("F{i:05}")),
                name: Some(format!("report-{i}.pdf")),
                ..Default::default()
            });
        }
        if i.is_multiple_of(37) {
            m.reactions.push(Reaction {
                name: "rocket".into(),
                count: 2,
                users: vec![UserId::from("U00"), UserId::from("U01")],
            });
        }
        per_channel[ch_idx].1.push(m);
    }

    let ingest_start = Instant::now();
    for (ch_id, msgs) in &per_channel {
        for chunk in msgs.chunks(BATCH_SIZE) {
            store.upsert_messages(&workspace, ch_id, chunk).unwrap();
        }
    }
    let ingest_elapsed = ingest_start.elapsed();
    let ingest_msgs_per_sec = TOTAL_MESSAGES as f64 / ingest_elapsed.as_secs_f64();

    assert_eq!(
        store.message_count(&workspace).unwrap(),
        TOTAL_MESSAGES as u64
    );
    assert!(expected_ops_u03_postmortem > 0);

    // Build 50 realistic FTS5 queries across Recent, BM25 Relevant, and structured modifiers.
    let queries: Vec<(&str, SearchSort, usize)> = vec![
        // Accuracy-checked benchmark queries first
        ("hypernova", SearchSort::Recent, 10),
        ("hypernova", SearchSort::Relevant, 10),
        (
            "ops_postmortem_needle in:#ops from:@user03",
            SearchSort::Recent,
            50,
        ),
        (
            "ops_postmortem_needle in:#ops from:@user03 has:link",
            SearchSort::Recent,
            50,
        ),
        (
            "kubernetes after:2026-01-05 before:2026-01-15",
            SearchSort::Recent,
            50,
        ),
        (
            "postgres in:#backend after:2026-01-10 before:2026-01-20",
            SearchSort::Recent,
            50,
        ),
        ("sqlite fts5 has:file", SearchSort::Recent, 50),
        (
            "canary deploy in:#deploys has:reaction",
            SearchSort::Recent,
            50,
        ),
        ("grafana checkout", SearchSort::Relevant, 25),
        ("webrtc huddles -staging", SearchSort::Recent, 25),
        // Remaining 40 varied queries to reach 50 total
        ("kubernetes", SearchSort::Recent, 20),
        ("kubernetes", SearchSort::Relevant, 20),
        ("postgres replica", SearchSort::Recent, 20),
        ("postgres replica", SearchSort::Relevant, 20),
        ("sqlite index", SearchSort::Recent, 20),
        ("sqlite index", SearchSort::Relevant, 20),
        ("canary deploy*", SearchSort::Recent, 20),
        ("grafana p99", SearchSort::Recent, 20),
        ("webrtc jitter", SearchSort::Relevant, 20),
        ("keychain arm64", SearchSort::Recent, 20),
        ("pipeline cache", SearchSort::Relevant, 20),
        ("certificate rotation", SearchSort::Recent, 20),
        ("postmortem owners", SearchSort::Relevant, 20),
        ("in:#general kubernetes", SearchSort::Recent, 20),
        ("in:#engineering postgres", SearchSort::Recent, 20),
        ("in:#ops sqlite", SearchSort::Recent, 20),
        ("in:#deploys canary", SearchSort::Recent, 20),
        ("in:#design grafana", SearchSort::Recent, 20),
        ("in:#alerts webrtc", SearchSort::Recent, 20),
        ("in:#security keychain", SearchSort::Recent, 20),
        ("in:#backend pipeline", SearchSort::Recent, 20),
        ("in:#frontend certificate", SearchSort::Recent, 20),
        ("in:#random postmortem", SearchSort::Recent, 20),
        ("from:@user00 latency", SearchSort::Recent, 20),
        ("from:@user05 vacuum", SearchSort::Recent, 20),
        ("from:@user10 rebuild", SearchSort::Recent, 20),
        ("from:@user15 rollout", SearchSort::Recent, 20),
        ("from:U01 has:file", SearchSort::Recent, 20),
        ("from:U02 has:link", SearchSort::Recent, 20),
        ("from:U04 has:reaction", SearchSort::Recent, 20),
        (
            "after:2026-01-01 before:2026-01-10 kubernetes",
            SearchSort::Recent,
            20,
        ),
        (
            "after:2026-01-10 before:2026-01-20 postgres",
            SearchSort::Recent,
            20,
        ),
        (
            "after:2026-01-20 before:2026-01-30 sqlite",
            SearchSort::Recent,
            20,
        ),
        (
            "after:2026-01-15 before:2026-02-01 canary",
            SearchSort::Relevant,
            20,
        ),
        (
            "in:#general in:#engineering latency",
            SearchSort::Recent,
            20,
        ),
        ("-in:#random kubernetes", SearchSort::Recent, 20),
        ("-from:@user00 postgres", SearchSort::Recent, 20),
        ("report-*.pdf", SearchSort::Recent, 20),
        ("\"cluster autoscaler\"", SearchSort::Recent, 20),
        (
            "latency -postgres in:#general after:2026-01-02 before:2026-02-01",
            SearchSort::Relevant,
            20,
        ),
    ];
    assert_eq!(queries.len(), 50);

    let mut latencies_us: Vec<u128> = Vec::with_capacity(queries.len());
    let search_start = Instant::now();

    for (idx, (raw_q, sort, limit)) in queries.iter().enumerate() {
        let parsed = SearchQuery::parse(raw_q);
        let q_start = Instant::now();
        let hits = store
            .search_sorted(&workspace, &parsed, *sort, *limit)
            .unwrap();
        latencies_us.push(q_start.elapsed().as_micros());

        match idx {
            0 => {
                // Recent sort returns newer sparse needle first.
                assert_eq!(hits.len(), 2);
                assert_eq!(hits[0].message.ts.as_str(), expected_sparse_newer_ts);
                assert_eq!(hits[1].message.ts.as_str(), expected_dense_ts);
            }
            1 => {
                // BM25 Relevant sort returns denser needle first.
                assert_eq!(hits.len(), 2);
                assert_eq!(hits[0].message.ts.as_str(), expected_dense_ts);
                assert_eq!(hits[1].message.ts.as_str(), expected_sparse_newer_ts);
            }
            2 | 3 => {
                assert_eq!(hits.len(), expected_ops_u03_postmortem);
                assert!(hits.iter().all(|h| {
                    h.channel == ChannelId::from("C02")
                        && h.message.user == Some(UserId::from("U03"))
                }));
            }
            4 => {
                assert!(!hits.is_empty());
                let lo = crate::query::Date::parse("2026-01-05")
                    .unwrap()
                    .unix_start()
                    + 86_400;
                let hi = crate::query::Date::parse("2026-01-15")
                    .unwrap()
                    .unix_start();
                assert!(hits.iter().all(|h| {
                    let s = h.message.ts.secs().unwrap();
                    s >= lo && s < hi
                }));
            }
            6 => {
                assert!(!hits.is_empty());
                assert!(hits.iter().all(|h| !h.message.files.is_empty()));
            }
            7 => {
                assert!(!hits.is_empty());
                assert!(hits.iter().all(|h| {
                    h.channel == ChannelId::from("C03") && !h.message.reactions.is_empty()
                }));
            }
            _ => {}
        }
    }

    let search_elapsed = search_start.elapsed();
    latencies_us.sort_unstable();
    let avg_ms = (latencies_us.iter().sum::<u128>() as f64) / (latencies_us.len() as f64) / 1_000.0;
    let p50_ms = latencies_us[latencies_us.len() / 2] as f64 / 1_000.0;
    let p95_ms = latencies_us[(latencies_us.len() * 95) / 100] as f64 / 1_000.0;
    let max_ms = *latencies_us.last().unwrap() as f64 / 1_000.0;
    let stats = store.stats(&workspace).unwrap();

    println!(
        "bench_ingest_and_fts_10k_messages:\n  ingest: {} msgs in {:.2} ms ({:.0} msgs/sec), db_bytes={}\n  search: {} FTS5 queries in {:.2} ms (avg={:.2} ms, p50={:.2} ms, p95={:.2} ms, max={:.2} ms)",
        TOTAL_MESSAGES,
        ingest_elapsed.as_secs_f64() * 1_000.0,
        ingest_msgs_per_sec,
        stats.db_bytes(),
        queries.len(),
        search_elapsed.as_secs_f64() * 1_000.0,
        avg_ms,
        p50_ms,
        p95_ms,
        max_ms,
    );
}

#[test]
fn search_include_deleted_opt_in_returns_tombstones() {
    let mut store = Store::open_in_memory().unwrap();
    let live = msg("1700000100.000100", "U1", "aurora live report");
    let doomed = msg("1700000200.000100", "U1", "aurora deleted secret note");
    store.upsert_message(&ws(), &general(), &live).unwrap();
    store.upsert_message(&ws(), &general(), &doomed).unwrap();
    store
        .record_deletion(
            &ws(),
            &general(),
            &Ts::from("1700000200.000100"),
            None,
            None,
        )
        .unwrap();

    // Default search excludes deleted tombstones.
    let q_default = SearchQuery::parse("aurora");
    let hits = store
        .search_sorted(&ws(), &q_default, SearchSort::Recent, 20)
        .unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].message.ts, Ts::from("1700000100.000100"));
    assert!(!hits[0].deleted);

    // Opt-in search returns both live and locally preserved deleted messages.
    let mut q_all = SearchQuery::parse("aurora");
    q_all.filters.include_deleted = true;
    let hits = store
        .search_sorted(&ws(), &q_all, SearchSort::Recent, 20)
        .unwrap();
    assert_eq!(hits.len(), 2);
    assert!(
        hits.iter()
            .any(|h| h.deleted && h.message.ts == Ts::from("1700000200.000100"))
    );
    assert!(
        hits.iter()
            .any(|h| !h.deleted && h.message.ts == Ts::from("1700000100.000100"))
    );
}

#[test]
fn huddle_transcripts_fts5_multilingual_en_sv_and_sessions() {
    let mut store = Store::open_in_memory().unwrap();
    let ch = ChannelId::from("C0HUDDLE");
    let thread_ts = Ts::from("1700001000.000100");
    let u_alice = UserId::from("U0ALICE");
    let u_bob = UserId::from("U0BOB");

    let seg1 = crate::NewHuddleTranscriptSegment {
        channel: &ch,
        call_id: "R0CALL1",
        thread_root_ts: Some(&thread_ts),
        speaker_id: Some(&u_alice),
        lang: Some("sv"),
        source: "local-whisper",
        text: "Vi måste boka ett möte om utcheckningen imorgon",
        at_ms: 1_700_001_001_000,
    };
    let seg2 = crate::NewHuddleTranscriptSegment {
        channel: &ch,
        call_id: "R0CALL1",
        thread_root_ts: Some(&thread_ts),
        speaker_id: Some(&u_bob),
        lang: Some("en"),
        source: "local-whisper",
        text: "Sounds good, let's verify the checkout deployment before lunch",
        at_ms: 1_700_001_005_000,
    };
    store
        .insert_huddle_transcript_segment(&ws(), &seg1)
        .unwrap();
    store
        .insert_huddle_transcript_segment(&ws(), &seg2)
        .unwrap();

    let call_lines = store.huddle_transcript_for_call(&ws(), "R0CALL1").unwrap();
    assert_eq!(call_lines.len(), 2);
    assert_eq!(call_lines[0].lang.as_deref(), Some("sv"));
    assert_eq!(call_lines[1].lang.as_deref(), Some("en"));

    let by_thread = store
        .huddle_transcript_for_thread(&ws(), &ch, &thread_ts)
        .unwrap();
    assert_eq!(by_thread.len(), 2);
    let counts = store.huddle_transcript_counts_by_thread(&ws()).unwrap();
    assert_eq!(
        counts.get(&(ch.clone(), thread_ts.clone())),
        Some(&("R0CALL1".to_owned(), 2))
    );

    let sessions = store
        .list_huddle_transcript_sessions(&ws(), None, 20)
        .unwrap();
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].call_id, "R0CALL1");
    assert_eq!(sessions[0].segment_count, 2);
    assert_eq!(sessions[0].languages, vec!["en", "sv"]);

    // Diacritic-insensitive Swedish FTS5 search ("mote" matches "möte").
    let sv_hits = store
        .search_huddle_transcripts(&ws(), "mote", None, None, 20)
        .unwrap();
    assert_eq!(sv_hits.len(), 1);
    assert_eq!(sv_hits[0].speaker_id, Some(u_alice));

    // Language filter narrows bilingual meeting cleanly.
    let en_only = store
        .search_huddle_transcripts(&ws(), "", Some(&ch), Some("en"), 20)
        .unwrap();
    assert_eq!(en_only.len(), 1);
    assert_eq!(en_only[0].speaker_id, Some(u_bob.clone()));

    // Quotes, trailing wildcards, and punctuation-only inputs must not fail FTS5 parsing.
    let quoted_hits = store
        .search_huddle_transcripts(&ws(), r#"deploy* "checkout""#, None, None, 20)
        .unwrap();
    assert_eq!(quoted_hits.len(), 1);
    assert_eq!(quoted_hits[0].speaker_id, Some(u_bob));
    let punct_only = store
        .search_huddle_transcripts(&ws(), r#"""" ***"#, None, None, 20)
        .unwrap();
    assert_eq!(punct_only.len(), 2);

    let rev_before_del = Store::message_revision();
    assert_eq!(store.delete_huddle_transcript(&ws(), "R0CALL1").unwrap(), 2);
    assert!(Store::message_revision() > rev_before_del);
    assert!(
        store
            .search_huddle_transcripts(&ws(), "mote", None, None, 20)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn recent_reads_use_their_indexes_and_threads_filter_correctly() {
    let mut store = Store::open_in_memory().unwrap();
    let workspace = SqlValue::Text(ws().as_str().to_owned());
    for (sql, args, index) in [
        (
            RECENT_THREADS_WORKSPACE_SQL,
            vec![workspace.clone(), SqlValue::Integer(10)],
            "message_current_threads",
        ),
        (
            super::archive::RECENT_MESSAGES_BY_SUBTYPE_SQL,
            vec![
                workspace.clone(),
                SqlValue::Text(MessageSubtype::HuddleThread.as_str().to_owned()),
                SqlValue::Integer(10),
            ],
            "message_current_subtype",
        ),
    ] {
        let mut stmt = store
            .conn
            .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
            .unwrap();
        let plan: Vec<String> = stmt
            .query_map(params_from_iter(args), |r| r.get::<_, String>(3))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert!(
            plan.iter()
                .any(|detail| detail.contains(&format!("USING INDEX {index}"))),
            "expected {index} in the plan of {sql:?}, got {plan:?}"
        );
    }

    let mut root1 = msg("1700000001.000100", "U1", "thread one");
    root1.reply_count = Some(2);
    let mut root2 = msg("1700000003.000100", "U2", "thread two");
    root2.reply_count = Some(5);
    let mut zero_replies = msg("1700000004.000100", "U1", "zero replies");
    zero_replies.reply_count = Some(0);
    let plain = msg("1700000005.000100", "U1", "plain message");
    let mut deleted_root = msg("1700000006.000100", "U1", "deleted thread");
    deleted_root.reply_count = Some(4);

    store
        .upsert_messages(&ws(), &general(), &[root1, zero_replies, plain])
        .unwrap();
    store
        .upsert_message(&ws(), &ChannelId::from("C2"), &root2)
        .unwrap();
    store
        .upsert_message(&ws(), &general(), &deleted_root)
        .unwrap();
    store
        .record_deletion(
            &ws(),
            &general(),
            &deleted_root.ts,
            None,
            Some(&deleted_root),
        )
        .unwrap();

    let all = store.recent_threads(&ws(), None, 10).unwrap();
    let all_texts: Vec<&str> = all.iter().map(|m| m.message.text.as_str()).collect();
    assert_eq!(all_texts, ["thread two", "thread one"]);

    let c1_only = store.recent_threads(&ws(), Some(&general()), 10).unwrap();
    let c1_texts: Vec<&str> = c1_only.iter().map(|m| m.message.text.as_str()).collect();
    assert_eq!(c1_texts, ["thread one"]);
}

#[test]
fn empty_upsert_does_not_bump_revision_while_transcript_insert_does() {
    let mut store = Store::open_in_memory().unwrap();
    let rev = store.local_message_revision();
    store.upsert_messages(&ws(), &general(), &[]).unwrap();
    assert_eq!(store.local_message_revision(), rev);

    let seg = crate::NewHuddleTranscriptSegment {
        channel: &general(),
        call_id: "R0REV",
        thread_root_ts: None,
        speaker_id: None,
        lang: Some("en"),
        source: "chime",
        text: "   ",
        at_ms: 1_700_000_000_000,
    };
    assert_eq!(
        store.insert_huddle_transcript_segment(&ws(), &seg).unwrap(),
        0
    );
    assert_eq!(store.local_message_revision(), rev);

    let seg_non_empty = crate::NewHuddleTranscriptSegment {
        text: "hello huddle",
        ..seg
    };
    assert!(
        store
            .insert_huddle_transcript_segment(&ws(), &seg_non_empty)
            .unwrap()
            > 0
    );
    assert!(store.local_message_revision() > rev);
}

#[test]
fn v10_to_v11_migration_backfills_message_file_and_inline_clip_transcripts() {
    let dir = std::env::temp_dir().join(format!(
        "slackless-store-v10-v11-migration-{}",
        std::process::id()
    ));
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join("v10.sqlite");
    let _ = std::fs::remove_file(&path);

    // Bootstrap strictly at schema V10 with:
    // 1. A clip message carrying Slack inline `transcription.preview.content` (compressed BLOB json).
    // 2. A clip message carrying Slack inline `transcription.text` (plain TEXT json).
    // 3. A video file message with no inline transcript yet (still backfilled in `message_file`).
    {
        let conn = Connection::open(&path).unwrap();
        schema::apply_up_to_for_test(&conn, 10);
        assert_eq!(schema::schema_version(&conn).unwrap(), 10);

        let mut clip_preview_file = File {
            id: FileId::from("F_PREVIEW"),
            name: Some("standup_clip.mp4".into()),
            ..Default::default()
        };
        clip_preview_file.extra.insert(
            "transcription".into(),
            serde_json::json!({
                "preview": {
                    "content": "  We decided to ship the quantum widget on Friday morning  "
                },
                "text": "fallback text ignored when preview content exists"
            }),
        );
        let mut msg_preview = msg("1700010001.000100", "U1", "Check this clip");
        msg_preview.files = vec![clip_preview_file];
        // Pad JSON >= 160 bytes so encode_json_value compresses it to zlib BLOB.
        let preview_json = encode_json_value(&serde_json::to_string(&msg_preview).unwrap(), false);
        assert!(matches!(preview_json, SqlValue::Blob(_)));

        let mut clip_text_file = File {
            id: FileId::from("F_TEXT"),
            name: Some("voice_note.m4a".into()),
            ..Default::default()
        };
        clip_text_file.extra.insert(
            "transcription".into(),
            serde_json::json!({ "text": "Swedish fika at klockan tre på eftermiddagen" }),
        );
        let mut msg_text = msg("1700010002.000100", "U2", "");
        msg_text.files = vec![clip_text_file];
        let text_json = SqlValue::Text(serde_json::to_string(&msg_text).unwrap());

        let video_no_tx_file = File {
            id: FileId::from("F_LOCAL"),
            name: Some("demo.mp4".into()),
            ..Default::default()
        };
        let mut msg_no_tx = msg("1700010003.000100", "U3", "Recorded demo");
        msg_no_tx.files = vec![video_no_tx_file];
        let no_tx_json = SqlValue::Text(serde_json::to_string(&msg_no_tx).unwrap());

        conn.execute(
            "INSERT INTO message_current
             (workspace_id, channel_id, ts, ts_key, edit_ts, user_id, text, file_names, deleted,
              has_link, has_file, has_reaction, is_pinned, reply_count, json, updated_at)
             VALUES
             ('T1','C1','1700010001.000100',1700010001000100,'','U1','Check this clip','standup_clip.mp4',0,0,1,0,0,NULL,?1,100),
             ('T1','C1','1700010002.000100',1700010002000100,'','U2','','voice_note.m4a',0,0,1,0,0,NULL,?2,101),
             ('T1','C1','1700010003.000100',1700010003000100,'','U3','Recorded demo','demo.mp4',0,0,1,0,0,NULL,?3,102)",
            params![preview_json, text_json, no_tx_json],
        )
        .unwrap();
    }

    // Opening via Store::open migrates V10 -> latest and runs the post-V11 backfill.
    let mut store = Store::open(&path).unwrap();
    assert_eq!(store.schema_version().unwrap(), crate::SCHEMA_VERSION);

    // Inline `transcription.preview.content` from compressed BLOB JSON is searchable immediately!
    let hits = store
        .search(&ws(), &SearchQuery::parse("quantum widget"), 10)
        .unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].message.ts, Ts::from("1700010001.000100"));

    // Inline `transcription.text` is searchable (diacritic-insensitive: "pa" matches "på").
    let hits_sv = store
        .search(&ws(), &SearchQuery::parse("klockan pa eftermiddagen"), 10)
        .unwrap();
    assert_eq!(hits_sv.len(), 1);
    assert_eq!(hits_sv[0].message.ts, Ts::from("1700010002.000100"));

    // `message_file` was backfilled even for the video with no inline transcript, so local
    // transcription immediately links and indexes that existing message!
    let updated = store
        .upsert_file_transcript(
            &ws(),
            &FileId::from("F_LOCAL"),
            "parakeet-v3",
            "backfilled demo video spoken phrase",
        )
        .unwrap();
    assert_eq!(updated, 1);
    let hits_local = store
        .search(
            &ws(),
            &SearchQuery::parse("backfilled demo video spoken"),
            10,
        )
        .unwrap();
    assert_eq!(hits_local.len(), 1);
    assert_eq!(hits_local[0].message.ts, Ts::from("1700010003.000100"));

    // FTS5 integrity check passes cleanly.
    store
        .conn
        .execute(
            "INSERT INTO message_fts(message_fts) VALUES('integrity-check')",
            [],
        )
        .unwrap();

    drop(store);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn file_transcripts_upsert_search_edit_preserve_multi_file_and_delete() {
    let _revision_guard = revision_guard();
    let mut store = Store::open_in_memory().unwrap();
    let video_id = FileId::from("F_VID_1");
    let audio_id = FileId::from("F_AUD_2");

    let mut audio_with_inline = File {
        id: audio_id.clone(),
        name: Some("clip2.m4a".into()),
        ..Default::default()
    };
    audio_with_inline.extra.insert(
        "transcription".into(),
        serde_json::json!({ "text": "inline slack audio note" }),
    );

    let video_file = File {
        id: video_id.clone(),
        name: Some("architecture_walkthrough.mp4".into()),
        ..Default::default()
    };

    let mut m = msg("1700020001.000100", "U1", "Here is the walkthrough");
    m.files = vec![video_file.clone(), audio_with_inline.clone()];
    store.upsert_message(&ws(), &general(), &m).unwrap();

    // Before local transcription: unique spoken phrase is NOT matched, while inline transcript IS.
    assert!(
        store
            .search(&ws(), &SearchQuery::parse("zebrafish pipeline"), 10)
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        store
            .search(&ws(), &SearchQuery::parse("inline slack audio"), 10)
            .unwrap()
            .len(),
        1
    );

    // Local transcription indexes the video file while preserving the second file's transcript.
    let rev_before = Store::message_revision();
    let updated = store
        .upsert_file_transcript(
            &ws(),
            &video_id,
            "parakeet-v3",
            "  The zebrafish pipeline runs every midnight  ",
        )
        .unwrap();
    assert_eq!(updated, 1);
    assert!(Store::message_revision() > rev_before);

    let hits = store
        .search(&ws(), &SearchQuery::parse("zebrafish pipeline"), 10)
        .unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].message.ts, m.ts);
    // Second attached file's inline transcript is still preserved!
    assert_eq!(
        store
            .search(&ws(), &SearchQuery::parse("inline slack audio"), 10)
            .unwrap()
            .len(),
        1
    );

    // `file_transcript` and `all_file_transcripts` return the trimmed persisted transcript,
    // scoped per workspace.
    let stored = store.file_transcript(&ws(), &video_id).unwrap().unwrap();
    assert_eq!(stored.file_id, video_id);
    assert_eq!(stored.source, "parakeet-v3");
    assert_eq!(stored.text, "The zebrafish pipeline runs every midnight");
    assert!(stored.updated_at > 0);

    let all = store.all_file_transcripts(&ws()).unwrap();
    assert_eq!(all.len(), 1);
    assert_eq!(
        all.get(&video_id).map(String::as_str),
        Some("The zebrafish pipeline runs every midnight")
    );
    assert!(
        store
            .all_file_transcripts(&TeamId::from("T2"))
            .unwrap()
            .is_empty()
    );

    // Re-upserting / editing the message preserves the stored file_transcript in message_fts!
    let mut edited = m.clone();
    edited.text = "Here is the updated walkthrough".into();
    edited.edited = Some(Edited {
        user: Some(UserId::from("U1")),
        ts: Ts::from("1700020001.000500"),
    });
    store.upsert_message(&ws(), &general(), &edited).unwrap();

    let hits_after_edit = store
        .search(&ws(), &SearchQuery::parse("zebrafish pipeline"), 10)
        .unwrap();
    assert_eq!(hits_after_edit.len(), 1);
    assert_eq!(
        hits_after_edit[0].message.text,
        "Here is the updated walkthrough"
    );

    // Storage breakdown reports `file_transcript` and `message_file` counts.
    let breakdown = store.storage_breakdown(&ws(), 5).unwrap();
    let table_map: HashMap<&str, u64> = breakdown
        .tables
        .iter()
        .map(|(k, v)| (k.as_str(), *v))
        .collect();
    assert_eq!(table_map.get("file_transcript"), Some(&1));
    assert_eq!(table_map.get("message_file"), Some(&2));

    // Deleting a non-existent transcript returns false without bumping revision.
    let rev_before_noop = store.local_message_revision();
    assert!(
        !store
            .delete_file_transcript(&ws(), &FileId::from("F_MISSING"))
            .unwrap()
    );
    assert_eq!(store.local_message_revision(), rev_before_noop);

    // Deleting the stored transcript removes it from `file_transcript` AND `message_fts`,
    // while keeping the second file's inline transcript intact.
    assert!(store.delete_file_transcript(&ws(), &video_id).unwrap());
    assert!(store.local_message_revision() > rev_before_noop);
    assert!(store.file_transcript(&ws(), &video_id).unwrap().is_none());
    assert!(store.all_file_transcripts(&ws()).unwrap().is_empty());
    assert!(
        store
            .search(&ws(), &SearchQuery::parse("zebrafish pipeline"), 10)
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        store
            .search(&ws(), &SearchQuery::parse("inline slack audio"), 10)
            .unwrap()
            .len(),
        1
    );

    // Whitespace-only transcript upsert is a no-op returning 0.
    assert_eq!(
        store
            .upsert_file_transcript(&ws(), &video_id, "whisper-turbo", "   \n\t  ")
            .unwrap(),
        0
    );
    assert!(store.file_transcript(&ws(), &video_id).unwrap().is_none());

    // Transcript stored BEFORE a message arrives is indexed immediately when the message is upserted,
    // and updating a transcript shared across multiple messages updates all carrying messages.
    let shared_id = FileId::from("F_SHARED");
    assert_eq!(
        store
            .upsert_file_transcript(
                &ws(),
                &shared_id,
                "whisper-turbo",
                "initial shared clip phrase",
            )
            .unwrap(),
        0
    );
    let shared_file = File {
        id: shared_id.clone(),
        name: Some("shared.mp4".into()),
        ..Default::default()
    };
    let mut m1 = msg("1700030001.000100", "U1", "first post");
    m1.files = vec![shared_file.clone()];
    let mut m2 = msg("1700030002.000100", "U2", "second post");
    m2.files = vec![shared_file];
    store.upsert_message(&ws(), &general(), &m1).unwrap();
    store
        .upsert_message(&ws(), &ChannelId::from("C2"), &m2)
        .unwrap();

    assert_eq!(
        store
            .search_sorted(
                &ws(),
                &SearchQuery::parse("initial shared clip"),
                SearchSort::Relevant,
                10,
            )
            .unwrap()
            .len(),
        2
    );
    assert_eq!(
        store
            .upsert_file_transcript(
                &ws(),
                &shared_id,
                "parakeet-v3",
                "revised shared clip phrase",
            )
            .unwrap(),
        2
    );
    assert!(
        store
            .search(&ws(), &SearchQuery::parse("initial shared clip"), 10)
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        store
            .search(&ws(), &SearchQuery::parse("revised shared clip"), 10)
            .unwrap()
            .len(),
        2
    );
}

#[test]
fn extract_inline_file_transcript_precedence_and_empty_filtering() {
    let mut file = File {
        id: FileId::from("F_META"),
        // Code snippet `preview` is NOT treated as a spoken clip transcript.
        preview: Some("fn main() {}".into()),
        ..Default::default()
    };
    assert_eq!(extract_inline_file_transcript(&file), None);

    file.extra
        .insert("transcript".into(), serde_json::json!("  direct clip  "));
    assert_eq!(
        extract_inline_file_transcript(&file).as_deref(),
        Some("direct clip")
    );

    file.extra.insert(
        "transcription".into(),
        serde_json::json!({ "text": "  transcription text  " }),
    );
    assert_eq!(
        extract_inline_file_transcript(&file).as_deref(),
        Some("transcription text")
    );

    file.extra.insert(
        "transcription".into(),
        serde_json::json!({
            "preview": { "content": "  preview content wins  " },
            "text": "transcription text"
        }),
    );
    assert_eq!(
        extract_inline_file_transcript(&file).as_deref(),
        Some("preview content wins")
    );

    // Blank preview falls back to transcription.text.
    file.extra.insert(
        "transcription".into(),
        serde_json::json!({
            "preview": { "content": "   " },
            "text": "fallback text"
        }),
    );
    assert_eq!(
        extract_inline_file_transcript(&file).as_deref(),
        Some("fallback text")
    );
}

#[test]
fn file_transcripts_preserve_timed_cues_while_indexing_plain_text_in_fts5() {
    let mut store = Store::open_in_memory().unwrap();
    let video_id = FileId::from("F_TIMED_VID");
    let msg = Message {
        ts: Ts::from("1700001000.000100"),
        user: Some(UserId::from("U1")),
        text: "Check out this demo".into(),
        files: vec![File {
            id: video_id.clone(),
            name: Some("demo.mp4".into()),
            mimetype: Some("video/mp4".into()),
            ..Default::default()
        }],
        ..Default::default()
    };
    store
        .upsert_message(&ws(), &ChannelId::from("C1"), &msg)
        .unwrap();

    let cues = vec![
        crate::types::TranscriptCue {
            start_secs: 0.5,
            end_secs: 3.25,
            text: "Welcome to the checkout demo.".into(),
        },
        crate::types::TranscriptCue {
            start_secs: 3.5,
            end_secs: 7.0,
            text: "Latency dropped by half.".into(),
        },
    ];
    let updated = store
        .upsert_file_transcript_with_cues(
            &ws(),
            &video_id,
            "parakeet-v3",
            "Welcome to the checkout demo. Latency dropped by half.",
            &cues,
        )
        .unwrap();
    assert_eq!(updated, 1);

    let stored = store.file_transcript(&ws(), &video_id).unwrap().unwrap();
    assert_eq!(stored.source, "parakeet-v3");
    assert_eq!(
        stored.text,
        "Welcome to the checkout demo. Latency dropped by half."
    );
    assert_eq!(stored.cues, cues);

    let all_cues = store.all_file_transcript_cues(&ws()).unwrap();
    assert_eq!(all_cues.get(&video_id), Some(&cues));
    assert!(
        store
            .all_file_transcript_cues(&TeamId::from("T_OTHER"))
            .unwrap()
            .is_empty()
    );

    // Plain transcript words are searchable in FTS5, while JSON cue metadata keys are NOT indexed.
    assert_eq!(
        store
            .search(&ws(), &SearchQuery::parse("checkout latency"), 10)
            .unwrap()
            .len(),
        1
    );
    assert!(
        store
            .search(&ws(), &SearchQuery::parse("start_secs"), 10)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn cross_workspace_search_covers_messages_snippets_canvases_and_file_transcripts() {
    let mut store = Store::open_in_memory().unwrap();
    let ws1 = TeamId::from("T_ACME");
    let ws2 = TeamId::from("T_BETA");
    let c1 = ChannelId::from("C_ENG");
    let c2 = ChannelId::from("C_OPS");

    store
        .upsert_conversation(
            &ws1,
            &Conversation {
                id: c1.clone(),
                name: Some("engineering".into()),
                is_channel: true,
                is_member: true,
                ..Default::default()
            },
        )
        .unwrap();
    store
        .upsert_conversation(
            &ws2,
            &Conversation {
                id: c2.clone(),
                name: Some("ops".into()),
                is_channel: true,
                is_member: true,
                ..Default::default()
            },
        )
        .unwrap();

    // Plain message in ws1.
    store
        .upsert_message(
            &ws1,
            &c1,
            &msg("1700030001.000100", "U1", "aurora rollout checklist"),
        )
        .unwrap();

    // Snippet attachment in ws2 (searchable via File::preview).
    let mut snippet_msg = msg("1700030002.000100", "U2", "Shared snippet");
    snippet_msg.files = vec![File {
        id: FileId::from("F_SNIP"),
        name: Some("deploy.sh".into()),
        mode: Some(crate::types::FileMode::Snippet),
        preview: Some("export AURORA_REGION=eu-north-1".into()),
        ..Default::default()
    }];
    store.upsert_message(&ws2, &c2, &snippet_msg).unwrap();

    // Canvas attachment in ws1 (searchable via extra["canvas_markdown"]).
    let mut canvas_file = File {
        id: FileId::from("F_CANVAS"),
        title: Some("Q4 Architecture".into()),
        filetype: Some("quip".into()),
        ..Default::default()
    };
    canvas_file.extra.insert(
        "canvas_markdown".into(),
        serde_json::json!("# Aurora Architecture\nMulti-region failover plan"),
    );
    let mut canvas_msg = msg("1700030003.000100", "U1", "Updated docs");
    canvas_msg.files = vec![canvas_file];
    store.upsert_message(&ws1, &c1, &canvas_msg).unwrap();

    // Video message in ws2 whose transcript is added via `upsert_file_transcript`.
    let mut clip_msg = msg("1700030004.000100", "U2", "Weekly sync recording");
    clip_msg.files = vec![File {
        id: FileId::from("F_CLIP"),
        name: Some("sync.mp4".into()),
        ..Default::default()
    }];
    store.upsert_message(&ws2, &c2, &clip_msg).unwrap();
    store
        .upsert_file_transcript(
            &ws2,
            &FileId::from("F_CLIP"),
            "parakeet-v3",
            "We confirmed aurora failover completed in twelve seconds",
        )
        .unwrap();

    // Standalone file_transcript (not attached to any message) in ws1.
    store
        .upsert_file_transcript(
            &ws1,
            &FileId::from("F_ORPHAN"),
            "whisper-turbo",
            "Standalone aurora audio memo",
        )
        .unwrap();

    // Cross-workspace FTS5 search finds all 4 message hits newest-first with workspace attribution.
    let hits = store
        .search_all_workspaces(&SearchQuery::parse("aurora"), SearchSort::Recent, 20)
        .unwrap();
    assert_eq!(hits.len(), 4);
    assert_eq!(hits[0].workspace, ws2);
    assert_eq!(hits[0].message.ts, Ts::from("1700030004.000100"));
    assert_eq!(hits[1].workspace, ws1);
    assert_eq!(hits[1].message.ts, Ts::from("1700030003.000100"));
    assert_eq!(hits[2].workspace, ws2);
    assert_eq!(hits[2].message.ts, Ts::from("1700030002.000100"));
    assert_eq!(hits[3].workspace, ws1);
    assert_eq!(hits[3].message.ts, Ts::from("1700030001.000100"));

    // Relevant sort populates BM25 ranks.
    let ranked = store
        .search_all_workspaces(&SearchQuery::parse("aurora"), SearchSort::Relevant, 20)
        .unwrap();
    assert_eq!(ranked.len(), 4);
    assert!(ranked.iter().all(|h| h.rank.is_some()));

    // Channel modifier filters accurately per workspace.
    let ops_only = store
        .search_all_workspaces(
            &SearchQuery::parse("aurora in:#ops"),
            SearchSort::Recent,
            20,
        )
        .unwrap();
    assert_eq!(ops_only.len(), 2);
    assert!(ops_only.iter().all(|h| h.workspace == ws2));

    // Standalone + attached file transcripts are both found via `search_file_transcripts(None, ...)`.
    let ft_hits = store
        .search_file_transcripts(None, &SearchQuery::parse("aurora"), 10)
        .unwrap();
    assert_eq!(ft_hits.len(), 2);
    let orphan = ft_hits
        .iter()
        .find(|f| f.transcript.file_id == FileId::from("F_ORPHAN"))
        .expect("orphan transcript");
    assert_eq!(orphan.workspace, ws1);
    assert_eq!(orphan.channel, None);
    let attached = ft_hits
        .iter()
        .find(|f| f.transcript.file_id == FileId::from("F_CLIP"))
        .expect("attached transcript");
    assert_eq!(attached.workspace, ws2);
    assert_eq!(attached.channel, Some(c2.clone()));

    // Huddle transcripts cross-workspace search.
    store
        .insert_huddle_transcript_segment(
            &ws1,
            &NewHuddleTranscriptSegment {
                channel: &c1,
                call_id: "R1",
                thread_root_ts: None,
                speaker_id: Some(&UserId::from("U1")),
                lang: Some("en"),
                source: "parakeet-v3",
                text: "Aurora kickoff in engineering",
                at_ms: 1_700_030_010_000,
            },
        )
        .unwrap();
    store
        .insert_huddle_transcript_segment(
            &ws2,
            &NewHuddleTranscriptSegment {
                channel: &c2,
                call_id: "R2",
                thread_root_ts: None,
                speaker_id: Some(&UserId::from("U2")),
                lang: Some("sv"),
                source: "parakeet-v3",
                text: "Aurora driftsättning i ops",
                at_ms: 1_700_030_020_000,
            },
        )
        .unwrap();
    let huddle_hits = store
        .search_huddle_transcripts_all("aurora", None, 10)
        .unwrap();
    assert_eq!(huddle_hits.len(), 2);
    assert_eq!(huddle_hits[0].workspace, ws2);
    assert_eq!(huddle_hits[1].workspace, ws1);

    // Empty query + lang prefix scans across all workspaces without FTS MATCH; limit 0 -> empty.
    let sv_only = store
        .search_huddle_transcripts_all("", Some("sv"), 10)
        .unwrap();
    assert_eq!(sv_only.len(), 1);
    assert_eq!(sv_only[0].workspace, ws2);
    assert!(
        store
            .search_huddle_transcripts_all("aurora", None, 0)
            .unwrap()
            .is_empty()
    );

    // `list_workspaces` & `channel_message_counts`.
    assert_eq!(
        store.list_workspaces().unwrap(),
        vec![ws1.clone(), ws2.clone()]
    );
    let counts = store.channel_message_counts(&ws1).unwrap();
    assert_eq!(counts.get(&c1), Some(&2));
}

#[test]
fn outbox_crud_status_transitions_filtering_and_workspace_isolation() {
    let mut store = Store::open_in_memory().unwrap();
    let ws1 = TeamId::from("T1");
    let ws2 = TeamId::from("T2");
    let c1 = ChannelId::from("C1");
    let c2 = ChannelId::from("C2");
    let thread_ts = Ts::from("1700000100.000100");

    // Enqueue all 4 kinds across channels/threads/workspaces.
    let item1 = store
        .enqueue_outbox(
            &ws1,
            &NewOutboxItem {
                channel_id: &c1,
                thread_ts: None,
                kind: OutboxKind::Message,
                payload_json: r#"{"type":"message","text":"first"}"#,
                last_error: None,
            },
        )
        .unwrap();
    let item2 = store
        .enqueue_outbox(
            &ws1,
            &NewOutboxItem {
                channel_id: &c1,
                thread_ts: Some(&thread_ts),
                kind: OutboxKind::Reply,
                payload_json: r#"{"type":"reply","text":"thread reply"}"#,
                last_error: Some("network timeout"),
            },
        )
        .unwrap();
    let item3 = store
        .enqueue_outbox(
            &ws1,
            &NewOutboxItem {
                channel_id: &c2,
                thread_ts: None,
                kind: OutboxKind::ReactionAdd,
                payload_json: r#"{"type":"reaction_add","name":"tada"}"#,
                last_error: None,
            },
        )
        .unwrap();
    let item4 = store
        .enqueue_outbox(
            &ws2,
            &NewOutboxItem {
                channel_id: &c1,
                thread_ts: None,
                kind: OutboxKind::ReactionRemove,
                payload_json: r#"{"type":"reaction_remove","name":"eyes"}"#,
                last_error: None,
            },
        )
        .unwrap();

    assert!(item1.id < item2.id && item2.id < item3.id);
    assert_eq!(item1.status, OutboxStatus::Pending);
    assert_eq!(item1.attempts, 0);
    assert_eq!(item2.last_error.as_deref(), Some("network timeout"));
    assert_eq!(store.outbox_counts(&ws1).unwrap(), (3, 0));
    assert_eq!(store.outbox_counts(&ws2).unwrap(), (1, 0));

    // Channel/thread scoped queries isolate channel messages vs thread replies.
    let ch1_top = store.list_outbox_for_channel(&ws1, &c1, None).unwrap();
    assert_eq!(ch1_top.len(), 1);
    assert_eq!(ch1_top[0].id, item1.id);

    let ch1_thread = store
        .list_outbox_for_channel(&ws1, &c1, Some(&thread_ts))
        .unwrap();
    assert_eq!(ch1_thread.len(), 1);
    assert_eq!(ch1_thread[0].id, item2.id);

    // Atomic mark_outbox_sending claims once and rejects double-claim.
    assert!(store.mark_outbox_sending(item1.id).unwrap());
    assert!(!store.mark_outbox_sending(item1.id).unwrap());
    let claimed = store.get_outbox_item(item1.id).unwrap().unwrap();
    assert_eq!(claimed.status, OutboxStatus::Sending);
    assert_eq!(claimed.attempts, 1);

    // Crash recovery resets `'sending'` rows back to `'pending'`, refreshing the transcript only
    // when a row changed.
    let before = store.local_message_revision();
    assert_eq!(store.reset_outbox_sending_to_pending(&ws1).unwrap(), 1);
    assert_eq!(store.local_message_revision(), before + 1);
    assert_eq!(store.reset_outbox_sending_to_pending(&ws1).unwrap(), 0);
    assert_eq!(store.local_message_revision(), before + 1);
    let recovered = store.get_outbox_item(item1.id).unwrap().unwrap();
    assert_eq!(recovered.status, OutboxStatus::Pending);
    assert_eq!(recovered.attempts, 1);

    // Fail item2 -> excluded from list_outbox_pending, counted as failed.
    assert!(store.mark_outbox_sending(item2.id).unwrap());
    assert!(store.mark_outbox_failed(item2.id, "http 503").unwrap());
    let failed = store.get_outbox_item(item2.id).unwrap().unwrap();
    assert_eq!(failed.status, OutboxStatus::Failed);
    assert_eq!(failed.attempts, 1);
    assert_eq!(failed.last_error.as_deref(), Some("http 503"));
    assert_eq!(store.outbox_counts(&ws1).unwrap(), (2, 1));
    let pending_ids: Vec<i64> = store
        .list_outbox_pending(&ws1)
        .unwrap()
        .into_iter()
        .map(|i| i.id)
        .collect();
    assert_eq!(pending_ids, vec![item1.id, item3.id]);

    // Reset item2 back to pending clears last_error and restores pending list order.
    assert!(store.reset_outbox_item_pending(item2.id).unwrap());
    let reset = store.get_outbox_item(item2.id).unwrap().unwrap();
    assert_eq!(reset.status, OutboxStatus::Pending);
    assert_eq!(reset.last_error, None);
    assert_eq!(store.outbox_counts(&ws1).unwrap(), (3, 0));

    // Stats and storage breakdown include outbox rows.
    let stats = store.stats(&ws1).unwrap();
    assert_eq!(stats.offline_queued, 3);
    let breakdown = store.storage_breakdown(&ws1, 5).unwrap();
    assert!(
        breakdown
            .tables
            .iter()
            .any(|(name, cnt)| name == "outbox" && *cnt == 3)
    );

    // Delete & clear respect workspace isolation.
    assert!(store.delete_outbox_item(item1.id).unwrap());
    assert!(!store.delete_outbox_item(item1.id).unwrap());
    assert_eq!(store.list_outbox(&ws1).unwrap().len(), 2);
    assert_eq!(store.clear_outbox(&ws1).unwrap(), 2);
    assert!(store.list_outbox(&ws1).unwrap().is_empty());
    assert_eq!(store.list_outbox(&ws2).unwrap().len(), 1);
    assert_eq!(store.list_outbox(&ws2).unwrap()[0].id, item4.id);
}

#[test]
fn catchup_store_queries_filter_by_cutoff_and_exclude_deleted() {
    let mut store = Store::open_in_memory().unwrap();
    let ws = TeamId::from("T1");
    let c1 = ChannelId::from("C1");

    let old_msg = msg("1700000100.000100", "U1", "before cutoff");
    let new_msg = msg("1700000500.000100", "U2", "after cutoff");
    let mut del_msg = msg("1700000600.000100", "U2", "will be deleted");
    del_msg.files.push(File {
        id: FileId::from("F_CLIP"),
        name: Some("standup.mp4".into()),
        title: Some("Standup Recording".into()),
        ..Default::default()
    });
    let mut live_clip_msg = msg("1700000550.000100", "U1", "check clip");
    live_clip_msg.files.push(File {
        id: FileId::from("F_LIVE"),
        name: Some("demo.mp4".into()),
        ..Default::default()
    });

    store
        .upsert_messages(&ws, &c1, &[old_msg, new_msg, del_msg, live_clip_msg])
        .unwrap();
    store
        .record_deletion(
            &ws,
            &c1,
            &Ts::from("1700000600.000100"),
            Some(&Ts::from("1700000601.000100")),
            None,
        )
        .unwrap();

    let recent = store.messages_since(&ws, 1_700_000_400, 10).unwrap();
    assert_eq!(recent.len(), 2);
    assert_eq!(recent[0].message.ts.as_str(), "1700000550.000100");
    assert_eq!(recent[1].message.ts.as_str(), "1700000500.000100");

    let by_key = store
        .messages_by_keys(
            &ws,
            &[
                (c1.clone(), Ts::from("1700000100.000100")),
                (c1.clone(), Ts::from("1700000600.000100")),
            ],
        )
        .unwrap();
    assert_eq!(by_key.len(), 1);
    assert!(by_key.contains_key(&(c1.clone(), Ts::from("1700000100.000100"))));

    store
        .upsert_file_transcript(&ws, &FileId::from("F_LIVE"), "parakeet", "demo transcript")
        .unwrap();
    let clips = store.recent_file_transcripts_since(&ws, 0, 10).unwrap();
    assert_eq!(clips.len(), 1);
    assert_eq!(clips[0].file_id, FileId::from("F_LIVE"));
    assert_eq!(clips[0].channel, Some(c1.clone()));
    assert_eq!(clips[0].message_ts, Some(Ts::from("1700000550.000100")));
    assert_eq!(clips[0].title.as_deref(), Some("demo.mp4"));

    store
        .insert_huddle_transcript_segment(
            &ws,
            &NewHuddleTranscriptSegment {
                channel: &c1,
                call_id: "R_OLD",
                thread_root_ts: None,
                speaker_id: Some(&UserId::from("U1")),
                lang: Some("en"),
                source: "chime",
                text: "old huddle",
                at_ms: 1_700_000_100_000,
            },
        )
        .unwrap();
    store
        .insert_huddle_transcript_segment(
            &ws,
            &NewHuddleTranscriptSegment {
                channel: &c1,
                call_id: "R_NEW",
                thread_root_ts: Some(&Ts::from("1700000550.000100")),
                speaker_id: Some(&UserId::from("U2")),
                lang: Some("sv"),
                source: "parakeet-v3",
                text: "new huddle sync",
                at_ms: 1_700_000_700_000,
            },
        )
        .unwrap();
    let huddles = store
        .recent_huddle_sessions_since(&ws, 1_700_000_400, 10)
        .unwrap();
    assert_eq!(huddles.len(), 1);
    assert_eq!(huddles[0].call_id, "R_NEW");
    assert_eq!(huddles[0].preview, "new huddle sync");
}

struct MaintTempDir(std::path::PathBuf);

impl MaintTempDir {
    fn new(label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "slackless-store-maint-{label}-{}-{n}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for MaintTempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Serializes tests that assert exact global [`Store::message_revision`] values against the
/// bulk-writing maintenance tests below (the revision counter is process-global).
fn revision_guard() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn seed_messages(store: &mut Store, n: usize) {
    let _revision_guard = revision_guard();
    let msgs: Vec<Message> = (0..n)
        .map(|i| {
            msg(
                &format!("17000{i:05}.000100"),
                "U1",
                &format!("backup hygiene message {i} {}", "x".repeat(200)),
            )
        })
        .collect();
    store.upsert_messages(&ws(), &general(), &msgs).unwrap();
}

#[test]
fn integrity_check_quick_and_full_report_ok_on_healthy_store() {
    let mut store = Store::open_in_memory().unwrap();
    seed_messages(&mut store, 20);
    let quick = store.integrity_check().unwrap();
    assert!(quick.ok, "{quick:?}");
    assert_eq!(quick.mode, IntegrityMode::Quick);
    assert!(quick.problems.is_empty());
    assert_eq!(quick.summary(), "ok");
    let full = store.integrity_check_with(IntegrityMode::Full).unwrap();
    assert!(full.ok);
    assert_eq!(full.mode, IntegrityMode::Full);
}

#[test]
fn integrity_report_summary_formats_problems() {
    let report = IntegrityReport {
        ok: false,
        mode: IntegrityMode::Quick,
        problems: vec!["Tree 4 page 9: bad".into(), "row 3 missing".into()],
        elapsed_ms: 1,
    };
    assert_eq!(report.summary(), "Tree 4 page 9: bad (+1 more)");
    let single = IntegrityReport {
        problems: vec!["only one".into()],
        ..report.clone()
    };
    assert_eq!(single.summary(), "only one");
    let empty = IntegrityReport {
        problems: Vec::new(),
        ..report
    };
    assert_eq!(empty.summary(), "integrity check failed");
}

#[test]
fn integrity_check_flags_corrupted_pages() {
    let dir = MaintTempDir::new("corrupt");
    let path = dir.0.join("T1.sqlite");
    {
        let mut store = Store::open(&path).unwrap();
        seed_messages(&mut store, 400);
        store
            .conn
            .execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .unwrap();
    }
    let page_size = 4096usize;
    let mut bytes = std::fs::read(&path).unwrap();
    let pages = bytes.len() / page_size;
    assert!(
        pages > 8,
        "expected a multi-page database, got {pages} pages"
    );
    // Trash a run of interior data pages (never page 1, which holds the header + schema root).
    for page in (pages / 2)..(pages / 2 + 3) {
        let start = page * page_size;
        bytes[start..start + page_size].fill(0xA5);
    }
    std::fs::write(&path, &bytes).unwrap();
    let store = Store::open_read_only(&path).unwrap();
    match store.integrity_check() {
        Ok(report) => {
            assert!(!report.ok, "corruption must be reported: {report:?}");
            assert!(!report.problems.is_empty());
        }
        // SQLite may also surface SQLITE_CORRUPT directly from the pragma.
        Err(err) => assert!(err.to_string().to_lowercase().contains("malformed")),
    }
}

#[test]
fn file_info_reports_wal_and_db_bytes() {
    let mem = Store::open_in_memory().unwrap();
    let info = mem.file_info().unwrap();
    assert_eq!(info.path, None);
    assert_eq!(info.wal_bytes, 0);
    assert!(info.db_bytes > 0);

    let dir = MaintTempDir::new("fileinfo");
    let path = dir.0.join("T1.sqlite");
    let mut store = Store::open(&path).unwrap();
    seed_messages(&mut store, 50);
    let info = store.file_info().unwrap();
    assert_eq!(
        info.path.as_deref().map(|p| p.canonicalize().unwrap()),
        Some(path.canonicalize().unwrap())
    );
    assert!(info.db_bytes > 0);
    assert!(info.wal_bytes > 0, "WAL should hold uncheckpointed writes");
    assert!(info.freelist_bytes <= info.db_bytes);
}

#[test]
fn backup_to_writes_consistent_snapshot_and_overwrites_previous_backup() {
    let dir = MaintTempDir::new("backup");
    let path = dir.0.join("T1.sqlite");
    let mut store = Store::open(&path).unwrap();
    seed_messages(&mut store, 120);
    let dest = dir.0.join("backup.sqlite");

    let bytes = store.backup_to(&dest).unwrap();
    assert!(bytes > 0);
    assert_eq!(bytes, std::fs::metadata(&dest).unwrap().len());
    {
        let copy = Store::open_read_only(&dest).unwrap();
        assert_eq!(copy.message_count(&ws()).unwrap(), 120);
        assert!(copy.integrity_check().unwrap().ok);
    }

    // A later backup to the same destination atomically replaces it.
    seed_messages(&mut store, 130);
    store.backup_to(&dest).unwrap();
    let copy = Store::open_read_only(&dest).unwrap();
    assert_eq!(copy.message_count(&ws()).unwrap(), 130);
    let leftovers: Vec<_> = std::fs::read_dir(&dir.0)
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().contains(".partial-"))
        .collect();
    assert!(leftovers.is_empty(), "temp files must be cleaned up");
    // Source is untouched.
    assert_eq!(store.message_count(&ws()).unwrap(), 130);
}

#[test]
fn backup_to_works_from_read_only_and_in_memory_handles() {
    let dir = MaintTempDir::new("backup-ro");
    let path = dir.0.join("T1.sqlite");
    let mut writer = Store::open(&path).unwrap();
    seed_messages(&mut writer, 30);

    let reader = Store::open_read_only(&path).unwrap();
    let dest = dir.0.join("from-reader.sqlite");
    assert!(reader.backup_to(&dest).unwrap() > 0);
    assert_eq!(
        Store::open_read_only(&dest)
            .unwrap()
            .message_count(&ws())
            .unwrap(),
        30
    );

    let mut mem = Store::open_in_memory().unwrap();
    seed_messages(&mut mem, 5);
    let mem_dest = dir.0.join("from-memory.sqlite");
    assert!(mem.backup_to(&mem_dest).unwrap() > 0);
    assert_eq!(
        Store::open_read_only(&mem_dest)
            .unwrap()
            .message_count(&ws())
            .unwrap(),
        5
    );
}

#[test]
fn backup_to_rejects_live_database_sidecars_directories_and_missing_parents() {
    let dir = MaintTempDir::new("backup-reject");
    let path = dir.0.join("T1.sqlite");
    let mut store = Store::open(&path).unwrap();
    seed_messages(&mut store, 10);

    let wal = dir.0.join("T1.sqlite-wal");
    let shm = dir.0.join("T1.sqlite-shm");
    let dotted = dir.0.join(".").join("T1.sqlite");
    for bad in [&path, &wal, &shm, &dotted] {
        let err = store.backup_to(bad).unwrap_err();
        assert!(
            matches!(err, StoreError::InvalidBackupPath(_)),
            "{bad:?} -> {err}"
        );
    }
    assert!(matches!(
        store.backup_to(&dir.0).unwrap_err(),
        StoreError::InvalidBackupPath(_)
    ));
    assert!(matches!(
        store
            .backup_to(&dir.0.join("missing").join("x.sqlite"))
            .unwrap_err(),
        StoreError::InvalidBackupPath(_)
    ));
    assert!(matches!(
        store.backup_to(Path::new("")).unwrap_err(),
        StoreError::InvalidBackupPath(_)
    ));
    #[cfg(unix)]
    {
        let link = dir.0.join("alias.sqlite");
        std::fs::hard_link(&path, &link).unwrap();
        assert!(matches!(
            store.backup_to(&link).unwrap_err(),
            StoreError::InvalidBackupPath(_)
        ));
    }
    // Live database is intact after every rejected attempt.
    assert_eq!(store.message_count(&ws()).unwrap(), 10);
    assert!(store.integrity_check().unwrap().ok);
}

#[test]
fn multi_row_json_lists_skip_undecodable_rows_instead_of_failing_workspace() {
    let mut store = Store::open_in_memory().unwrap();
    let workspace = ws();

    store
        .upsert_conversation(
            &workspace,
            &Conversation {
                id: ChannelId::from("C0GOOD"),
                name: Some("good".into()),
                is_channel: true,
                ..Default::default()
            },
        )
        .unwrap();
    store
        .upsert_users(
            &workspace,
            &[User {
                id: UserId::from("U0GOOD"),
                name: "good".into(),
                ..Default::default()
            }],
        )
        .unwrap();
    store
        .upsert_team(
            &workspace,
            &Team {
                id: workspace.clone(),
                name: "Good Team".into(),
                domain: "good".into(),
                ..Default::default()
            },
        )
        .unwrap();
    store
        .replace_sections(
            &workspace,
            &[ChannelSection {
                id: "L0GOOD".into(),
                name: "Good Section".into(),
                kind: "custom".into(),
                emoji: String::new(),
                next_id: None,
                channel_ids: vec![ChannelId::from("C0GOOD")],
            }],
        )
        .unwrap();

    // Seed a second row in each table, then corrupt only its stored JSON blob.
    store
        .upsert_conversation(
            &workspace,
            &Conversation {
                id: ChannelId::from("C0BAD"),
                name: Some("bad".into()),
                is_channel: true,
                ..Default::default()
            },
        )
        .unwrap();
    store
        .upsert_users(
            &workspace,
            &[User {
                id: UserId::from("U0BAD"),
                name: "bad".into(),
                ..Default::default()
            }],
        )
        .unwrap();
    store
        .upsert_team(
            &workspace,
            &Team {
                id: TeamId::from("T0BAD"),
                name: "Bad Team".into(),
                domain: "bad".into(),
                ..Default::default()
            },
        )
        .unwrap();
    store
        .replace_sections(
            &workspace,
            &[
                ChannelSection {
                    id: "L0GOOD".into(),
                    name: "Good Section".into(),
                    kind: "custom".into(),
                    emoji: String::new(),
                    next_id: None,
                    channel_ids: vec![ChannelId::from("C0GOOD")],
                },
                ChannelSection {
                    id: "L0BAD".into(),
                    name: "Bad Section".into(),
                    kind: "custom".into(),
                    emoji: String::new(),
                    next_id: None,
                    channel_ids: vec![],
                },
            ],
        )
        .unwrap();

    store
        .conn
        .execute(
            "UPDATE conversation SET json = '{not-json' WHERE workspace_id = ?1 AND id = 'C0BAD'",
            params![workspace.as_str()],
        )
        .unwrap();
    store
        .conn
        .execute(
            r#"UPDATE "user" SET json = '{not-json' WHERE workspace_id = ?1 AND id = 'U0BAD'"#,
            params![workspace.as_str()],
        )
        .unwrap();
    store
        .conn
        .execute(
            "UPDATE team SET json = '{not-json' WHERE workspace_id = ?1 AND id = 'T0BAD'",
            params![workspace.as_str()],
        )
        .unwrap();
    store
        .conn
        .execute(
            "UPDATE channel_section SET json = '{not-json' WHERE workspace_id = ?1 AND id = 'L0BAD'",
            params![workspace.as_str()],
        )
        .unwrap();

    let convs = store.conversations(&workspace).unwrap();
    assert_eq!(convs.len(), 1);
    assert_eq!(convs[0].id.as_str(), "C0GOOD");

    let users = store.users(&workspace).unwrap();
    assert_eq!(users.len(), 1);
    assert_eq!(users[0].id.as_str(), "U0GOOD");

    let teams = store.teams(&workspace).unwrap();
    assert_eq!(teams.len(), 1);
    assert_eq!(teams[0].id, workspace);

    let sections = store.sections(&workspace).unwrap();
    assert_eq!(sections.len(), 1);
    assert_eq!(sections[0].id, "L0GOOD");
}

#[test]
fn open_for_reading_propagates_future_schema_and_sql_limit_never_wraps_negative() {
    assert_eq!(super::sql_limit(0), 0);
    assert_eq!(super::sql_limit(50), 50);
    assert_eq!(super::sql_limit(usize::MAX), i64::MAX);
    assert!(super::sql_limit(usize::MAX) > 0);

    let dir = MaintTempDir::new("future-schema-ro");
    let path = dir.0.join("T1.sqlite");
    {
        let store = Store::open(&path).unwrap();
        store
            .conn
            .execute_batch("PRAGMA user_version = 999;")
            .unwrap();
    }
    let err = Store::open_for_reading(&path)
        .err()
        .expect("expected FutureSchema error");
    assert!(
        matches!(err, StoreError::FutureSchema { found: 999, .. }),
        "open_for_reading must not fall back to read-write on FutureSchema: {err:?}"
    );
}

#[test]
fn corrupt_zlib_and_json_rows_skip_and_self_heal_across_reads_revisions_merge_and_deletion() {
    let mut store = Store::open_in_memory().unwrap();
    let ws = TeamId::from("T1");
    let ch = ChannelId::from("C1");

    // 1. merge_conversation self-heals a corrupt stored conversation row.
    let mk_conv = |id: &str, name: &str| Conversation {
        id: ChannelId::from(id),
        name: Some(name.into()),
        is_channel: true,
        ..Default::default()
    };
    store
        .upsert_conversation(&ws, &mk_conv("C1", "old"))
        .unwrap();
    store
        .conn
        .execute(
            "UPDATE conversation SET json = '{broken' WHERE workspace_id = ?1 AND id = 'C1'",
            params![ws.as_str()],
        )
        .unwrap();
    store
        .merge_conversation(&ws, &mk_conv("C1", "healed"))
        .unwrap();
    let healed = store.conversation(&ws, &ch).unwrap().unwrap();
    assert_eq!(healed.name.as_deref(), Some("healed"));

    // 2. Corrupt zlib blob in message_current is skipped by multi-row reads (channel_history &
    //    search_sorted), fails strict single-row Store::message, and self-heals on record_deletion.
    let good = msg("1700000001.000100", "U1", "good searchable message");
    let bad = msg("1700000002.000100", "U1", "bad blob searchable message");
    store.upsert_messages(&ws, &ch, &[good, bad]).unwrap();
    store
        .conn
        .execute(
            "UPDATE message_current SET json = ?1 WHERE workspace_id = ?2 AND channel_id = ?3 AND ts = '1700000002.000100'",
            params![vec![0xFFu8, 0x00, 0xAB, 0xCD], ws.as_str(), ch.as_str()],
        )
        .unwrap();

    let history = store.channel_history(&ws, &ch, None, 20).unwrap();
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].message.ts.as_str(), "1700000001.000100");

    let hits = store
        .search_sorted(
            &ws,
            &SearchQuery::parse("searchable"),
            SearchSort::Recent,
            20,
        )
        .unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].message.ts.as_str(), "1700000001.000100");

    assert!(
        store
            .message(&ws, &ch, &Ts::from("1700000002.000100"))
            .is_err(),
        "single-row Store::message stays strict on corrupt blob"
    );

    // 3. Corrupt revision row is skipped by revisions(), and record_deletion self-heals.
    store
        .record_deletion(
            &ws,
            &ch,
            &Ts::from("1700000002.000100"),
            Some(&Ts::from("1700000003.000100")),
            None,
        )
        .unwrap();
    let revs = store
        .revisions(&ws, &ch, &Ts::from("1700000002.000100"))
        .unwrap();
    assert_eq!(
        revs.len(),
        1,
        "corrupt prior revision skipped, tombstone kept"
    );
    assert!(revs[0].deleted);
}

#[test]
fn file_transcript_ids_in_channel_returns_only_matching_channel_files() {
    let mut store = Store::open_in_memory().unwrap();
    let ws = TeamId::from("T1");
    let c1 = ChannelId::from("C1");
    let c2 = ChannelId::from("C2");
    let mut m1 = msg("1700000010.000100", "U1", "clip in c1");
    m1.files.push(File {
        id: FileId::from("F1"),
        ..Default::default()
    });
    let mut m2 = msg("1700000011.000100", "U1", "clip in c2");
    m2.files.push(File {
        id: FileId::from("F2"),
        ..Default::default()
    });
    store.upsert_messages(&ws, &c1, &[m1]).unwrap();
    store.upsert_messages(&ws, &c2, &[m2]).unwrap();
    store
        .upsert_file_transcript(&ws, &FileId::from("F1"), "whisper", "hello one")
        .unwrap();
    store
        .upsert_file_transcript(&ws, &FileId::from("F2"), "whisper", "hello two")
        .unwrap();

    let in_c1 = store.file_transcript_ids_in_channel(&ws, &c1).unwrap();
    assert_eq!(in_c1.len(), 1);
    assert!(in_c1.contains(&FileId::from("F1")));
    assert!(!in_c1.contains(&FileId::from("F2")));
}

#[test]
fn vacuum_and_drop_ephemeral_tolerate_corrupt_json_and_delete_offline_is_workspace_scoped() {
    let mut store = Store::open_in_memory().unwrap();
    let ws1 = TeamId::from("T1");
    let ws2 = TeamId::from("T2");
    let ch = ChannelId::from("C1");

    let valid = msg("1700000010.000100", "U1", &"compressible text ".repeat(20));
    store.upsert_message(&ws1, &ch, &valid).unwrap();
    let corrupt = msg("1700000020.000100", "U1", "to be corrupted");
    store.upsert_message(&ws1, &ch, &corrupt).unwrap();
    // Corrupt one row's JSON column directly into malformed TEXT.
    store
        .conn
        .execute(
            "UPDATE message_current SET json = '{malformed json'
             WHERE workspace_id = ?1 AND channel_id = ?2 AND ts = '1700000020.000100'",
            params![ws1.as_str(), ch.as_str()],
        )
        .unwrap();

    // Neither drop_ephemeral nor vacuum may abort with SQLITE_ERROR on malformed JSON.
    assert_eq!(store.drop_ephemeral(&ws1).unwrap(), 0);
    store.vacuum().unwrap();
    assert_eq!(
        store
            .message(&ws1, &ch, &Ts::from("1700000010.000100"))
            .unwrap()
            .unwrap()
            .message
            .text,
        valid.text
    );

    // Offline deletion is strictly scoped to workspace_id.
    let id1 = store.enqueue_offline(&ws1, "{\"op\":\"ws1\"}").unwrap();
    let id2 = store.enqueue_offline(&ws2, "{\"op\":\"ws2\"}").unwrap();
    store.delete_offline(&ws1, id2).unwrap();
    assert_eq!(
        store.list_offline(&ws2).unwrap().len(),
        1,
        "ws1 must not be able to delete ws2's offline_queue row"
    );
    store.delete_offline(&ws1, id1).unwrap();
    assert!(store.list_offline(&ws1).unwrap().is_empty());
}

#[test]
fn history_reconciliation_ignores_malformed_ts_tombstones_thread_broadcast_and_search_matches_labeled_mentions()
 {
    let mut store = Store::open_in_memory().unwrap();
    let ws = TeamId::from("T1");
    let ch = ChannelId::from("C1");

    // Seed old message (t=100), root (t=200), thread_broadcast (t=210), and newer message (t=300).
    let old = msg("1700000100.000100", "U1", "ancient history");
    let root = msg("1700000200.000100", "U1", "ping <@U9|alice> about launch");
    let mut broadcast = msg("1700000210.000100", "U2", "broadcast reply");
    broadcast.thread_ts = Some(Ts::from("1700000200.000100"));
    broadcast.subtype = Some(MessageSubtype::ThreadBroadcast);
    let newer = msg("1700000300.000100", "U1", "latest message");
    store
        .upsert_messages(&ws, &ch, &[old, root.clone(), broadcast, newer.clone()])
        .unwrap();

    // Reconcile a page covering [200..300] that omits the deleted thread_broadcast (210) AND
    // contains a malformed empty-ts item: ancient history (100) must NOT be tombstoned, while
    // the deleted thread_broadcast (210) MUST be tombstoned.
    let malformed = msg("", "U1", "bad ts row");
    let tombstoned = store
        .upsert_history_page(&ws, &ch, &[root, newer, malformed], i64::MAX)
        .unwrap();
    assert_eq!(tombstoned, 1);

    let history = store.channel_history(&ws, &ch, None, 20).unwrap();
    let ancient = history
        .iter()
        .find(|m| m.message.ts.as_str() == "1700000100.000100")
        .expect("ancient message must stay present");
    assert!(
        !ancient.deleted,
        "malformed ts must not collapse span oldest=0 and tombstone older history"
    );
    let bcast = history
        .iter()
        .find(|m| m.message.ts.as_str() == "1700000210.000100")
        .expect("thread_broadcast row present");
    assert!(
        bcast.deleted,
        "omitted thread_broadcast inside page span must be tombstoned"
    );

    // Search `includes_user` must match `<@U9|alice>` as well as `<@U9>`.
    let hits = store
        .search(
            &ws,
            &SearchQuery {
                terms: vec!["launch".into()],
                filters: SearchFilters {
                    includes_user: Some("U9".into()),
                    ..Default::default()
                },
                ..Default::default()
            },
            10,
        )
        .unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].message.ts.as_str(), "1700000200.000100");
}

#[test]
fn open_for_reading_migrates_outdated_schema_and_never_creates_missing_file() {
    let dir = MaintTempDir::new("outdated-and-missing-ro");
    let missing = dir.0.join("does-not-exist.sqlite");
    assert!(Store::open_for_reading(&missing).is_err());
    assert!(
        !missing.exists(),
        "open_for_reading must never create a database file on a missing path"
    );

    let legacy = dir.0.join("legacy-v10.sqlite");
    {
        let conn = rusqlite::Connection::open(&legacy).unwrap();
        crate::schema::apply_up_to_for_test(&conn, 10);
    }
    let ro_err = Store::open_read_only(&legacy)
        .err()
        .expect("open_read_only must reject outdated V10 schema");
    assert!(
        matches!(ro_err, StoreError::OutdatedSchema { found: 10, .. }),
        "expected OutdatedSchema(10), got {ro_err:?}"
    );

    let store = Store::open_for_reading(&legacy).expect("open_for_reading migrates V10 -> current");
    let ws = TeamId::from("T1");
    // V13/V14 tables (`outbox`, `file_transcript`) must exist and be queryable after migration.
    assert!(store.list_outbox(&ws).unwrap().is_empty());
    assert!(
        store
            .search(&ws, &SearchQuery::parse("anything"), 10)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn store_open_and_upsert_messages_tolerate_concurrent_wal_writer() {
    let dir = MaintTempDir::new("wal-contention");
    let path = dir.0.join("shared.sqlite");
    let ws = TeamId::from("T1");
    let ch = ChannelId::from("C1");
    {
        let mut s = Store::open(&path).unwrap();
        s.upsert_message(&ws, &ch, &msg("1700000001.000100", "U1", "seed"))
            .unwrap();
    }

    // Hold an IMMEDIATE write lock on connection A for 80ms while thread B calls `Store::open`
    // (which runs `PRAGMA journal_mode = WAL`) and then `upsert_messages`.
    let mut conn_a = rusqlite::Connection::open(&path).unwrap();
    let tx = conn_a
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .unwrap();
    let path_b = path.clone();
    let ws_b = ws.clone();
    let ch_b = ch.clone();
    let worker = std::thread::spawn(move || {
        let mut store_b = Store::open(&path_b).expect("Store::open waits for busy_timeout");
        store_b
            .upsert_messages(
                &ws_b,
                &ch_b,
                &[msg("1700000002.000100", "U1", "from writer B")],
            )
            .expect("IMMEDIATE upsert_messages waits cleanly instead of SQLITE_BUSY_SNAPSHOT");
    });
    std::thread::sleep(std::time::Duration::from_millis(80));
    tx.commit().unwrap();
    worker.join().unwrap();

    let verify = Store::open_read_only(&path).unwrap();
    assert_eq!(verify.channel_history(&ws, &ch, None, 10).unwrap().len(), 2);
}

#[test]
fn merge_conversations_batch_preserves_richer_fields_and_heals_corrupt_rows() {
    let mut store = Store::open_in_memory().unwrap();
    let ws = TeamId::from("T1");
    let rev_before = store.local_message_revision();
    store.merge_conversations(&ws, &[]).unwrap();
    assert_eq!(store.local_message_revision(), rev_before);

    // Seed C1 with richer fields and C2 with corrupt JSON.
    let rich_c1 = Conversation {
        id: ChannelId::from("C1"),
        name: Some("general".into()),
        is_channel: true,
        last_read: Some(Ts::from("1700000500.000100")),
        num_members: Some(42),
        ..Default::default()
    };
    let c2 = Conversation {
        id: ChannelId::from("C2"),
        name: Some("corrupt".into()),
        is_channel: true,
        ..Default::default()
    };
    store.upsert_conversation(&ws, &rich_c1).unwrap();
    store.upsert_conversation(&ws, &c2).unwrap();
    store
        .conn
        .execute(
            "UPDATE conversation SET json = '{not-json' WHERE workspace_id = ?1 AND id = 'C2'",
            params![ws.as_str()],
        )
        .unwrap();

    let sparse_c1 = Conversation {
        id: ChannelId::from("C1"),
        name: Some("general-renamed".into()),
        is_channel: true,
        ..Default::default()
    };
    let healed_c2 = Conversation {
        id: ChannelId::from("C2"),
        name: Some("healed".into()),
        is_channel: true,
        ..Default::default()
    };
    let brand_new_c3 = Conversation {
        id: ChannelId::from("C3"),
        name: Some("brand-new".into()),
        is_channel: true,
        ..Default::default()
    };
    store
        .merge_conversations(&ws, &[sparse_c1, healed_c2, brand_new_c3])
        .unwrap();

    let got_c1 = store
        .conversation(&ws, &ChannelId::from("C1"))
        .unwrap()
        .unwrap();
    assert_eq!(got_c1.name.as_deref(), Some("general-renamed"));
    assert_eq!(
        got_c1.last_read,
        Some(Ts::from("1700000500.000100")),
        "richer stored last_read preserved"
    );
    assert_eq!(got_c1.num_members, Some(42));
    assert_eq!(
        store
            .conversation(&ws, &ChannelId::from("C2"))
            .unwrap()
            .unwrap()
            .name
            .as_deref(),
        Some("healed")
    );
    assert_eq!(
        store
            .conversation(&ws, &ChannelId::from("C3"))
            .unwrap()
            .unwrap()
            .name
            .as_deref(),
        Some("brand-new")
    );
}

#[test]
fn concurrent_store_open_migrates_fresh_and_outdated_databases_without_errors() {
    let dir = MaintTempDir::new("concurrent-migrate");

    // 1. Brand-new database opened concurrently by 8 threads.
    let fresh_path = dir.0.join("fresh.sqlite");
    std::thread::scope(|s| {
        for _ in 0..8 {
            let p = fresh_path.clone();
            s.spawn(move || {
                let store = Store::open(&p).expect("concurrent fresh Store::open");
                assert_eq!(
                    store.path().and_then(|s| s.file_name()),
                    Some(std::ffi::OsStr::new("fresh.sqlite"))
                );
            });
        }
    });

    // 2. Outdated V12 database upgraded concurrently by 8 threads.
    let v12_path = dir.0.join("v12.sqlite");
    {
        let conn = Connection::open(&v12_path).expect("raw open");
        crate::schema::apply_up_to_for_test(&conn, 12);
    }
    std::thread::scope(|s| {
        for _ in 0..8 {
            let p = v12_path.clone();
            s.spawn(move || {
                let _store = Store::open(&p).expect("concurrent V12->latest Store::open");
            });
        }
    });
}

#[test]
fn empty_refs_nul_search_unicode_users_and_user_metadata_edge_cases() {
    let mut store = Store::open_in_memory().expect("in-memory store");
    let ws = TeamId::from("T1");
    let ch = ChannelId::from("C1");
    let dm = ChannelId::from("D1");

    // User with empty display_name and empty top-level real_name (falling back to profile.real_name)
    // plus an external profile.team and Unicode name.
    let u1 = User {
        id: UserId::from("U1"),
        team_id: Some(TeamId::from("")),
        name: "asa".into(),
        real_name: Some(String::new()),
        profile: slackless_types::Profile {
            display_name: Some(String::new()),
            real_name: Some("Åsa Lindström".into()),
            team: Some(TeamId::from("TEXTERNAL")),
            ..Default::default()
        },
        ..Default::default()
    };
    store.upsert_users(&ws, &[u1]).expect("upsert_users");
    store
        .upsert_conversation(
            &ws,
            &Conversation {
                id: dm.clone(),
                is_im: true,
                user: Some(UserId::from("U1")),
                ..Default::default()
            },
        )
        .expect("upsert DM");
    store
        .upsert_message(&ws, &ch, &msg("1700000001.000100", "U1", "hello world"))
        .expect("upsert msg");

    // Empty handle/channel must never match users with display_name = "".
    assert_eq!(store.resolve_user(&ws, "").expect("resolve empty"), None);
    assert_eq!(
        store.resolve_channel(&ws, "").expect("resolve empty ch"),
        None
    );
    assert_eq!(store.resolve_channel(&ws, "@").expect("resolve @"), None);
    assert_eq!(store.resolve_channel(&ws, "#").expect("resolve #"), None);

    // Empty `from:@` stays free text rather than matching empty display_name.
    let hits = store
        .search(&ws, &SearchQuery::parse("from:@"), 10)
        .expect("from:@ search");
    assert!(hits.is_empty());

    // Embedded NUL in FTS5 search must not fail with `unterminated string`.
    let nul_hits = store
        .search(&ws, &SearchQuery::parse("hello\0world"), 10)
        .expect("nul search");
    assert!(nul_hits.is_empty());

    // Unicode case-insensitive search in list_users + empty real_name fallback.
    let found = store
        .list_users(&ws, Some("åsa"), false)
        .expect("unicode list_users");
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].real_name.as_deref(), Some("Åsa Lindström"));
    assert_eq!(
        store
            .user_display(&ws, &UserId::from("U1"))
            .expect("display"),
        Some("Åsa Lindström".to_owned())
    );

    // member_team_ids reads profile.team and ignores empty user.team_id.
    let teams = store
        .member_team_ids(&ws, &[UserId::from("U1")])
        .expect("member_team_ids");
    assert_eq!(teams, vec![TeamId::from("TEXTERNAL")]);

    // search_workspace_ranked returns BM25 rank for Relevant sort.
    let ranked = store
        .search_workspace_ranked(&ws, &SearchQuery::parse("hello"), SearchSort::Relevant, 10)
        .expect("search_workspace_ranked");
    assert_eq!(ranked.len(), 1);
    assert!(ranked[0].rank.is_some());
}

#[test]
fn corrupt_rows_duplicate_keys_outbox_target_and_ephemeral_revision_stats() {
    let mut store = Store::open_in_memory().expect("in-memory store");
    let ws = TeamId::from("T1");
    let ch = ChannelId::from("C1");

    // 1. Corrupt zlib BLOBs in message_current must be tolerated by upsert_history_page
    //    reconciliation, for_each_message_for_indexing, and upsert_file_transcript.
    let mut m_file = msg("1700000002.000100", "U1", "has file");
    m_file.files = vec![slackless_types::File {
        id: slackless_types::FileId::from("F1"),
        name: Some("clip.mp4".into()),
        ..Default::default()
    }];
    let m1 = msg("1700000001.000100", "U1", "first");
    let m3 = msg("1700000003.000100", "U1", "third");
    store
        .upsert_messages(&ws, &ch, &[m1.clone(), m_file, m3.clone()])
        .expect("upsert");
    store
        .conn
        .execute(
            "UPDATE message_current SET json = ?1 WHERE workspace_id = ?2 AND channel_id = ?3 AND ts = '1700000002.000100'",
            params![vec![0xFFu8, 0x00, 0xAB, 0xCD], ws.as_str(), ch.as_str()],
        )
        .expect("corrupt zlib blob");

    // History page covering 1..3 omitting 2 must not fail on corrupt row 2.
    store
        .upsert_history_page(&ws, &ch, &[m1, m3], 1_700_000_100)
        .expect("upsert_history_page tolerates corrupt zlib blob");

    // Indexing walk skips corrupt row without aborting.
    let mut visited = Vec::new();
    store
        .for_each_message_for_indexing(&ws, |_, m, _, _| visited.push(m.ts.as_str().to_owned()))
        .expect("for_each_message_for_indexing tolerates corrupt zlib");
    assert_eq!(visited, vec!["1700000001.000100", "1700000003.000100"]);

    // File transcript refresh skips corrupt linked message without failing.
    store
        .upsert_file_transcript(
            &ws,
            &slackless_types::FileId::from("F1"),
            "hello clip",
            "test-model",
        )
        .expect("upsert_file_transcript tolerates corrupt zlib");

    // 2. set_channel_memberships tolerates corrupt conversation.json.
    store
        .upsert_conversation(
            &ws,
            &Conversation {
                id: ChannelId::from("C_BAD"),
                name: Some("bad".into()),
                is_channel: true,
                is_member: true,
                ..Default::default()
            },
        )
        .expect("upsert C_BAD");
    store
        .conn
        .execute(
            "UPDATE conversation SET json = '{broken' WHERE workspace_id = ?1 AND id = 'C_BAD'",
            params![ws.as_str()],
        )
        .expect("corrupt conv json");
    let changed = store
        .set_channel_memberships(&ws, &[])
        .expect("set_channel_memberships tolerates corrupt json");
    assert!(changed.contains(&ChannelId::from("C_BAD")));

    // 3. replace_sections and replace_custom_emoji tolerate duplicate keys.
    let sec = |id: &str, name: &str| ChannelSection {
        id: id.into(),
        name: name.into(),
        kind: "custom".into(),
        emoji: String::new(),
        next_id: None,
        channel_ids: Vec::new(),
    };
    store
        .replace_sections(&ws, &[sec("L1", "First"), sec("L1", "Updated")])
        .expect("duplicate section ids");
    assert_eq!(store.sections(&ws).expect("sections")[0].name, "Updated");

    store
        .replace_custom_emoji(
            &ws,
            &[
                ("parrot".into(), "https://a.example/1.gif".into()),
                ("parrot".into(), "https://a.example/2.gif".into()),
            ],
        )
        .expect("duplicate emoji names");
    assert_eq!(
        store.custom_emoji(&ws).expect("emoji"),
        vec![("parrot".to_owned(), "https://a.example/2.gif".to_owned())]
    );

    // 4. stats().revisions remains accurate after drop_ephemeral removes a revised ephemeral row.
    let mut eph_store = Store::open_in_memory().expect("eph store");
    eph_store
        .upsert_message(&ws, &ch, &msg("1700000010.000100", "U1", "untouched"))
        .expect("untouched");
    let mut eph = msg("1700000011.000100", "U1", "ephemeral v1");
    eph.is_ephemeral = true;
    eph_store.upsert_message(&ws, &ch, &eph).expect("eph v1");
    eph.text = "ephemeral v2".into();
    eph.edited = Some(slackless_types::Edited {
        user: Some(UserId::from("U1")),
        ts: Ts::from("1700000012.000100"),
    });
    eph_store.upsert_message(&ws, &ch, &eph).expect("eph v2");
    assert_eq!(eph_store.drop_ephemeral(&ws).expect("drop_ephemeral"), 1);
    // 1 untouched row in message_current + 2 rows in message_revision = 3 total revisions.
    let stats = eph_store.stats(&ws).expect("stats");
    assert_eq!(stats.messages, 1);
    assert_eq!(stats.revisions, 3);

    // 5. has_active_outbox_for_target filters by kind, status, channel, and thread_ts.
    let item_msg = store
        .enqueue_outbox(
            &ws,
            &NewOutboxItem {
                channel_id: &ch,
                thread_ts: None,
                kind: OutboxKind::Message,
                payload_json: "{}",
                last_error: None,
            },
        )
        .expect("enqueue msg");
    let thread_ts = Ts::from("1700000001.000100");
    let item_reply = store
        .enqueue_outbox(
            &ws,
            &NewOutboxItem {
                channel_id: &ch,
                thread_ts: Some(&thread_ts),
                kind: OutboxKind::Reply,
                payload_json: "{}",
                last_error: None,
            },
        )
        .expect("enqueue reply");
    let c2 = ChannelId::from("C2");
    let _item_react = store
        .enqueue_outbox(
            &ws,
            &NewOutboxItem {
                channel_id: &c2,
                thread_ts: None,
                kind: OutboxKind::ReactionAdd,
                payload_json: "{}",
                last_error: None,
            },
        )
        .expect("enqueue react");

    assert!(
        store
            .has_active_outbox_for_target(&ws, &ch, None)
            .expect("top-level active")
    );
    assert!(
        store
            .has_active_outbox_for_target(&ws, &ch, Some(&Ts::from("")))
            .expect("empty thread_ts treated as top-level")
    );
    assert!(
        store
            .has_active_outbox_for_target(&ws, &ch, Some(&thread_ts))
            .expect("thread active")
    );
    assert!(
        !store
            .has_active_outbox_for_target(&ws, &c2, None)
            .expect("reaction must not block")
    );
    store
        .mark_outbox_failed(item_msg.id, "err")
        .expect("mark failed");
    assert!(
        !store
            .has_active_outbox_for_target(&ws, &ch, None)
            .expect("failed entry is not active")
    );
    store
        .mark_outbox_sending(item_reply.id)
        .expect("mark sending");
    assert!(
        store
            .has_active_outbox_for_target(&ws, &ch, Some(&thread_ts))
            .expect("sending entry is still active")
    );
}

#[test]
fn search_handles_punctuation_and_wildcard_edge_queries_without_fts_errors() {
    let mut store = Store::open_in_memory().unwrap();
    store
        .upsert_message(
            &ws(),
            &general(),
            &msg("1700000001.000100", "U1", "hello deploy world"),
        )
        .unwrap();

    for raw in [
        "*",
        "**",
        "***",
        "...*",
        "---*",
        "\"\"",
        "\"\"*",
        "\0",
        "\0*",
        "hello -**",
        "hello -...*",
        "-**",
        "-...*",
        "-\0*",
        "deploy*",
        "deploy**",
    ] {
        let q = SearchQuery::parse(raw);
        let res = store.search(&ws(), &q, 10);
        assert!(
            res.is_ok(),
            "query {raw:?} (fts={:?}, excl={:?}) failed: {res:?}",
            q.fts_match(),
            q.fts_excluded_match()
        );
    }
    assert_eq!(
        store
            .search(&ws(), &SearchQuery::parse("deploy*"), 10)
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn drop_ephemeral_and_vacuum_handle_extra_is_ephemeral_flag() {
    let mut store = Store::open_in_memory().expect("store");
    let mut eph = msg("1700000100.000100", "U1", &"ephemeral payload ".repeat(20));
    eph.is_ephemeral = false;
    eph.extra
        .insert("is_ephemeral".into(), serde_json::Value::Bool(true));
    store
        .upsert_message(&ws(), &general(), &eph)
        .expect("upsert");

    // Vacuum must not zlib-compress the ephemeral row away from `drop_ephemeral`.
    store.vacuum().expect("vacuum");
    assert_eq!(store.drop_ephemeral(&ws()).expect("drop"), 1);
    assert!(
        store
            .message(&ws(), &general(), &eph.ts)
            .expect("lookup")
            .is_none()
    );
}

#[test]
fn file_transcripts_and_huddle_transcripts_edge_cases() {
    let mut store = Store::open_in_memory().expect("store");
    assert!(store.path().is_none());

    // Empty file_id is ignored safely.
    assert_eq!(
        store
            .upsert_file_transcript_with_cues(&ws(), &FileId::from(""), "vtt", "ignored", &[])
            .expect("empty id"),
        0
    );
    // Empty text + empty cues is a no-op; empty text with cues falls back to cue plain text.
    assert_eq!(
        store
            .upsert_file_transcript_with_cues(&ws(), &FileId::from("F1"), "vtt", "   ", &[])
            .expect("empty text & cues"),
        0
    );
    let cues = vec![slackless_types::TranscriptCue {
        start_secs: 0.0,
        end_secs: 2.0,
        text: "Quarterly budget review".into(),
    }];
    store
        .upsert_file_transcript_with_cues(&ws(), &FileId::from("F1"), "vtt", "  ", &cues)
        .expect("cue fallback");
    let loaded = store
        .file_transcript(&ws(), &FileId::from("F1"))
        .expect("read")
        .expect("present");
    assert_eq!(loaded.text, "Quarterly budget review");
    assert_eq!(loaded.cues.len(), 1);

    // Updating with identical text and empty cues preserves stored cues; changing text clears cues.
    store
        .upsert_file_transcript_with_cues(
            &ws(),
            &FileId::from("F1"),
            "vtt",
            "Quarterly budget review",
            &[],
        )
        .expect("keep cues");
    assert_eq!(
        store
            .file_transcript(&ws(), &FileId::from("F1"))
            .unwrap()
            .unwrap()
            .cues
            .len(),
        1
    );
    store
        .upsert_file_transcript_with_cues(
            &ws(),
            &FileId::from("F1"),
            "vtt",
            "Updated transcript text",
            &[],
        )
        .expect("clear cues");
    assert!(
        store
            .file_transcript(&ws(), &FileId::from("F1"))
            .unwrap()
            .unwrap()
            .cues
            .is_empty()
    );

    // Wildcard-only positive term + exclusion must NOT match everything, and `-F1` excludes by file_id.
    assert!(
        store
            .search_file_transcripts(Some(&ws()), &SearchQuery::parse("* -noise"), 10)
            .expect("wildcard")
            .is_empty()
    );
    assert!(
        store
            .search_file_transcripts(Some(&ws()), &SearchQuery::parse("updated -F1"), 10)
            .expect("exclude file_id")
            .is_empty()
    );
    assert_eq!(
        store
            .search_file_transcripts(Some(&ws()), &SearchQuery::parse("F1"), 10)
            .expect("match file_id")
            .len(),
        1
    );

    // Huddle transcript lang LIKE escaping + channel-scoped session preview.
    let c1 = ChannelId::from("C1");
    let c2 = ChannelId::from("C2");
    store
        .insert_huddle_transcript_segment(
            &ws(),
            &NewHuddleTranscriptSegment {
                channel: &c1,
                call_id: "R_SHARED",
                thread_root_ts: None,
                speaker_id: Some(&UserId::from("U1")),
                lang: Some("en-US"),
                source: "local",
                text: "channel one opening",
                at_ms: 1_000,
            },
        )
        .expect("seg 1");
    store
        .insert_huddle_transcript_segment(
            &ws(),
            &NewHuddleTranscriptSegment {
                channel: &c2,
                call_id: "R_SHARED",
                thread_root_ts: None,
                speaker_id: Some(&UserId::from("U2")),
                lang: Some("sv-SE"),
                source: "local",
                text: "channel two opening",
                at_ms: 2_000,
            },
        )
        .expect("seg 2");

    // `%` and `_` in lang must be treated literally, not as SQL LIKE wildcards.
    assert!(
        store
            .search_huddle_transcripts(&ws(), "opening", None, Some("%"), 10)
            .expect("percent lang")
            .is_empty()
    );
    assert!(
        store
            .search_huddle_transcripts(&ws(), "opening", None, Some("__"), 10)
            .expect("underscore lang")
            .is_empty()
    );
    assert_eq!(
        store
            .search_huddle_transcripts(&ws(), "opening", None, Some("sv"), 10)
            .expect("sv lang")
            .len(),
        1
    );

    // Session preview for (R_SHARED, C2) must show C2's opening line, not C1's.
    let c2_sessions = store
        .list_huddle_transcript_sessions(&ws(), Some(&c2), 10)
        .expect("c2 sessions");
    assert_eq!(c2_sessions.len(), 1);
    assert_eq!(c2_sessions[0].preview, "channel two opening");
    let recent = store
        .recent_huddle_sessions_since(&ws(), 0, 10)
        .expect("recent");
    let c2_recent = recent.iter().find(|s| s.channel == c2).expect("c2 recent");
    assert_eq!(c2_recent.preview, "channel two opening");
}

#[test]
fn user_lookup_channel_message_count_and_digest_edge_cases() {
    let mut store = Store::open_in_memory().expect("store");
    let u1 = User {
        id: UserId::from("U1"),
        name: "alice".into(),
        ..Default::default()
    };
    store.upsert_user(&ws(), &u1).expect("user");
    assert_eq!(
        store
            .user(&ws(), &UserId::from("U1"))
            .unwrap()
            .unwrap()
            .name,
        "alice"
    );
    assert!(
        store
            .user(&ws(), &UserId::from("U_MISS"))
            .unwrap()
            .is_none()
    );
    assert!(
        store
            .user(&TeamId::from("T2"), &UserId::from("U1"))
            .unwrap()
            .is_none()
    );

    // Channel with empty name falls back to channel id rather than `"#"`.
    let blank_conv = Conversation {
        id: ChannelId::from("C_BLANK"),
        name: Some(String::new()),
        ..Default::default()
    };
    store.upsert_conversation(&ws(), &blank_conv).expect("conv");
    let mut bot_msg = msg("1700000200.000100", "", "webhook alert");
    bot_msg.user = None;
    store
        .upsert_message(&ws(), &blank_conv.id, &bot_msg)
        .expect("bot msg");
    assert_eq!(
        store.channel_message_count(&ws(), &blank_conv.id).unwrap(),
        1
    );
    assert_eq!(
        store
            .channel_message_count(&ws(), &ChannelId::from("C_EMPTY"))
            .unwrap(),
        0
    );

    assert!(store.digest_since(&ws(), 0, 0).unwrap().is_empty());
    let digest = store.digest_since(&ws(), 1_700_000_000, 10).unwrap();
    assert_eq!(digest.len(), 1);
    assert_eq!(digest[0].label, "C_BLANK");
    assert_eq!(digest[0].author_count, 0);
}

/// A DM's catch-up entry is labelled with the other person even when you wrote its latest
/// message, and the latest message's snippet is cut only past 120 characters.
#[test]
fn digest_labels_dms_by_peer_and_cuts_long_snippets() {
    let mut store = Store::open_in_memory().expect("store");
    for (id, name) in [("U1", "me"), ("U2", "bob")] {
        let user = User {
            id: UserId::from(id),
            name: name.into(),
            ..Default::default()
        };
        store.upsert_user(&ws(), &user).expect("user");
    }
    let dm = Conversation {
        id: ChannelId::from("D1"),
        is_im: true,
        user: Some(UserId::from("U2")),
        ..Default::default()
    };
    store.upsert_conversation(&ws(), &dm).expect("dm");
    let exact = "x".repeat(120);
    store
        .upsert_message(&ws(), &dm.id, &msg("1700000300.000100", "U1", &exact))
        .expect("msg");
    let digest = store.digest_since(&ws(), 1_700_000_000, 10).unwrap();
    assert_eq!(digest[0].label, "@bob");
    assert_eq!(digest[0].latest_text, exact);

    let long = "y".repeat(121);
    store
        .upsert_message(&ws(), &dm.id, &msg("1700000400.000100", "U1", &long))
        .expect("msg");
    let digest = store.digest_since(&ws(), 1_700_000_000, 10).unwrap();
    assert_eq!(digest[0].latest_text, format!("{}…", "y".repeat(119)));
}

/// The channel list sorts by name ignoring case, unnamed channels last.
#[test]
fn channels_list_by_name_ignoring_case_unnamed_last() {
    let mut store = Store::open_in_memory().expect("store");
    for (id, name) in [
        ("C1", Some("alpha")),
        ("C2", Some("Zeta")),
        ("C3", None),
        ("C4", Some("beta")),
    ] {
        let channel = Conversation {
            id: ChannelId::from(id),
            name: name.map(str::to_owned),
            is_channel: true,
            ..Default::default()
        };
        store.upsert_conversation(&ws(), &channel).expect("channel");
    }
    let ids: Vec<String> = (store.list_channels(&ws()).unwrap().into_iter())
        .map(|c| c.id.as_str().to_owned())
        .collect();
    assert_eq!(ids, ["C1", "C4", "C2", "C3"]);
}

/// Another connection (the CLI beside the app) cannot write between `update_local`'s read and
/// its write, so neither side's update is lost.
#[test]
fn update_local_holds_off_other_writers_until_it_commits() {
    let dir = MaintTempDir::new("update-local");
    let path = dir.0.join("local.sqlite");
    let mut app = Store::open(&path).unwrap();
    let mut cli = Store::open(&path).unwrap();
    cli.conn.busy_timeout(Duration::ZERO).unwrap();
    app.set_local(&ws(), "spans", "a").unwrap();

    app.update_local(&ws(), "spans", |stored| {
        assert!(
            cli.set_local(&ws(), "spans", "lost").is_err(),
            "a write slipped in mid-update"
        );
        Ok(format!("{}+app", stored.unwrap_or_default()))
    })
    .unwrap();
    cli.update_local(&ws(), "spans", |stored| {
        Ok(format!("{}+cli", stored.unwrap_or_default()))
    })
    .unwrap();
    assert_eq!(
        app.local(&ws(), "spans").unwrap().as_deref(),
        Some("a+app+cli")
    );
}

#[test]
fn store_open_wal_drop_and_has_message_invariants() {
    let dir = MaintTempDir::new("open-invariants");

    // 1. `enable_wal` fails promptly on a non-SQLite file instead of retrying until BUSY_TIMEOUT.
    let corrupt_path = dir.0.join("corrupt.sqlite");
    std::fs::write(&corrupt_path, b"not a sqlite database").unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let corrupt_clone = corrupt_path.clone();
    let handle = std::thread::spawn(move || {
        let conn = Connection::open_with_flags(
            &corrupt_clone,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .unwrap();
        let _ = tx.send(enable_wal(&conn).is_err());
    });
    let failed_fast = rx
        .recv_timeout(BUSY_TIMEOUT / 2)
        .expect("enable_wal must fail fast on non-busy SQLite errors");
    assert!(failed_fast);
    handle.join().unwrap();

    // 2. `Store::open` supports SQLite URI paths (`SQLITE_OPEN_URI`) and `Drop` runs `PRAGMA optimize`.
    let uri_db_path = dir.0.join("uri.sqlite");
    let uri = format!("file:{}?mode=rwc", uri_db_path.display());
    {
        let mut store = Store::open(&uri).expect("open via SQLite URI");
        assert!(uri_db_path.exists());
        let ts = Ts::from("1700000010.000100");
        assert!(!store.has_message(&ws(), &general(), &ts).unwrap());
        store
            .upsert_message(&ws(), &general(), &msg(ts.as_str(), "U1", "hello uri"))
            .unwrap();
        assert!(store.has_message(&ws(), &general(), &ts).unwrap());
        assert!(
            !store
                .has_message(&TeamId::from("T2"), &general(), &ts)
                .unwrap()
        );
        assert!(
            !store
                .has_message(&ws(), &ChannelId::from("C2"), &ts)
                .unwrap()
        );
        // Query through index so `PRAGMA optimize` records `sqlite_stat1` on Drop.
        assert_eq!(
            store
                .message(&ws(), &general(), &ts)
                .unwrap()
                .unwrap()
                .message
                .text,
            "hello uri"
        );
        // Tombstoned messages still count as present in `message_current`.
        store
            .record_deletion(&ws(), &general(), &ts, None, None)
            .unwrap();
        assert!(store.has_message(&ws(), &general(), &ts).unwrap());
    }
    let check_conn = Connection::open(&uri_db_path).unwrap();
    let has_stat1: i64 = check_conn
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE name = 'sqlite_stat1'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        has_stat1, 1,
        "writable Store::drop should run PRAGMA optimize"
    );
    drop(check_conn);

    // 3. `open_for_reading` refuses a 0-byte (user_version == 0) file without initializing it.
    let empty_path = dir.0.join("empty.sqlite");
    std::fs::File::create(&empty_path).unwrap();
    match Store::open_for_reading(&empty_path) {
        Err(StoreError::OutdatedSchema { found: 0, .. }) => {}
        Ok(_) => panic!("open_for_reading must refuse an uninitialized 0-byte file"),
        Err(other) => panic!("expected OutdatedSchema(found: 0), got {other:?}"),
    }
    assert_eq!(std::fs::metadata(&empty_path).unwrap().len(), 0);

    // 4. `open_for_reading` falls back to read-write when an existing database needs hot-journal
    //    rollback recovery (`SQLITE_READONLY_ROLLBACK` on `open_read_only`).
    let hot_src_path = dir.0.join("hot-src.sqlite");
    let recovered_path = dir.0.join("hot-recovered.sqlite");
    {
        let mut store = Store::open(&hot_src_path).unwrap();
        store
            .upsert_message(
                &ws(),
                &general(),
                &msg("1700000020.000100", "U1", "committed before crash"),
            )
            .unwrap();
        // Switch back to rollback journal mode with a 1-page cache so an open write tx spills
        // dirty pages and flushes a real non-zero rollback journal header (`0xd9...`) to disk.
        store
            .conn
            .execute_batch("PRAGMA journal_mode = DELETE; PRAGMA cache_size = 1;")
            .unwrap();
        let tx = store
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .unwrap();
        let pad = "x".repeat(1024);
        for i in 0..32 {
            tx.execute(
                "INSERT INTO local_state (workspace_id, key, value) VALUES ('T1', ?1, ?2)",
                params![format!("uncommitted_{i}"), pad],
            )
            .unwrap();
        }
        // Copy main DB + hot `-journal` while the transaction is uncommitted to simulate a crash.
        std::fs::copy(&hot_src_path, &recovered_path).unwrap();
        let src_journal = dir.0.join("hot-src.sqlite-journal");
        let dst_journal = dir.0.join("hot-recovered.sqlite-journal");
        assert!(src_journal.exists(), "expected hot rollback -journal file");
        std::fs::copy(&src_journal, &dst_journal).unwrap();
        tx.rollback().unwrap();
    }
    match Store::open_read_only(&recovered_path) {
        Err(StoreError::Sqlite(_)) => {}
        Ok(_) => panic!("read-only open should fail on a database with a hot rollback journal"),
        Err(other) => panic!("expected Sqlite error on hot-journal recovery, got {other:?}"),
    }
    let recovered = Store::open_for_reading(&recovered_path)
        .expect("open_for_reading should fall back to read-write for hot-journal recovery");
    assert!(
        recovered
            .has_message(&ws(), &general(), &Ts::from("1700000020.000100"))
            .unwrap()
    );
    assert_eq!(recovered.local(&ws(), "uncommitted_0").unwrap(), None);
}

#[test]
fn list_users_matches_each_identity_field_and_preserves_bot_flag() {
    let mut store = Store::open_in_memory().unwrap();
    let human = User {
        id: UserId::from("U_HUM"),
        name: "alice".into(),
        real_name: Some("Smith".into()),
        profile: Profile {
            display_name: Some("Wonderland".into()),
            ..Default::default()
        },
        is_bot: false,
        deleted: false,
        ..Default::default()
    };
    let bot = User {
        id: UserId::from("U_BOT"),
        name: "deploybot".into(),
        real_name: Some("Build Automation".into()),
        profile: Profile {
            display_name: Some("CI Runner".into()),
            ..Default::default()
        },
        is_bot: true,
        deleted: false,
        ..Default::default()
    };
    store.upsert_users(&ws(), &[human, bot]).unwrap();

    let all = store.list_users(&ws(), None, false).unwrap();
    assert_eq!(all.len(), 2);
    assert!(all.iter().any(|u| u.id.as_str() == "U_HUM" && !u.is_bot));
    assert!(all.iter().any(|u| u.id.as_str() == "U_BOT" && u.is_bot));

    for (query, expected_id) in [
        ("u_hum", "U_HUM"),
        ("alice", "U_HUM"),
        ("wonderland", "U_HUM"),
        ("smith", "U_HUM"),
        ("ci runner", "U_BOT"),
    ] {
        let got: Vec<String> = store
            .list_users(&ws(), Some(query), false)
            .unwrap()
            .into_iter()
            .map(|u| u.id.as_str().to_owned())
            .collect();
        assert_eq!(got, vec![expected_id], "query {query:?}");
    }
}

#[test]
fn maintenance_stats_integrity_vacuum_and_backup_dest_invariants() {
    // 1. `StoreStats::db_bytes` computes exact `page_count * page_size`.
    assert_eq!(StoreStats::default().db_bytes(), 0);
    assert_eq!(
        StoreStats {
            page_count: 10,
            page_size: 4096,
            ..Default::default()
        }
        .db_bytes(),
        40_960
    );

    let mut store = Store::open_in_memory().unwrap();
    // 2. `stats().revisions` counts untouched messages once plus each revision row for revised messages.
    store
        .upsert_message(
            &ws(),
            &general(),
            &msg("1700000100.000100", "U1", "untouched"),
        )
        .unwrap();
    store
        .upsert_message(&ws(), &general(), &msg("1700000200.000100", "U1", "v1"))
        .unwrap();
    let mut edited = msg("1700000200.000100", "U1", "v2");
    edited.edited = Some(Edited {
        user: Some(UserId::from("U1")),
        ts: Ts::from("1700000200.000200"),
    });
    store.upsert_message(&ws(), &general(), &edited).unwrap();
    let stats = store.stats(&ws()).unwrap();
    assert_eq!(stats.messages, 2);
    assert_eq!(stats.revisions, 3);
    assert_eq!(stats.db_bytes(), stats.page_count * stats.page_size);
    assert!(stats.db_bytes() >= 4096);

    // 3. `vacuum` compresses legacy uncompressed large text JSON rows into zlib blobs.
    let big_text = "compressible payload ".repeat(30);
    let legacy_ts = Ts::from("1700000300.000100");
    let legacy_json = serde_json::to_string(&msg(legacy_ts.as_str(), "U1", &big_text)).unwrap();
    store
        .conn
        .execute(
            "INSERT INTO message_current
             (workspace_id, channel_id, ts, ts_key, edit_ts, user_id, text, file_names, deleted,
              has_link, has_file, is_pinned, reply_count, json, updated_at)
             VALUES (?1, ?2, ?3, 1700000300000100, '', 'U1', ?4, '', 0, 0, 0, 0, NULL, ?5, 100)",
            params![
                ws().as_str(),
                general().as_str(),
                legacy_ts.as_str(),
                big_text,
                legacy_json
            ],
        )
        .unwrap();
    store.vacuum().unwrap();
    let json_type: String = store
        .conn
        .query_row(
            "SELECT typeof(json) FROM message_current WHERE workspace_id = ?1 AND ts = ?2",
            params![ws().as_str(), legacy_ts.as_str()],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(json_type, "blob");
    assert_eq!(
        store
            .message(&ws(), &general(), &legacy_ts)
            .unwrap()
            .unwrap()
            .message
            .text,
        big_text
    );

    // 4. `integrity_check_with` reports failure even when there is only a single error line.
    store
        .conn
        .execute_batch(
            "CREATE TABLE _chk_test (x INTEGER CHECK (x > 0));
             PRAGMA ignore_check_constraints = ON;
             INSERT INTO _chk_test VALUES (-1);
             PRAGMA ignore_check_constraints = OFF;",
        )
        .unwrap();
    let report = store.integrity_check_with(IntegrityMode::Full).unwrap();
    assert!(!report.ok, "single integrity error must mark ok = false");
    assert_eq!(report.problems.len(), 1);

    // 5. `validate_backup_dest` accepts a bare relative filename (parent falls back to `.`).
    let normalized = maintenance::validate_backup_dest(Path::new("backup.sqlite"), None)
        .expect("bare relative filename should resolve against cwd");
    assert!(normalized.ends_with("backup.sqlite"));
}

#[test]
fn memberships_scale_past_sql_bind_limit_and_bump_revision_only_on_change() {
    let mut store = Store::open_in_memory().unwrap();
    // Seed two channels: one that will join and one that will leave.
    let joined = Conversation {
        id: ChannelId::from("C00000"),
        name: Some("joined".into()),
        is_channel: true,
        is_member: false,
        ..Default::default()
    };
    let left = Conversation {
        id: ChannelId::from("C_LEAVE"),
        name: Some("left".into()),
        is_channel: true,
        is_member: true,
        ..Default::default()
    };
    store.upsert_conversations(&ws(), &[joined, left]).unwrap();

    // Exceed SQLite's default 32,766 SQL variable limit so `> SQL_IN_CHUNK` MUST take the temp-table
    // path instead of building a giant `IN (?, ...)` bind list.
    let many_ids: Vec<ChannelId> = (0..33_000)
        .map(|i| ChannelId::from(format!("C{i:05}")))
        .collect();
    let rev0 = store.local_message_revision();
    let flipped = store.set_channel_memberships(&ws(), &many_ids).unwrap();
    assert_eq!(flipped.len(), 2);
    assert!(flipped.contains(&ChannelId::from("C00000")));
    assert!(flipped.contains(&ChannelId::from("C_LEAVE")));
    let rev1 = store.local_message_revision();
    assert!(rev1 > rev0, "flipping memberships must bump revision");

    // Re-applying identical memberships flips nothing and must NOT bump revision.
    let noop = store.set_channel_memberships(&ws(), &many_ids).unwrap();
    assert!(noop.is_empty());
    assert_eq!(
        store.local_message_revision(),
        rev1,
        "no-op membership update must not bump revision"
    );
}

#[test]
fn messages_replies_page_same_second_freshness_deletion_ts_and_ephemeral_revision() {
    let mut store = Store::open_in_memory().unwrap();

    // 1. `upsert_replies_page` stores replies and does NOT tombstone unrelated channel messages
    //    whose timestamps fall between the thread root and latest reply.
    let mid_ts = Ts::from("1700000150.000100");
    store
        .upsert_message(&ws(), &general(), &msg(mid_ts.as_str(), "U1", "unrelated"))
        .unwrap();
    let root_ts = Ts::from("1700000100.000100");
    let mut reply = msg("1700000200.000100", "U2", "thread reply");
    reply.thread_ts = Some(root_ts.clone());
    store
        .upsert_replies_page(
            &ws(),
            &general(),
            &[msg(root_ts.as_str(), "U1", "thread root"), reply.clone()],
            1_700_000_300,
        )
        .unwrap();
    assert_eq!(
        store
            .message(&ws(), &general(), &reply.ts)
            .unwrap()
            .unwrap()
            .message
            .text,
        "thread reply"
    );
    assert!(
        !store
            .message(&ws(), &general(), &mid_ts)
            .unwrap()
            .unwrap()
            .deleted,
        "replies page must not tombstone unrelated channel messages"
    );

    // 2. `SameRevision::SkipIfUpdatedSince` preserves a row updated in the exact same second
    //    (`updated_at == fetched_at`) and replaces only when `updated_at < fetched_at`.
    let live_ts = Ts::from("1700000400.000100");
    store
        .upsert_message(&ws(), &general(), &msg(live_ts.as_str(), "U1", "live copy"))
        .unwrap();
    let pinned_sec = 1_700_000_500_i64;
    store
        .conn
        .execute(
            "UPDATE message_current SET updated_at = ?1 WHERE workspace_id = ?2 AND ts = ?3",
            params![pinned_sec, ws().as_str(), live_ts.as_str()],
        )
        .unwrap();
    store
        .upsert_history_page(
            &ws(),
            &general(),
            &[msg(live_ts.as_str(), "U1", "same-second stale")],
            pinned_sec,
        )
        .unwrap();
    assert_eq!(
        store
            .message(&ws(), &general(), &live_ts)
            .unwrap()
            .unwrap()
            .message
            .text,
        "live copy"
    );
    store
        .upsert_history_page(
            &ws(),
            &general(),
            &[msg(live_ts.as_str(), "U1", "strictly newer page")],
            pinned_sec + 1,
        )
        .unwrap();
    assert_eq!(
        store
            .message(&ws(), &general(), &live_ts)
            .unwrap()
            .unwrap()
            .message
            .text,
        "strictly newer page"
    );

    // 3. `drop_ephemeral` with 0 ephemeral rows must not bump revision.
    let rev_before = store.local_message_revision();
    assert_eq!(store.drop_ephemeral(&ws()).unwrap(), 0);
    assert_eq!(store.local_message_revision(), rev_before);

    // 4. `record_deletion` without `event_ts` mints a valid Slack unix timestamp via `now_ts`.
    store
        .record_deletion(&ws(), &general(), &live_ts, None, None)
        .unwrap();
    let revs = store.revisions(&ws(), &general(), &live_ts).unwrap();
    let tomb = revs.iter().find(|r| r.deleted).expect("tombstone revision");
    let tomb_key = messages::parse_ts_key(&Ts::from(tomb.edit_ts.as_str()))
        .expect("tombstone edit_ts must be a valid Slack timestamp");
    assert!(tomb_key >= 1_000_000_000_000_000, "got {tomb_key}");

    // 5. `parse_ts_key` right-pads fractional digits shorter than 6 places.
    for (raw, expected) in [
        ("1700000000", Some(1_700_000_000_000_000)),
        ("1700000000.5", Some(1_700_000_000_500_000)),
        ("1700000000.123", Some(1_700_000_000_123_000)),
        ("1700000000.000100", Some(1_700_000_000_000_100)),
    ] {
        assert_eq!(messages::parse_ts_key(&Ts::from(raw)), expected, "{raw}");
    }
}

#[test]
fn transcripts_and_inline_file_body_invariants() {
    // 1. `extract_inline_file_body` skips whitespace-only strings and deduplicates repeated text.
    let whitespace_file = File {
        id: FileId::from("F_WS"),
        preview: Some("   \t\n ".into()),
        ..Default::default()
    };
    assert_eq!(extract_inline_file_body(&whitespace_file), None);

    let mut dup_file = File {
        id: FileId::from("F_DUP"),
        preview: Some("repeated snippet".into()),
        ..Default::default()
    };
    dup_file.extra.insert(
        "plain_text".into(),
        serde_json::Value::String("repeated snippet".into()),
    );
    assert_eq!(
        extract_inline_file_body(&dup_file).as_deref(),
        Some("repeated snippet")
    );

    // 2. Huddle segments & sessions preserve non-empty `thread_root_ts` and normalize `""` to `None`.
    let mut store = Store::open_in_memory().unwrap();
    let root = Ts::from("1700000100.000100");
    store
        .insert_huddle_transcript_segment(
            &ws(),
            &NewHuddleTranscriptSegment {
                channel: &general(),
                call_id: "R_THREADED",
                thread_root_ts: Some(&root),
                speaker_id: Some(&UserId::from("U1")),
                lang: Some("en-US"),
                source: "local",
                text: "threaded huddle note",
                at_ms: 1_000,
            },
        )
        .unwrap();
    store
        .insert_huddle_transcript_segment(
            &ws(),
            &NewHuddleTranscriptSegment {
                channel: &general(),
                call_id: "R_BLANK_THREAD",
                thread_root_ts: Some(&Ts::from("")),
                speaker_id: None,
                lang: None,
                source: "local",
                text: "unthreaded huddle note",
                at_ms: 2_000,
            },
        )
        .unwrap();

    let threaded_segs = store
        .huddle_transcript_for_call(&ws(), "R_THREADED")
        .unwrap();
    assert_eq!(threaded_segs.len(), 1);
    assert_eq!(threaded_segs[0].thread_root_ts, Some(root.clone()));

    let blank_segs = store
        .huddle_transcript_for_call(&ws(), "R_BLANK_THREAD")
        .unwrap();
    assert_eq!(blank_segs.len(), 1);
    assert_eq!(blank_segs[0].thread_root_ts, None);

    let sessions = store
        .list_huddle_transcript_sessions(&ws(), Some(&general()), 10)
        .unwrap();
    let s_threaded = sessions
        .iter()
        .find(|s| s.call_id == "R_THREADED")
        .expect("threaded session");
    let s_blank = sessions
        .iter()
        .find(|s| s.call_id == "R_BLANK_THREAD")
        .expect("blank session");
    assert_eq!(s_threaded.thread_root_ts, Some(root));
    assert_eq!(s_blank.thread_root_ts, None);

    // 3. `delete_huddle_transcript` bumps revision only when rows are actually deleted.
    let rev0 = store.local_message_revision();
    assert_eq!(
        store.delete_huddle_transcript(&ws(), "R_MISSING").unwrap(),
        0
    );
    assert_eq!(store.local_message_revision(), rev0);
    assert_eq!(
        store.delete_huddle_transcript(&ws(), "R_THREADED").unwrap(),
        1
    );
    assert!(store.local_message_revision() > rev0);
}

#[test]
fn contiguous_history_floor_invariants_and_persistence() {
    let mk = |sec: i64, text: &str| Message {
        ts: Ts::from(format!("{sec}.000100")),
        user: Some(UserId::from("U1")),
        text: text.to_owned(),
        ..Default::default()
    };
    let base = 1_700_000_000_i64;
    let t = |i: i64| Ts::from(format!("{}.000100", base + i * 10));

    enum IslandKind {
        OldThreadRoot,
        StrayTombstone,
        OfflineGap,
    }
    let cases = [
        (
            "old thread root far back",
            IslandKind::OldThreadRoot,
            "C_ROOT",
        ),
        (
            "stray tombstone below tail",
            IslandKind::StrayTombstone,
            "C_TOMB",
        ),
        (
            "offline gap between tail pages",
            IslandKind::OfflineGap,
            "C_GAP",
        ),
    ];
    let mut store = Store::open_in_memory().unwrap();
    for (label, kind, ch_name) in cases {
        let ch = ChannelId::from(ch_name);
        match kind {
            IslandKind::OldThreadRoot => {
                let mut root = mk(base + 10 * 10, "ancient-root");
                root.reply_count = Some(1);
                let mut reply = mk(base + 11 * 10, "ancient-reply");
                reply.thread_ts = Some(root.ts.clone());
                store
                    .upsert_replies_page(&ws(), &ch, &[root.clone(), reply], base + 200)
                    .unwrap();
                // Island alone does not establish a contiguous history floor.
                assert_eq!(
                    store.history_floor(&ws(), &ch).unwrap(),
                    None,
                    "{label}: replies page alone must not set history_floor"
                );
                // Write tail page 100..110.
                let tail: Vec<Message> = (100..110_i64)
                    .map(|i| mk(base + i * 10, &format!("tail-{i}")))
                    .collect();
                store
                    .upsert_history_page(&ws(), &ch, &tail, base + 2_000)
                    .unwrap();
                // Thread root remains readable for threads/search/archive...
                assert_eq!(
                    store.thread_replies(&ws(), &ch, &root.ts).unwrap().len(),
                    2,
                    "{label}: thread root + reply remain readable via thread_replies"
                );
                assert!(
                    !store
                        .search(&ws(), &SearchQuery::parse("ancient-root"), 10)
                        .unwrap()
                        .is_empty(),
                    "{label}: thread root remains searchable"
                );
            }
            IslandKind::StrayTombstone => {
                store
                    .record_deletion(&ws(), &ch, &t(20), Some(&t(21)), None)
                    .unwrap();
                assert_eq!(
                    store.history_floor(&ws(), &ch).unwrap(),
                    None,
                    "{label}: stray tombstone alone must not set history_floor"
                );
                let tail: Vec<Message> = (100..110_i64)
                    .map(|i| mk(base + i * 10, &format!("tail-{i}")))
                    .collect();
                store
                    .upsert_history_page(&ws(), &ch, &tail, base + 2_000)
                    .unwrap();
                // Even a tombstone written AFTER the tail cannot lower F.
                store
                    .record_deletion(&ws(), &ch, &t(5), Some(&t(22)), None)
                    .unwrap();
            }
            IslandKind::OfflineGap => {
                let old_page: Vec<Message> = (10..20_i64)
                    .map(|i| mk(base + i * 10, &format!("old-{i}")))
                    .collect();
                store
                    .upsert_history_page(&ws(), &ch, &old_page, base + 500)
                    .unwrap();
                assert_eq!(store.history_floor(&ws(), &ch).unwrap(), Some(t(10)));
                // Newer tail page 100..110 does not reach old tail 19 -> offline gap raises F.
                let new_tail: Vec<Message> = (100..110_i64)
                    .map(|i| mk(base + i * 10, &format!("tail-{i}")))
                    .collect();
                store
                    .upsert_history_page(&ws(), &ch, &new_tail, base + 2_000)
                    .unwrap();
            }
        }

        // Common invariants for every case: F == t(100), live contiguous reads stop at F.
        assert_eq!(
            store.history_floor(&ws(), &ch).unwrap(),
            Some(t(100)),
            "{label}: history_floor must be t(100)"
        );
        let initial = store
            .contiguous_channel_history(&ws(), &ch, None, 200)
            .unwrap();
        let initial_tss: Vec<Ts> = initial.iter().map(|r| r.message.ts.clone()).collect();
        let expected_tail: Vec<Ts> = (100..110_i64).map(&t).collect();
        assert_eq!(
            initial_tss, expected_tail,
            "{label}: initial contiguous history must exclude rows below F"
        );
        assert!(
            store
                .contiguous_channel_history(&ws(), &ch, Some(&t(100)), 50)
                .unwrap()
                .is_empty(),
            "{label}: paging older than F must stop cleanly at F without crossing the hole"
        );
        assert_eq!(
            store
                .contiguous_channel_history_after(&ws(), &ch, &t(0), 50)
                .unwrap()
                .first()
                .map(|r| r.message.ts.clone()),
            Some(t(100)),
            "{label}: contiguous_channel_history_after must start at F, never an island"
        );
        // Contiguous older page anchored at F=t(100) lowers F to t(80).
        let older_page: Vec<Message> = (80..100_i64)
            .map(|i| mk(base + i * 10, &format!("p-{i}")))
            .collect();
        store
            .upsert_contiguous_history_page(&ws(), &ch, &older_page, base + 2_100, Some(&t(100)))
            .unwrap();
        assert_eq!(
            store.history_floor(&ws(), &ch).unwrap(),
            Some(t(80)),
            "{label}: contiguous page anchored at F must lower F"
        );
        // Disjoint backfill span strictly below F is ignored; adjacent span lowers F.
        store
            .extend_history_floor_with_span(&ws(), &ch, &t(30), &t(40))
            .unwrap();
        assert_eq!(
            store.history_floor(&ws(), &ch).unwrap(),
            Some(t(80)),
            "{label}: disjoint backfill span below F must not move F"
        );
        store
            .extend_history_floor_with_span(&ws(), &ch, &t(60), &t(80))
            .unwrap();
        assert_eq!(
            store.history_floor(&ws(), &ch).unwrap(),
            Some(t(60)),
            "{label}: adjacent backfill span reaching F lowers F to span start"
        );
    }

    // Persistence across store reopen on disk.
    let dir =
        std::env::temp_dir().join(format!("slackless-store-floor-test-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join("floor.sqlite");
    let _ = std::fs::remove_file(&path);
    let ch = ChannelId::from("C_PERSIST");
    {
        let mut s = Store::open(&path).unwrap();
        let root = mk(base + 10 * 10, "old-root");
        s.upsert_replies_page(&ws(), &ch, &[root], base + 100)
            .unwrap();
        let tail: Vec<Message> = (100..105_i64)
            .map(|i| mk(base + i * 10, &format!("tail-{i}")))
            .collect();
        s.upsert_history_page(&ws(), &ch, &tail, base + 2_000)
            .unwrap();
        assert_eq!(s.history_floor(&ws(), &ch).unwrap(), Some(t(100)));
    }
    {
        let s = Store::open(&path).unwrap();
        assert_eq!(
            s.history_floor(&ws(), &ch).unwrap(),
            Some(t(100)),
            "F must persist across store reopen"
        );
        assert!(
            s.contiguous_channel_history(&ws(), &ch, Some(&t(100)), 50)
                .unwrap()
                .is_empty(),
            "reopened store must still stop at F and exclude the older island"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn history_floor_anchor_guard_prev_run_merge_and_unverified_tail_rules() {
    let base = 1_700_000_000_i64;
    let mk = |i: i64, text: &str| Message {
        ts: Ts::from(format!("{}.000100", base + i * 10)),
        user: Some(UserId::from("U1")),
        text: text.into(),
        ..Default::default()
    };
    let t = |i: i64| Ts::from(format!("{}.000100", base + i * 10));

    let mut store = Store::open_in_memory().unwrap();

    // S3: anchor > cur_tail && page_min > cur_tail must NOT merge across the unproven gap.
    let ch_s3 = ChannelId::from("C_S3");
    let run1: Vec<Message> = (10..20_i64).map(|i| mk(i, &format!("r1-{i}"))).collect();
    store
        .upsert_history_page(&ws(), &ch_s3, &run1, base + 500)
        .unwrap();
    assert_eq!(store.history_floor(&ws(), &ch_s3).unwrap(), Some(t(10)));
    assert_eq!(store.history_tail(&ws(), &ch_s3).unwrap(), Some(t(19)));

    // Anchor at t(60) > cur_tail t(19), page is [40..50] with page_min t(40) > t(19):
    // must NOT keep F=t(10); must raise F to t(40) via gap rule.
    let gapped: Vec<Message> = (40..50_i64).map(|i| mk(i, &format!("g-{i}"))).collect();
    store
        .upsert_contiguous_history_page(&ws(), &ch_s3, &gapped, base + 900, Some(&t(60)))
        .unwrap();
    assert_eq!(
        store.history_floor(&ws(), &ch_s3).unwrap(),
        Some(t(40)),
        "S3: anchor > tail with page_min > tail must not claim contiguity over the gap"
    );
    assert_eq!(store.history_tail(&ws(), &ch_s3).unwrap(), Some(t(49)));

    // By contrast, anchor > cur_tail (t(70) > t(49)) WITH page_min <= cur_tail (t(48) <= t(49))
    // proves the span [48..70) and merges cleanly.
    let bridging: Vec<Message> = (48..55_i64).map(|i| mk(i, &format!("b-{i}"))).collect();
    store
        .upsert_contiguous_history_page(&ws(), &ch_s3, &bridging, base + 1_000, Some(&t(70)))
        .unwrap();
    assert_eq!(store.history_floor(&ws(), &ch_s3).unwrap(), Some(t(40)));
    assert_eq!(store.history_tail(&ws(), &ch_s3).unwrap(), Some(t(54)));

    // S4: gap remembers [old_F, old_tail]; live appends keep it; paging back to old_tail drops F
    // straight to old_F in one step.
    let ch_s4 = ChannelId::from("C_S4");
    let old_run: Vec<Message> = (10..20_i64).map(|i| mk(i, &format!("old-{i}"))).collect();
    store
        .upsert_history_page(&ws(), &ch_s4, &old_run, base + 500)
        .unwrap();
    let new_run: Vec<Message> = (100..110_i64).map(|i| mk(i, &format!("new-{i}"))).collect();
    store
        .upsert_history_page(&ws(), &ch_s4, &new_run, base + 2_000)
        .unwrap();
    assert_eq!(store.history_floor(&ws(), &ch_s4).unwrap(), Some(t(100)));
    // A live message advances tail without losing the remembered older run.
    store
        .upsert_message(&ws(), &ch_s4, &mk(110, "live-110"))
        .unwrap();
    assert_eq!(store.history_tail(&ws(), &ch_s4).unwrap(), Some(t(110)));
    // Intermediate page [50..100) lowers F to t(50) while still remembering [10..19].
    let mid_page: Vec<Message> = (50..100_i64).map(|i| mk(i, &format!("mid-{i}"))).collect();
    store
        .upsert_contiguous_history_page(&ws(), &ch_s4, &mid_page, base + 2_100, Some(&t(100)))
        .unwrap();
    assert_eq!(store.history_floor(&ws(), &ch_s4).unwrap(), Some(t(50)));
    // One page reaching old_tail t(19) drops F directly to old_F t(10).
    let bridge_page: Vec<Message> = (19..50_i64).map(|i| mk(i, &format!("br-{i}"))).collect();
    store
        .upsert_contiguous_history_page(&ws(), &ch_s4, &bridge_page, base + 2_200, Some(&t(50)))
        .unwrap();
    assert_eq!(
        store.history_floor(&ws(), &ch_s4).unwrap(),
        Some(t(10)),
        "S4: reaching old_tail by a contiguous page must drop F to old_F at once"
    );
    let contiguous_tss: Vec<Ts> = store
        .contiguous_channel_history(&ws(), &ch_s4, None, 200)
        .unwrap()
        .into_iter()
        .map(|r| r.message.ts)
        .collect();
    let expected_tss: Vec<Ts> = (10..=110_i64).map(&t).collect();
    assert_eq!(contiguous_tss, expected_tss);

    // S2 (store): unverified tail prevents live upsert_messages from advancing tail_ts so the
    // first history page after reconnect applies the gap rule cleanly.
    let ch_s2 = ChannelId::from("C_S2");
    let pre: Vec<Message> = (10..20_i64).map(|i| mk(i, &format!("pre-{i}"))).collect();
    store
        .upsert_history_page(&ws(), &ch_s2, &pre, base + 500)
        .unwrap();
    store.mark_history_tails_unverified(&ws()).unwrap();
    store
        .upsert_message(&ws(), &ch_s2, &mk(50, "live-after-reconnect"))
        .unwrap();
    assert_eq!(
        store.history_tail(&ws(), &ch_s2).unwrap(),
        Some(t(19)),
        "S2: live message while tail unverified must not advance tail_ts"
    );
    let post_page: Vec<Message> = (45..=50_i64).map(|i| mk(i, &format!("post-{i}"))).collect();
    store
        .upsert_history_page(&ws(), &ch_s2, &post_page, base + 3_000)
        .unwrap();
    assert_eq!(
        store.history_floor(&ws(), &ch_s2).unwrap(),
        Some(t(45)),
        "S2: gapped prefetch page must raise F to page_min instead of counting as overlap"
    );
    assert_eq!(store.history_tail(&ws(), &ch_s2).unwrap(), Some(t(50)));
    // Now verified: subsequent live message advances tail_ts again.
    store
        .upsert_message(&ws(), &ch_s2, &mk(51, "live-verified"))
        .unwrap();
    assert_eq!(store.history_tail(&ws(), &ch_s2).unwrap(), Some(t(51)));
}

#[test]
fn older_overlapping_page_does_not_verify_unverified_tail() {
    let base = 1_700_000_000_i64;
    let t = |i: i64| Ts::from(format!("{}.000100", base + i * 10));
    let mk = |i: i64, text: &str| Message {
        ts: t(i),
        user: Some(UserId::from("U1")),
        text: text.into(),
        ..Default::default()
    };

    let mut store = Store::open_in_memory().unwrap();
    let ch = ChannelId::from("C_OLDER_OVERLAP");
    let seed: Vec<Message> = (10..=20_i64).map(|i| mk(i, &format!("seed-{i}"))).collect();
    store
        .upsert_history_page(&ws(), &ch, &seed, base + 500)
        .unwrap();
    store.mark_history_tails_unverified(&ws()).unwrap();

    // Overlapping older page [5..=12] ends strictly before cur.tail (20): even with
    // `may_verify_tail = true`, it must lower floor to 5 while keeping `tail_verified = false`.
    let older: Vec<Message> = (5..=12_i64).map(|i| mk(i, &format!("older-{i}"))).collect();
    store
        .upsert_history_page_with_verification(&ws(), &ch, &older, base + 600, true)
        .unwrap();
    let state = store
        .history_floor_state(&ws(), &ch)
        .unwrap()
        .expect("floor state");
    assert_eq!(state.floor, t(5));
    assert_eq!(state.tail, t(20));
    assert!(
        !state.tail_verified,
        "older overlapping page ending before cur.tail must not verify tail"
    );

    // Because tail is still unverified, a live message T26 must NOT advance tail across the gap.
    store
        .upsert_message(&ws(), &ch, &mk(26, "live-26"))
        .unwrap();
    let after_live = store
        .history_floor_state(&ws(), &ch)
        .unwrap()
        .expect("floor state after live");
    assert_eq!(after_live.tail, t(20));
    assert!(!after_live.tail_verified);

    // Once a real tail page reaches >= cur.tail (20) with `may_verify_tail = true`, tail verifies.
    let tail_page: Vec<Message> = (18..=20_i64).map(|i| mk(i, &format!("tail-{i}"))).collect();
    store
        .upsert_history_page_with_verification(&ws(), &ch, &tail_page, base + 700, true)
        .unwrap();
    let verified = store
        .history_floor_state(&ws(), &ch)
        .unwrap()
        .expect("verified state");
    assert_eq!(verified.floor, t(5));
    assert_eq!(verified.tail, t(20));
    assert!(verified.tail_verified);

    // Now live T27 advances tail normally.
    store
        .upsert_message(&ws(), &ch, &mk(27, "live-27"))
        .unwrap();
    assert_eq!(store.history_tail(&ws(), &ch).unwrap(), Some(t(27)));
}

#[test]
fn upsert_message_on_empty_channel_does_not_create_verified_tail() {
    let base = 1_700_000_000_i64;
    let t = |i: i64| Ts::from(format!("{}.000100", base + i * 10));
    let mk = |i: i64, text: &str| Message {
        ts: t(i),
        user: Some(UserId::from("U1")),
        text: text.into(),
        ..Default::default()
    };

    let mut store = Store::open_in_memory().unwrap();
    let ch = ChannelId::from("C_SINGLE_LIVE");

    store
        .upsert_message(&ws(), &ch, &mk(50, "single-preview"))
        .unwrap();
    let state = store.history_floor_state(&ws(), &ch).unwrap();
    assert!(
        state.as_ref().is_none_or(|st| !st.tail_verified),
        "single upsert_message on empty channel must not create tail_verified = true; got {state:?}"
    );

    // A second live observation must not advance the unverified tail across an unproven gap.
    store
        .upsert_message(&ws(), &ch, &mk(55, "live-after-preview"))
        .unwrap();
    let state_after = store.history_floor_state(&ws(), &ch).unwrap();
    assert!(
        state_after.as_ref().is_none_or(|st| !st.tail_verified),
        "live messages must remain unverified until a contiguous history page lands"
    );
    assert_ne!(
        store.history_tail(&ws(), &ch).unwrap(),
        Some(t(55)),
        "unverified tail must not advance on live message"
    );

    // Once a real history page covers [40..=55], the floor lowers to 40 and tail verifies.
    let page: Vec<Message> = (40..=55_i64).map(|i| mk(i, &format!("p-{i}"))).collect();
    store
        .upsert_history_page(&ws(), &ch, &page, base + 1_000)
        .unwrap();
    let verified = store
        .history_floor_state(&ws(), &ch)
        .unwrap()
        .expect("verified state");
    assert_eq!(verified.floor, t(40));
    assert_eq!(verified.tail, t(55));
    assert!(verified.tail_verified);
}
