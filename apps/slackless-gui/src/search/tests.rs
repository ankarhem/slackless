use std::sync::{Arc, Mutex};

use gpui_kit::gpui::{self, TestAppContext};
use slackless_core::SharedStore;
use slackless_core::api::{
    RemoteFilePage, RemoteMessageHit, RemoteMessagePage, SearchSort as ApiSearchSort,
};
use slackless_core::store::{SearchFilters, Store};
use slackless_core::types::{
    ChannelId, Conversation, File, Message, Team, TeamId, TopicPurpose, Ts, UserId,
};

use super::SearchView;
use super::query::transcript_match_excerpt;
use super::state::SearchTab;

#[gpui::test]
fn search_view_local_fts_exclusions_remote_query_pagination_and_channel_dedup(
    cx: &mut TestAppContext,
) {
    let team_id = TeamId::from("T0SEARCH");
    let ch_eng = Conversation {
        id: ChannelId::from("C0ENG"),
        name: Some("engineering".into()),
        is_channel: true,
        topic: Some(TopicPurpose {
            value: "Release deployments".into(),
            ..Default::default()
        }),
        ..Default::default()
    };
    let ch_noise = Conversation {
        id: ChannelId::from("C0NOISE"),
        name: Some("alerts-bot".into()),
        is_channel: true,
        ..Default::default()
    };
    let ch_dir_only = Conversation {
        id: ChannelId::from("C0OPS"),
        name: Some("ops-deployments".into()),
        is_channel: true,
        ..Default::default()
    };
    let dm = Conversation {
        id: ChannelId::from("D0ALICE"),
        is_im: true,
        user: Some(UserId::from("U0ALICE")),
        ..Default::default()
    };

    let mut store = Store::open_in_memory().expect("in-memory store");
    for conv in [&ch_eng, &ch_noise, &dm] {
        store.upsert_conversation(&team_id, conv).unwrap();
    }
    store
        .upsert_message(
            &team_id,
            &ch_eng.id,
            &Message {
                ts: Ts::from("1700000001.000100"),
                user: Some(UserId::from("U0ALICE")),
                text: "canary deployment looks healthy".into(),
                ..Default::default()
            },
        )
        .unwrap();
    store
        .upsert_message(
            &team_id,
            &ch_noise.id,
            &Message {
                ts: Ts::from("1700000002.000100"),
                user: Some(UserId::from("U0BOT")),
                text: "canary alert fired".into(),
                ..Default::default()
            },
        )
        .unwrap();
    store
        .insert_huddle_transcript_segment(
            &team_id,
            &slackless_core::store::NewHuddleTranscriptSegment {
                channel: &ch_eng.id,
                call_id: "R0HUDDLE1",
                thread_root_ts: None,
                speaker_id: Some(&UserId::from("U0ALICE")),
                lang: Some("sv"),
                source: "parakeet-v3",
                text: "Vi tar ett snabbt möte om nya releasen efter lunch.",
                at_ms: 1_700_000_100_000,
            },
        )
        .unwrap();
    let archive: SharedStore = Arc::new(Mutex::new(store));

    let mut fx = crate::fixtures::load();
    fx.sample = false;
    let team = Team {
        id: team_id,
        name: "Acme".into(),
        ..Default::default()
    };
    fx.teams = vec![team.clone()];
    fx.set_rail_workspaces(vec![team]);
    fx.channels = vec![ch_eng.clone(), ch_noise.clone()];
    fx.directory = vec![ch_eng, ch_dir_only, dm.clone()];
    fx.dms = vec![dm];

    let view = cx.update(|cx| SearchView::new(Arc::new(fx), Some(archive), cx));

    // 1. Local search + excluded_channels applied only when `in_channels` is empty.
    view.update(cx, |v, cx| {
        v.set_excluded_channels("#alerts-bot,  ");
        v.run("canary".into(), cx);
    });
    cx.run_until_parked();
    view.read_with(cx, |v, _| {
        assert_eq!(v.local_results.len(), 1);
        assert_eq!(v.local_results[0].channel, ChannelId::from("C0ENG"));
    });

    // Explicit `in_channels` overrides default excluded_channels.
    view.update(cx, |v, cx| {
        let filters = SearchFilters {
            in_channels: vec!["alerts-bot".into()],
            ..Default::default()
        };
        v.run_with_filters("canary".into(), filters, cx);
    });
    cx.run_until_parked();
    view.update(cx, |v, cx| {
        assert_eq!(v.local_results.len(), 1);
        assert_eq!(v.local_results[0].channel, ChannelId::from("C0NOISE"));

        // 2. remote_query_string formatting with IDs vs names, with:, and is:thread.
        let rich_filters = SearchFilters {
            in_channels: vec!["C0ENG".into(), "general".into()],
            from_users: vec!["U0ALICE".into(), "bob".into()],
            includes_user: Some("U0BOB".into()),
            threads_only: true,
            ..Default::default()
        };
        v.run_with_filters("deploy".into(), rich_filters, cx);
        assert_eq!(
            v.remote_query_string(),
            "deploy in:<#C0ENG> in:#general from:<@U0ALICE> from:@bob with:<@U0BOB> is:thread"
        );

        // 3. set_remote_messages: stale query/sort rejected; page 1 replaces; page 2 appends; Err sets error.
        // Slack's results open on "Most relevant"; the pages below are asked for newest first.
        assert!(matches!(
            v.sort,
            slackless_core::store::SearchSort::Relevant
        ));
        v.sort = slackless_core::store::SearchSort::Recent;
        v.set_excluded_channels("");
        v.run("deploy".into(), cx);
        let make_hit = |ts: &str| RemoteMessageHit {
            channel: ChannelId::from("C0ENG"),
            channel_name: Some("engineering".into()),
            message: Message {
                ts: Ts::from(ts),
                user: Some(UserId::from("U0ALICE")),
                text: "deploy ok".into(),
                ..Default::default()
            },
        };
        // Stale query ignored
        v.set_remote_messages(
            "other-query",
            ApiSearchSort::Timestamp,
            1,
            Ok(RemoteMessagePage {
                total: 1,
                page: 1,
                page_count: 1,
                hits: vec![make_hit("1.000001")],
            }),
            cx,
        );
        assert!(v.remote_messages.is_empty());

        // Stale sort ignored
        v.set_remote_messages(
            "deploy",
            ApiSearchSort::Score,
            1,
            Ok(RemoteMessagePage {
                total: 1,
                page: 1,
                page_count: 1,
                hits: vec![make_hit("1.000001")],
            }),
            cx,
        );
        assert!(v.remote_messages.is_empty());

        // Page 1 accepted, page 2 appended
        v.set_remote_messages(
            "deploy",
            ApiSearchSort::Timestamp,
            1,
            Ok(RemoteMessagePage {
                total: 2,
                page: 1,
                page_count: 2,
                hits: vec![make_hit("1.000001")],
            }),
            cx,
        );
        assert_eq!(v.remote_messages.len(), 1);
        assert_eq!(v.remote_messages_total, 2);

        v.set_remote_messages(
            "deploy",
            ApiSearchSort::Timestamp,
            2,
            Ok(RemoteMessagePage {
                total: 2,
                page: 2,
                page_count: 2,
                hits: vec![make_hit("1.000002")],
            }),
            cx,
        );
        assert_eq!(v.remote_messages.len(), 2);
        assert_eq!(v.remote_messages_page, 2);

        // set_remote_files: stale rejected, page 1 + page 2 append, Err sets error.
        let make_file = |id: &str| File {
            id: slackless_core::types::FileId::from(id),
            name: Some(format!("{id}.pdf")),
            ..Default::default()
        };
        v.set_remote_files(
            "stale",
            ApiSearchSort::Timestamp,
            1,
            Ok(RemoteFilePage {
                total: 1,
                page: 1,
                page_count: 1,
                files: vec![make_file("F0")],
            }),
            cx,
        );
        assert!(v.remote_files.is_empty());

        v.set_remote_files(
            "deploy",
            ApiSearchSort::Timestamp,
            1,
            Ok(RemoteFilePage {
                total: 2,
                page: 1,
                page_count: 2,
                files: vec![make_file("F1")],
            }),
            cx,
        );
        v.set_remote_files(
            "deploy",
            ApiSearchSort::Timestamp,
            2,
            Ok(RemoteFilePage {
                total: 2,
                page: 2,
                page_count: 2,
                files: vec![make_file("F2")],
            }),
            cx,
        );
        assert_eq!(v.remote_files.len(), 2);

        v.set_remote_files(
            "deploy",
            ApiSearchSort::Timestamp,
            3,
            Err("rate limited".into()),
            cx,
        );
        assert_eq!(v.remote_files_error.as_deref(), Some("rate limited"));

        // 4. matching_channels deduplicates C0ENG across channels+directory, matches topic, excludes DMs.
        let matched_ids: Vec<&str> = v
            .matching_channels()
            .into_iter()
            .map(|c| c.id.as_str())
            .collect();
        assert_eq!(matched_ids, vec!["C0ENG", "C0OPS"]);

        // 5. Huddle transcripts tab searches local SQLite FTS5 with Swedish åäö diacritic folding.
        v.set_tab(SearchTab::Transcripts, cx);
        v.run("mote".into(), cx);
    });
    cx.run_until_parked();
    view.read_with(cx, |v, _| {
        assert_eq!(v.transcript_results.len(), 1);
        assert_eq!(v.transcript_results[0].segment.call_id, "R0HUDDLE1");
        assert_eq!(v.transcript_results[0].segment.lang.as_deref(), Some("sv"));
    });
}

#[gpui::test]
fn search_view_all_workspaces_scope_merges_hits_and_snippets_across_stores(
    cx: &mut TestAppContext,
) {
    use super::state::{SearchScope, SearchWorkspaceSource};
    use slackless_core::search::SearchHitKind;
    use slackless_core::types::{FileId, FileMode};

    let ws_a = TeamId::from("T_A");
    let ws_b = TeamId::from("T_B");

    let mut store_a = Store::open_in_memory().expect("store_a");
    store_a
        .upsert_team(
            &ws_a,
            &Team {
                id: ws_a.clone(),
                name: "Alpha".into(),
                ..Default::default()
            },
        )
        .unwrap();
    store_a
        .upsert_conversation(
            &ws_a,
            &Conversation {
                id: ChannelId::from("C_A1"),
                name: Some("ops".into()),
                is_channel: true,
                ..Default::default()
            },
        )
        .unwrap();
    store_a
        .upsert_message(
            &ws_a,
            &ChannelId::from("C_A1"),
            &Message {
                ts: Ts::from("1700000100.000000"),
                text: "Deploying hyperion cluster".into(),
                ..Default::default()
            },
        )
        .unwrap();

    let mut store_b = Store::open_in_memory().expect("store_b");
    store_b
        .upsert_team(
            &ws_b,
            &Team {
                id: ws_b.clone(),
                name: "Beta".into(),
                ..Default::default()
            },
        )
        .unwrap();
    store_b
        .upsert_conversation(
            &ws_b,
            &Conversation {
                id: ChannelId::from("C_B1"),
                name: Some("platform".into()),
                is_channel: true,
                ..Default::default()
            },
        )
        .unwrap();
    store_b
        .upsert_message(
            &ws_b,
            &ChannelId::from("C_B1"),
            &Message {
                ts: Ts::from("1700000200.000000"),
                text: "Attached config".into(),
                files: vec![File {
                    id: FileId::from("F_SNIP"),
                    name: Some("hyperion.toml".into()),
                    mode: Some(FileMode::Snippet),
                    preview: Some("cluster = \"hyperion\"".into()),
                    ..Default::default()
                }],
                ..Default::default()
            },
        )
        .unwrap();

    let shared_a: SharedStore = Arc::new(Mutex::new(store_a));
    let shared_b: SharedStore = Arc::new(Mutex::new(store_b));

    let mut fx = crate::fixtures::load();
    fx.sample = true;
    let teams = vec![
        Team {
            id: ws_a.clone(),
            name: "Alpha".into(),
            ..Default::default()
        },
        Team {
            id: ws_b.clone(),
            name: "Beta".into(),
            ..Default::default()
        },
    ];
    fx.teams = teams.clone();
    fx.set_rail_workspaces(teams);

    let view = cx.update(|cx| SearchView::new(Arc::new(fx), Some(shared_a.clone()), cx));
    view.update(cx, |v, cx| {
        v.set_workspace_sources(
            vec![
                SearchWorkspaceSource {
                    team_id: ws_a.clone(),
                    name: "Alpha".into(),
                    store: shared_a.clone(),
                },
                SearchWorkspaceSource {
                    team_id: ws_b.clone(),
                    name: "Beta".into(),
                    store: shared_b.clone(),
                },
            ],
            cx,
        );
        v.run("hyperion".into(), cx);
    });
    cx.run_until_parked();
    // CurrentWorkspace scope returns only Alpha's hit.
    view.read_with(cx, |v, _| {
        assert_eq!(v.local_results.len(), 1);
        assert_eq!(v.local_results[0].workspace, ws_a);
    });

    // Switching to AllWorkspaces merges Beta's snippet + Alpha's message, newest first.
    view.update(cx, |v, cx| v.set_scope(SearchScope::AllWorkspaces, cx));
    cx.run_until_parked();
    view.read_with(cx, |v, _| {
        assert_eq!(v.local_results.len(), 2);
        assert_eq!(v.local_results[0].workspace, ws_b);
        assert_eq!(v.local_results[0].workspace_name.as_deref(), Some("Beta"));
        assert_eq!(v.local_results[0].kind, SearchHitKind::Snippet);
        assert_eq!(v.local_results[1].workspace, ws_a);
        assert_eq!(v.local_results[1].kind, SearchHitKind::Message);
    });
}

#[test]
fn transcript_match_excerpt_handles_case_word_boundaries_modifiers_and_non_matches() {
    // Short transcript matching case-insensitively returns full trimmed text without ellipses.
    let short = "We shipped the Checkout rollout yesterday afternoon.";
    assert_eq!(
        transcript_match_excerpt(short, "CHECKOUT").as_deref(),
        Some(short)
    );

    // Search modifiers are stripped before matching free-text terms.
    assert_eq!(
        transcript_match_excerpt(short, "in:#general from:@alice rollout").as_deref(),
        Some(short)
    );

    // No match or empty/modifier-only query returns None.
    assert_eq!(transcript_match_excerpt(short, "kubernetes"), None);
    assert_eq!(transcript_match_excerpt(short, ""), None);
    assert_eq!(
        transcript_match_excerpt(short, "in:#general has:file"),
        None
    );

    // Long transcript windows cleanly around the first matching term on word boundaries.
    let long = "Welcome everyone to the weekly engineering sync. First we reviewed Q4 latency numbers across all payment adapters and confirmed p99 stayed below forty milliseconds. Next we discussed the upcoming canary deployment schedule for Stockholm and Oslo regions before wrapping up with action items for Friday.";
    let excerpt = transcript_match_excerpt(long, "canary").expect("must match canary");
    assert!(
        excerpt.starts_with('\u{2026}'),
        "expected leading ellipsis: {excerpt}"
    );
    assert!(
        excerpt.ends_with('\u{2026}'),
        "expected trailing ellipsis: {excerpt}"
    );
    assert!(excerpt.contains("canary deployment"));
    assert!(
        excerpt.chars().count() <= 130,
        "expected ~120-char window, got {} chars: {excerpt}",
        excerpt.chars().count()
    );
    // Word-boundary snap: shouldn't cut "upcoming" or "canary" mid-word.
    let inner = excerpt.trim_matches('\u{2026}');
    assert!(!inner.starts_with(' '), "trimmed inner start: {excerpt}");
    assert!(!inner.ends_with(' '), "trimmed inner end: {excerpt}");

    // Non-ASCII / Swedish text does not panic on Unicode char boundaries.
    let sv = "Hej alla, vi kör en snabb genomgång av ÅÄÖ-releasen för betalflödet imorgon bitti innan kunderna vaknar och testar hela flödet i produktion tillsammans.";
    let sv_excerpt = transcript_match_excerpt(sv, "betalflödet").expect("must match swedish term");
    assert!(sv_excerpt.contains("betalflödet"));
}

#[gpui::test]
fn search_view_keyword_hybrid_semantic_modes_and_missing_model_prompt(cx: &mut TestAppContext) {
    use slackless_core::embeddings::{Embedder, HashProjectionEmbedder};
    use slackless_core::semantic_index::index_store_documents;
    use slackless_core::store::{SearchMode, SemanticIndex};

    let ws = TeamId::from("T_SEM");
    let ch = Conversation {
        id: ChannelId::from("C_INFRA"),
        name: Some("infra".into()),
        is_channel: true,
        ..Default::default()
    };
    let mut store = Store::open_in_memory().expect("store");
    store
        .upsert_team(
            &ws,
            &Team {
                id: ws.clone(),
                name: "SemanticCorp".into(),
                ..Default::default()
            },
        )
        .unwrap();
    store.upsert_conversation(&ws, &ch).unwrap();
    store
        .upsert_messages(
            &ws,
            &ch.id,
            &[
                Message {
                    ts: Ts::from("1700001000.000000"),
                    user: Some(UserId::from("U1")),
                    text: "Kubernetes cluster autoscaling deployment pipeline".into(),
                    ..Default::default()
                },
                Message {
                    ts: Ts::from("1700001005.000000"),
                    user: Some(UserId::from("U1")),
                    text: "Lunch salad bar menu today".into(),
                    ..Default::default()
                },
            ],
        )
        .unwrap();

    let embedder: Arc<dyn Embedder> = Arc::new(HashProjectionEmbedder::new(128));
    let mut sem_idx = SemanticIndex::open_in_memory().unwrap();
    index_store_documents(&store, &mut sem_idx, embedder.as_ref(), Some(&ws), |_| {}).unwrap();
    let shared_idx = Arc::new(Mutex::new(sem_idx));
    let archive: SharedStore = Arc::new(Mutex::new(store));

    let mut fx = crate::fixtures::load();
    fx.sample = true;
    let team = Team {
        id: ws,
        name: "SemanticCorp".into(),
        ..Default::default()
    };
    fx.teams = vec![team.clone()];
    fx.set_rail_workspaces(vec![team]);
    fx.channels = vec![ch];

    let view = cx.update(|cx| SearchView::new(Arc::new(fx), Some(archive), cx));

    // Default mode is Keyword; switching to Semantic sets sort to Relevant and finds semantic matches.
    view.update(cx, |v, cx| {
        assert_eq!(v.mode(), SearchMode::Keyword);
        v.set_semantic_backend_for_test(Arc::clone(&embedder), Arc::clone(&shared_idx));
        v.set_mode(SearchMode::Semantic, cx);
        assert_eq!(v.sort, slackless_core::store::SearchSort::Relevant);
        v.run("kubernetes autoscaler deploying".into(), cx);
    });
    cx.run_until_parked();
    view.read_with(cx, |v, _| {
        assert_eq!(v.mode(), SearchMode::Semantic);
        assert!(!v.semantic_model_missing_for_test());
        assert!(
            !v.local_hits_for_test().is_empty(),
            "expected semantic hit for morphologically related query"
        );
        assert!(
            v.local_hits_for_test()[0]
                .message
                .text
                .contains("Kubernetes")
        );
        assert!(v.local_hits_for_test()[0].semantic_score.is_some());
    });

    // Explicit `Most recent` toggle is honored in Semantic mode (not silently overridden).
    view.update(cx, |v, cx| {
        v.set_sort(slackless_core::store::SearchSort::Recent, cx);
        assert_eq!(v.sort, slackless_core::store::SearchSort::Recent);
    });
    cx.run_until_parked();
    view.read_with(cx, |v, _| {
        assert_eq!(v.sort, slackless_core::store::SearchSort::Recent);
        assert!(!v.local_hits_for_test().is_empty());
    });

    // Hybrid mode blends FTS5 + semantic via RRF.
    view.update(cx, |v, cx| {
        v.set_mode(SearchMode::Hybrid, cx);
        v.run("kubernetes deployment".into(), cx);
    });
    cx.run_until_parked();
    view.read_with(cx, |v, _| {
        assert_eq!(v.mode(), SearchMode::Hybrid);
        assert_eq!(v.local_hits_for_test().len(), 1);
        assert!(
            v.local_hits_for_test()[0]
                .message
                .text
                .contains("Kubernetes")
        );
    });

    // Switching back to Keyword keeps standard FTS5 behavior cleanly.
    view.update(cx, |v, cx| {
        v.set_mode(SearchMode::Keyword, cx);
        v.run("salad".into(), cx);
    });
    cx.run_until_parked();
    view.read_with(cx, |v, _| {
        assert_eq!(v.mode(), SearchMode::Keyword);
        assert_eq!(v.local_hits_for_test().len(), 1);
        assert!(v.local_hits_for_test()[0].message.text.contains("salad"));
    });
}

#[test]
fn semantic_indexing_reads_archive_files_without_holding_the_shared_store() {
    use slackless_core::embeddings::{Embedder, HashProjectionEmbedder};
    use slackless_core::store::SemanticIndex;

    use super::query::index_semantic_workspaces;

    /// Records, for every document it embeds, whether the live archive's shared read handle
    /// (the one the UI thread locks for channel history) was free.
    struct LockProbe {
        inner: HashProjectionEmbedder,
        shared: SharedStore,
        free: Mutex<Vec<bool>>,
    }

    impl Embedder for LockProbe {
        fn dims(&self) -> usize {
            self.inner.dims()
        }

        fn model_id(&self) -> &str {
            self.inner.model_id()
        }

        fn embed_document(&self, text: &str) -> Result<Vec<f32>, String> {
            let free = self.shared.try_lock().is_ok();
            self.free.lock().unwrap().push(free);
            self.inner.embed_document(text)
        }
    }

    let message = |ts: &str, text: &str| Message {
        ts: Ts::from(ts),
        text: text.into(),
        ..Default::default()
    };
    let dir = std::env::temp_dir().join(format!(
        "slackless-semantic-index-lock-test-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    // A live workspace: the core's writer, plus the shared read-only handle the UI reads from.
    let live = TeamId::from("T_LIVE");
    let path = dir.join("T_LIVE.sqlite");
    let mut writer = Store::open(&path).unwrap();
    writer
        .upsert_messages(
            &live,
            &ChannelId::from("C1"),
            &[message("1700000001.000000", "Kubernetes rollout plan")],
        )
        .unwrap();
    let shared: SharedStore = Arc::new(Mutex::new(Store::open_read_only(&path).unwrap()));
    // A sample workspace has no archive file, so only its shared handle can be indexed.
    let sample = TeamId::from("T_SAMPLE");
    let mut sample_store = Store::open_in_memory().unwrap();
    sample_store
        .upsert_messages(
            &sample,
            &ChannelId::from("C2"),
            &[message("1700000002.000000", "Lunch menu")],
        )
        .unwrap();
    let sample_store: SharedStore = Arc::new(Mutex::new(sample_store));

    let probe = LockProbe {
        inner: HashProjectionEmbedder::new(64),
        shared: shared.clone(),
        free: Mutex::new(Vec::new()),
    };
    let mut index = SemanticIndex::open_in_memory().unwrap();
    let indexed = index_semantic_workspaces(
        &[(live.clone(), shared), (sample.clone(), sample_store)],
        &[(live.clone(), path)],
        &mut index,
        &probe,
    );
    let LockProbe { free, shared, .. } = probe;
    drop((shared, writer));
    let _ = std::fs::remove_dir_all(&dir);

    assert_eq!(indexed, Ok((2, 0)));
    assert_eq!(index.workspace_ids().unwrap(), vec![live, sample]);
    assert_eq!(
        free.into_inner().unwrap(),
        [true, true],
        "indexing must leave the shared store free while it embeds"
    );
}

#[gpui::test]
fn search_view_tracks_local_loading_and_rejects_duplicate_remote_pages(cx: &mut TestAppContext) {
    use super::state::{SearchScope, SearchWorkspaceSource};

    let ws_a = TeamId::from("T_RACE_A");
    let mut store_a = Store::open_in_memory().expect("store_a");
    store_a
        .upsert_conversation(
            &ws_a,
            &Conversation {
                id: ChannelId::from("C_R1"),
                name: Some("general".into()),
                is_channel: true,
                ..Default::default()
            },
        )
        .unwrap();
    store_a
        .upsert_message(
            &ws_a,
            &ChannelId::from("C_R1"),
            &Message {
                ts: Ts::from("1700001000.000000"),
                text: "canary deployment complete".into(),
                ..Default::default()
            },
        )
        .unwrap();
    let shared_a: SharedStore = Arc::new(Mutex::new(store_a));

    let mut fx = crate::fixtures::load();
    fx.sample = true;
    let team = Team {
        id: ws_a.clone(),
        name: "RaceWS".into(),
        ..Default::default()
    };
    fx.teams = vec![team.clone()];
    fx.set_rail_workspaces(vec![team]);

    // Archive is None, but AllWorkspaces has workspace_sources -> must still query!
    let view = cx.update(|cx| SearchView::new(Arc::new(fx), None, cx));
    view.update(cx, |v, cx| {
        v.set_workspace_sources_quiet(vec![SearchWorkspaceSource {
            team_id: ws_a.clone(),
            name: "RaceWS".into(),
            store: shared_a.clone(),
        }]);
        v.set_scope(SearchScope::AllWorkspaces, cx);
        v.sort = slackless_core::store::SearchSort::Recent;
        v.run("canary".into(), cx);
        assert!(
            v.is_local_loading_for_test(),
            "local_loading must be true while async FTS5 search is in flight"
        );
    });
    cx.run_until_parked();
    view.read_with(cx, |v, _| {
        assert!(!v.is_local_loading_for_test());
        assert_eq!(v.local_hits_for_test().len(), 1);
    });

    // Duplicate or out-of-order remote pages (> 1) must not append duplicate hits.
    view.update(cx, |v, cx| {
        let hit = |ts: &str| RemoteMessageHit {
            channel: ChannelId::from("C_R1"),
            channel_name: Some("general".into()),
            message: Message {
                ts: Ts::from(ts),
                text: format!("hit {ts}"),
                ..Default::default()
            },
        };
        v.set_remote_messages(
            "canary",
            ApiSearchSort::Timestamp,
            1,
            Ok(RemoteMessagePage {
                total: 2,
                page: 1,
                page_count: 2,
                hits: vec![hit("1.0")],
            }),
            cx,
        );
        assert_eq!(v.remote_messages_len_for_test(), 1);
        // Out-of-order page 3 before page 2 is ignored.
        v.set_remote_messages(
            "canary",
            ApiSearchSort::Timestamp,
            3,
            Ok(RemoteMessagePage {
                total: 3,
                page: 3,
                page_count: 3,
                hits: vec![hit("3.0")],
            }),
            cx,
        );
        assert_eq!(v.remote_messages_len_for_test(), 1);
        // Page 2 appends normally.
        v.set_remote_messages(
            "canary",
            ApiSearchSort::Timestamp,
            2,
            Ok(RemoteMessagePage {
                total: 2,
                page: 2,
                page_count: 2,
                hits: vec![hit("2.0")],
            }),
            cx,
        );
        assert_eq!(v.remote_messages_len_for_test(), 2);
        // Duplicate page 2 is rejected.
        v.set_remote_messages(
            "canary",
            ApiSearchSort::Timestamp,
            2,
            Ok(RemoteMessagePage {
                total: 2,
                page: 2,
                page_count: 2,
                hits: vec![hit("2.0")],
            }),
            cx,
        );
        assert_eq!(v.remote_messages_len_for_test(), 2);
    });
}

#[test]
fn transcript_match_excerpt_handles_oversized_query_without_panicking() {
    let long_tx = "a".repeat(150);
    let long_q = "a".repeat(121);
    let excerpt = super::query::transcript_match_excerpt(&long_tx, &long_q);
    assert!(excerpt.is_some());
}

#[gpui::test]
fn search_filter_only_queries_and_remote_query_string_modifiers(cx: &mut gpui::TestAppContext) {
    use slackless_core::store::{Date, Has, SearchFilters};
    use slackless_core::types::{Conversation, Team};

    let ws = TeamId::from("T_FLT");
    let mut store = Store::open_in_memory().unwrap();
    store
        .upsert_conversation(
            &ws,
            &Conversation {
                id: ChannelId::from("C01234567"),
                name: Some("design".into()),
                is_channel: true,
                ..Default::default()
            },
        )
        .unwrap();
    store
        .upsert_message(
            &ws,
            &ChannelId::from("C01234567"),
            &Message {
                ts: Ts::from("1700002000.000000"),
                text: "Check <https://example.com/spec>".into(),
                ..Default::default()
            },
        )
        .unwrap();
    store
        .upsert_message(
            &ws,
            &ChannelId::from("C01234567"),
            &Message {
                ts: Ts::from("1700002100.000000"),
                text: "Plain message without links".into(),
                ..Default::default()
            },
        )
        .unwrap();
    let shared: SharedStore = Arc::new(Mutex::new(store));

    let mut fx = crate::fixtures::load();
    fx.sample = false;
    let team = Team {
        id: ws.clone(),
        name: "FilterWS".into(),
        ..Default::default()
    };
    fx.teams = vec![team.clone()];
    fx.set_rail_workspaces(vec![team]);

    let view = cx.update(|cx| SearchView::new(Arc::new(fx), Some(shared), cx));
    // 1. Filter-chip-only search (empty text + `has:link`) must execute locally and find the link msg.
    view.update(cx, |v, cx| {
        v.set_workspace(ws.clone(), cx);
        v.run_with_filters(
            String::new(),
            SearchFilters {
                has: vec![Has::Link],
                ..Default::default()
            },
            cx,
        );
    });
    cx.run_until_parked();
    view.read_with(cx, |v, _| {
        assert_eq!(
            v.local_hits_for_test().len(),
            1,
            "filter-only search with empty text must still return matching local messages"
        );
    });

    // 2. `remote_query_string` must serialize `has:link`, exclusions, dates, and preserve
    //    capitalized channel/user names without treating them as Slack IDs.
    view.update(cx, |v, cx| {
        v.run_with_filters(
            "spec".into(),
            SearchFilters {
                in_channels: vec!["C01234567".into(), "Design".into()],
                exclude_channels: vec!["spam".into()],
                from_users: vec!["U01234567".into(), "Ulrika".into()],
                exclude_users: vec!["bot".into()],
                has: vec![Has::Link, Has::Pin],
                before: Some(Date {
                    year: 2026,
                    month: 5,
                    day: 1,
                }),
                after: Some(Date {
                    year: 2026,
                    month: 1,
                    day: 15,
                }),
                threads_only: true,
                ..Default::default()
            },
            cx,
        );
        let remote_q = v.remote_query_string();
        assert!(remote_q.contains("in:<#C01234567>"), "{remote_q}");
        assert!(remote_q.contains("in:#Design"), "{remote_q}");
        assert!(!remote_q.contains("in:<#Design>"), "{remote_q}");
        assert!(remote_q.contains("-in:#spam"), "{remote_q}");
        assert!(remote_q.contains("from:<@U01234567>"), "{remote_q}");
        assert!(remote_q.contains("from:@Ulrika"), "{remote_q}");
        assert!(!remote_q.contains("from:<@Ulrika>"), "{remote_q}");
        assert!(remote_q.contains("-from:@bot"), "{remote_q}");
        assert!(remote_q.contains("has:link"), "{remote_q}");
        assert!(remote_q.contains("has:pin"), "{remote_q}");
        assert!(remote_q.contains("after:2026-01-15"), "{remote_q}");
        assert!(remote_q.contains("before:2026-05-01"), "{remote_q}");
        assert!(remote_q.contains("is:thread"), "{remote_q}");
    });
}

#[gpui::test]
fn search_view_renders_tabs_remote_results_and_semantic_banners_and_emits_events(
    cx: &mut TestAppContext,
) {
    use super::state::{SearchEvent, SearchSource};
    use slackless_core::store::SearchMode;
    use std::cell::RefCell;
    use std::rc::Rc;

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });

    let mut fx = crate::fixtures::load();
    fx.sample = false;
    let team_id = fx
        .own_team()
        .map(|t| t.id.clone())
        .unwrap_or_else(|| TeamId::from("T0DEMO"));
    let ch = fx
        .channels
        .first()
        .map(|c| c.id.clone())
        .unwrap_or_else(|| ChannelId::from("C0GEN"));
    let mut store = Store::open_in_memory().expect("in-memory store");
    if let Some(conv) = fx.channels.first() {
        store
            .upsert_conversation(&team_id, conv)
            .expect("upsert conv");
    }
    store
        .upsert_message(
            &team_id,
            &ch,
            &Message {
                ts: Ts::from("1700000100.000100"),
                user: Some(fx.self_user.clone()),
                text: "canary deployment verified cleanly".into(),
                ..Default::default()
            },
        )
        .expect("upsert msg");
    store
        .insert_huddle_transcript_segment(
            &team_id,
            &slackless_core::store::NewHuddleTranscriptSegment {
                channel: &ch,
                call_id: "R0CALL1",
                thread_root_ts: None,
                speaker_id: Some(&fx.self_user),
                lang: Some("en"),
                source: "parakeet-v3",
                text: "Canary rollout looks green across all regions.",
                at_ms: 1_700_000_100_000,
            },
        )
        .expect("insert transcript");
    let archive: SharedStore = Arc::new(Mutex::new(store));

    let events: Rc<RefCell<Vec<&'static str>>> = Rc::new(RefCell::new(Vec::new()));
    let ev_sub = events.clone();
    let view_slot: Rc<RefCell<Option<gpui::Entity<SearchView>>>> = Rc::new(RefCell::new(None));
    let view_slot_in = view_slot.clone();
    let fx_arc = Arc::new(fx);
    let (_root, vcx) = cx.add_window_view(move |window, cx| {
        let view = SearchView::new(fx_arc, Some(archive), cx);
        cx.subscribe(&view, move |_, _, ev: &SearchEvent, _| {
            let tag = match ev {
                SearchEvent::Close => "close",
                SearchEvent::Open { .. } => "open",
                SearchEvent::OpenInWorkspace { .. } => "open_ws",
                SearchEvent::OpenChannel(_) => "open_channel",
                SearchEvent::OpenProfile(_) => "open_profile",
                SearchEvent::OpenTranscript { .. } => "open_transcript",
                SearchEvent::OpenTranscriptInWorkspace { .. } => "open_transcript_ws",
                SearchEvent::RemoteMessages { .. } => "remote_messages",
                SearchEvent::RemoteFiles { .. } => "remote_files",
                SearchEvent::MessageAction { .. } => "message_action",
            };
            ev_sub.borrow_mut().push(tag);
        })
        .detach();
        *view_slot_in.borrow_mut() = Some(view.clone());
        gpui_kit::base::Root::new(view, window, cx)
    });
    let view = view_slot.borrow_mut().take().expect("mounted SearchView");

    // 1. Run local search -> finds 1 local message + 1 huddle transcript hit and renders cleanly.
    vcx.update(|window, cx| {
        view.update(cx, |v, cx| v.run("canary".into(), cx));
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        let v = view.read(cx);
        assert_eq!(v.local_results.len(), 1);
        assert_eq!(v.transcript_results.len(), 1);
    });

    // 2. Semantic status banner renders for missing model, empty index, and downloading states
    //    in Hybrid mode, and stays hidden in Keyword mode.
    for (mode, missing, empty, downloading, expect_banner) in [
        (SearchMode::Keyword, true, false, false, false),
        (SearchMode::Hybrid, true, false, false, true),
        (SearchMode::Hybrid, false, true, false, true),
        (SearchMode::Hybrid, false, false, true, true),
    ] {
        vcx.update(|window, cx| {
            view.update(cx, |v, cx| {
                v.mode = mode;
                v.semantic_model_missing = missing;
                v.semantic_index_empty = empty;
                v.semantic_downloading = downloading;
                v.semantic_status_note = Some("Preparing model".into());
                cx.notify();
            });
            let _ = window.draw(cx);
        });
        assert_eq!(
            vcx.debug_bounds("search-semantic-banner").is_some(),
            expect_banner,
            "semantic banner visibility mismatch for mode={mode:?} missing={missing} empty={empty} downloading={downloading}"
        );
    }

    // 3. Remote messages & remote files pages populate results and render pagination + error state.
    vcx.update(|window, cx| {
        view.update(cx, |v, cx| {
            v.source = SearchSource::Remote;
            v.sort = slackless_core::store::SearchSort::Recent;
            v.remote_messages_loading = true;
            cx.notify();
        });
        let _ = window.draw(cx);
        view.update(cx, |v, cx| {
            v.set_remote_messages(
                "canary",
                ApiSearchSort::Timestamp,
                1,
                Ok(RemoteMessagePage {
                    hits: vec![RemoteMessageHit {
                        channel: ch.clone(),
                        channel_name: Some("general".into()),
                        message: Message {
                            ts: Ts::from("1700000200.000100"),
                            user: Some(v.fixtures.self_user.clone()),
                            text: "Remote canary hit".into(),
                            ..Default::default()
                        },
                    }],
                    total: 25,
                    page: 1,
                    page_count: 2,
                }),
                cx,
            );
        });
        let _ = window.draw(cx);
        assert_eq!(view.read(cx).remote_messages.len(), 1);
        assert_eq!(view.read(cx).remote_messages_pages, 2);

        // Switching to Files tab emits RemoteFiles and lands remote files page.
        view.update(cx, |v, cx| {
            v.set_tab(SearchTab::Files, cx);
        });
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
    assert!(
        events.borrow().contains(&"remote_files"),
        "switching to Files tab in live mode must emit RemoteFiles, got {:?}",
        events.borrow()
    );
    vcx.update(|window, cx| {
        view.update(cx, |v, cx| {
            v.set_remote_files(
                "canary",
                ApiSearchSort::Timestamp,
                1,
                Ok(RemoteFilePage {
                    files: vec![File {
                        id: slackless_core::types::FileId::from("F0CANARY"),
                        name: Some("canary-plan.pdf".into()),
                        title: Some("Canary Plan".into()),
                        ..Default::default()
                    }],
                    total: 1,
                    page: 1,
                    page_count: 1,
                }),
                cx,
            );
        });
        let _ = window.draw(cx);
        assert_eq!(view.read(cx).remote_files.len(), 1);
    });

    // 4. Clicking each Search tab button updates the active tab; running a query matching
    //    channels/people/DMs/local hits renders rows whose clicks emit OpenChannel/OpenProfile/Open.
    vcx.update(|window, cx| {
        view.update(cx, |v, cx| {
            v.source = SearchSource::Local;
            v.run("e".into(), cx);
        });
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
    for (selector, expected_tab, row_sel) in [
        ("search-tab-transcripts", SearchTab::Transcripts, None),
        (
            "search-tab-channels",
            SearchTab::Channels,
            Some("search-ch-0"),
        ),
        (
            "search-tab-people",
            SearchTab::People,
            Some("search-person-0"),
        ),
        ("search-tab-dms", SearchTab::Dms, Some("search-dm-0")),
    ] {
        let pt = vcx
            .debug_bounds(selector)
            .unwrap_or_else(|| panic!("Search tab {selector:?} must render"))
            .center();
        vcx.simulate_click(pt, gpui::Modifiers::default());
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            assert_eq!(
                view.read(cx).tab,
                expected_tab,
                "clicking {selector:?} must switch SearchView tab"
            );
        });
        if let Some(row) = row_sel
            && let Some(bounds) = vcx.debug_bounds(row)
        {
            vcx.simulate_click(bounds.center(), gpui::Modifiers::default());
            vcx.run_until_parked();
        }
    }
    assert!(
        events.borrow().contains(&"open_channel"),
        "clicking rendered channel search row must emit OpenChannel, got {:?}",
        *events.borrow()
    );
    assert!(
        events.borrow().contains(&"open_profile"),
        "clicking rendered person search row must emit OpenProfile, got {:?}",
        *events.borrow()
    );
    vcx.update(|window, cx| {
        view.update(cx, |v, cx| {
            v.run(String::new(), cx);
        });
        let _ = window.draw(cx);
        assert!(view.read(cx).local_results.is_empty());
    });
}

#[gpui::test]
fn search_render_semantic_banners_scores_transcript_excerpts_and_empty_states_work(
    cx: &mut gpui::TestAppContext,
) {
    use crate::search::SearchEvent;
    use crate::search::state::SearchSource;
    use slackless_core::api::{RemoteMessageHit, RemoteMessagePage};
    use slackless_core::search::{SearchHitKind, UnifiedSearchHit};
    use slackless_core::store::SearchMode;
    use slackless_core::types::{ChannelId, File, FileId, Message, TeamId, Ts};
    use std::cell::RefCell;
    use std::rc::Rc;

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });

    let mut fx = crate::fixtures::load();
    fx.sample = false;
    let ch = fx.channels[0].id.clone();
    let me = fx.self_user.clone();
    let mut f_clip = File {
        id: FileId::from("F0CLIP"),
        name: Some("standup-clip.mp4".into()),
        title: Some("Standup Clip".into()),
        filetype: Some("mp4".into()),
        ..Default::default()
    };
    f_clip.extra.insert(
        "transcription".into(),
        serde_json::json!({
            "status": "complete",
            "preview": { "content": "We approved the canary failover rollout yesterday." }
        }),
    );
    let fx_arc = Arc::new(fx);

    let events: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
    let ev_sub = events.clone();
    let mounted = Rc::new(RefCell::new(None));
    let slot = mounted.clone();
    let win = cx.open_window(
        gpui::size(gpui::px(920.), gpui::px(700.)),
        move |window, cx| {
            let v = SearchView::new(fx_arc, None, cx);
            *slot.borrow_mut() = Some(v.clone());
            gpui_kit::component::Root::new(v, window, cx)
        },
    );
    let view = mounted.borrow_mut().take().expect("mounted SearchView");
    let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);
    vcx.update(|_, cx| {
        cx.subscribe(&view, move |_, ev: &SearchEvent, _| match ev {
            SearchEvent::Open { ts, .. } => {
                ev_sub.borrow_mut().push(format!("open:{}", ts.as_str()))
            }
            SearchEvent::OpenInWorkspace { workspace, ts, .. } => {
                ev_sub
                    .borrow_mut()
                    .push(format!("open_ws:{}:{}", workspace.as_str(), ts.as_str()));
            }
            _ => {}
        })
        .detach();
    });

    // 1. Remote message hit WITH clip transcript match renders and emits Open on click.
    let remote_msg = Message {
        ts: Ts::from("1700010000.000100"),
        user: Some(me.clone()),
        text: "Clip from morning sync".into(),
        files: vec![f_clip.clone()],
        ..Default::default()
    };
    vcx.update(|window, cx| {
        view.update(cx, |v, cx| {
            v.source = SearchSource::Remote;
            v.query = "canary".into();
            v.tab = SearchTab::Messages;
            let sort = v.api_sort();
            v.set_remote_messages(
                "canary",
                sort,
                1,
                Ok(RemoteMessagePage {
                    hits: vec![RemoteMessageHit {
                        channel: ch.clone(),
                        channel_name: Some("general".into()),
                        message: remote_msg.clone(),
                    }],
                    total: 1,
                    page: 1,
                    page_count: 1,
                }),
                cx,
            );
        });
        let _ = window.draw(cx);
    });
    let hit0 = vcx
        .debug_bounds("search-hit-0")
        .expect("remote message hit row must render")
        .center();
    vcx.simulate_click(hit0, gpui::Modifiers::default());
    vcx.run_until_parked();
    assert!(
        events
            .borrow()
            .contains(&"open:1700010000.000100".to_owned())
    );

    // 2. Local hits across local & foreign workspaces + Semantic/Hybrid score pills + all 4
    //    semantic_status_banner variants render cleanly and click emits OpenInWorkspace.
    let local_hit = UnifiedSearchHit {
        workspace: view.read_with(&vcx, |v, _| v.active_workspace_for_test()),
        workspace_name: Some("LocalWS".into()),
        channel: ch.clone(),
        channel_name: Some("general".into()),
        user_name: Some("me".into()),
        message: remote_msg.clone(),
        deleted: false,
        kind: SearchHitKind::Snippet,
        transcript_file_id: None,
        transcript_excerpt: None,
        rank: None,
        semantic_score: Some(0.87),
    };
    let foreign_hit = UnifiedSearchHit {
        workspace: TeamId::from("T0OTHER"),
        workspace_name: Some("ForeignWS".into()),
        channel: ChannelId::from("C0OTHER"),
        channel_name: Some("foreign-ops".into()),
        user_name: Some("peer".into()),
        message: Message {
            ts: Ts::from("1700010002.000100"),
            user: Some(me.clone()),
            text: "Foreign workspace canary check".into(),
            files: vec![f_clip.clone()],
            ..Default::default()
        },
        deleted: false,
        kind: SearchHitKind::Canvas,
        transcript_file_id: None,
        transcript_excerpt: None,
        rank: None,
        semantic_score: Some(0.75),
    };
    for (mode, dl, idx, miss, empty) in [
        (SearchMode::Semantic, true, false, false, false),
        (SearchMode::Hybrid, false, true, false, false),
        (SearchMode::Semantic, false, false, true, false),
        (SearchMode::Hybrid, false, false, false, true),
    ] {
        vcx.update(|window, cx| {
            view.update(cx, |v, cx| {
                v.source = SearchSource::Local;
                v.mode = mode;
                v.query = "canary".into();
                v.semantic_downloading = dl;
                v.semantic_indexing = idx;
                v.semantic_model_missing = miss;
                v.semantic_index_empty = empty;
                v.local_results = vec![local_hit.clone(), foreign_hit.clone()];
                cx.notify();
            });
            let _ = window.draw(cx);
        });
        assert!(
            vcx.debug_bounds("search-semantic-banner").is_some(),
            "semantic status banner must render for mode={mode:?} ({dl},{idx},{miss},{empty})"
        );
    }
    let foreign_pt = vcx
        .debug_bounds("search-hit-1")
        .expect("foreign local hit must render")
        .center();
    vcx.simulate_click(foreign_pt, gpui::Modifiers::default());
    vcx.run_until_parked();
    assert!(
        events
            .borrow()
            .contains(&"open_ws:T0OTHER:1700010002.000100".to_owned()),
        "clicking foreign local hit must emit OpenInWorkspace, got {:?}",
        events.borrow()
    );

    // 3. Empty states across tabs for unmatched query render without hits.
    for tab in [
        SearchTab::Messages,
        SearchTab::Files,
        SearchTab::Channels,
        SearchTab::People,
        SearchTab::Dms,
        SearchTab::Transcripts,
    ] {
        vcx.update(|window, cx| {
            view.update(cx, |v, cx| {
                v.tab = tab;
                v.query = "zzzz-no-match-9999".into();
                v.local_results.clear();
                v.remote_files.clear();
                cx.notify();
            });
            let _ = window.draw(cx);
        });
        assert!(
            vcx.debug_bounds("search-hit-0").is_none(),
            "unmatched query on {tab:?} must render empty state with no hit rows"
        );
    }
}

#[gpui::test]
fn search_transcripts_and_all_workspaces_local_hits_render_and_emit_open_events(
    cx: &mut gpui::TestAppContext,
) {
    use std::cell::RefCell;
    use std::rc::Rc;

    use crate::search::{SearchEvent, SearchScope, SearchWorkspaceSource};
    use gpui::Modifiers;
    use slackless_core::store::{NewHuddleTranscriptSegment, Store};
    use slackless_core::types::{ChannelId, Conversation, Message, Team, TeamId, Ts, UserId};

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });

    let ws_local = TeamId::from("T0LOC");
    let ws_foreign = TeamId::from("T0FOR");
    let ch_eng = ChannelId::from("C0ENG");
    let ch_ops = ChannelId::from("C0OPS");

    let mut store_loc = Store::open_in_memory().expect("store_loc");
    store_loc
        .upsert_conversation(
            &ws_local,
            &Conversation {
                id: ch_eng.clone(),
                name: Some("engineering".into()),
                is_channel: true,
                is_member: true,
                ..Default::default()
            },
        )
        .expect("upsert eng");
    store_loc
        .upsert_message(
            &ws_local,
            &ch_eng,
            &Message {
                ts: Ts::from("1700001100.000100"),
                user: Some(UserId::from("U0ALICE")),
                text: "Deploying quantum canary release now".into(),
                ..Default::default()
            },
        )
        .expect("upsert msg");
    store_loc
        .insert_huddle_transcript_segment(
            &ws_local,
            &NewHuddleTranscriptSegment {
                channel: &ch_eng,
                call_id: "R0HUD_LOC",
                thread_root_ts: None,
                speaker_id: Some(&UserId::from("U0ALICE")),
                lang: Some("en"),
                source: "parakeet-v3",
                text: "Quantum canary rollout looks clean in eu-north.",
                at_ms: 1_700_001_200_000,
            },
        )
        .expect("insert local transcript");
    let shared_loc = Arc::new(Mutex::new(store_loc));

    let mut store_for = Store::open_in_memory().expect("store_for");
    store_for
        .upsert_conversation(
            &ws_foreign,
            &Conversation {
                id: ch_ops.clone(),
                name: Some("ops-foreign".into()),
                is_channel: true,
                is_member: true,
                ..Default::default()
            },
        )
        .expect("upsert ops");
    store_for
        .insert_huddle_transcript_segment(
            &ws_foreign,
            &NewHuddleTranscriptSegment {
                channel: &ch_ops,
                call_id: "R0HUD_FOR",
                thread_root_ts: None,
                speaker_id: Some(&UserId::from("U0BOB")),
                lang: Some("sv"),
                source: "whisper",
                text: "Quantum canary alert acknowledged by foreign team.",
                at_ms: 1_700_001_300_000,
            },
        )
        .expect("insert foreign transcript");
    let shared_for = Arc::new(Mutex::new(store_for));

    let mut fx = crate::fixtures::load();
    fx.sample = false;
    let loc_team = Team {
        id: ws_local.clone(),
        name: "LocalWS".into(),
        ..Default::default()
    };
    fx.teams = vec![loc_team.clone()];
    fx.set_rail_workspaces(vec![loc_team]);
    let fx = Arc::new(fx);

    let events: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
    let ev_ref = events.clone();
    let mounted = Rc::new(RefCell::new(None));
    let slot = mounted.clone();
    let loc_in = shared_loc.clone();
    let win = cx.open_window(
        gpui::size(gpui::px(900.), gpui::px(700.)),
        move |window, cx| {
            let v = SearchView::new(fx, Some(loc_in), cx);
            *slot.borrow_mut() = Some(v.clone());
            gpui_kit::component::Root::new(v, window, cx)
        },
    );
    let view = mounted.borrow_mut().take().expect("mounted SearchView");
    let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);
    vcx.update(|_, cx| {
        cx.subscribe(&view, move |_, ev: &SearchEvent, _| match ev {
            SearchEvent::OpenTranscript { call_id, .. } => {
                ev_ref.borrow_mut().push(format!("tr:{call_id}"))
            }
            SearchEvent::OpenTranscriptInWorkspace { call_id, .. } => {
                ev_ref.borrow_mut().push(format!("tr_ws:{call_id}"))
            }
            SearchEvent::Open { ts, .. } => {
                ev_ref.borrow_mut().push(format!("open:{}", ts.as_str()))
            }
            _ => {}
        })
        .detach();
    });

    // 1. Run all-workspaces query for "quantum" -> populates local + foreign huddle transcripts AND local message hit.
    vcx.update(|window, cx| {
        view.update(cx, |v, cx| {
            v.set_workspace_sources_quiet(vec![
                SearchWorkspaceSource {
                    team_id: ws_local.clone(),
                    name: "LocalWS".into(),
                    store: shared_loc.clone(),
                },
                SearchWorkspaceSource {
                    team_id: ws_foreign.clone(),
                    name: "ForeignWS".into(),
                    store: shared_for.clone(),
                },
            ]);
            v.set_scope(SearchScope::AllWorkspaces, cx);
            v.run("quantum".into(), cx);
        });
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(
            view.read(cx)
                .local_results
                .iter()
                .any(|h| h.channel == ch_eng),
            "unified local search must include #engineering message hit"
        );
        assert_eq!(view.read(cx).transcript_results.len(), 2);
    });

    // 2. Switch to Huddles (Transcripts) tab, assert both transcript rows render, click both -> emits OpenTranscript & OpenTranscriptInWorkspace.
    let tr_tab = vcx
        .debug_bounds("search-tab-transcripts")
        .expect("Huddles search tab")
        .center();
    vcx.simulate_click(tr_tab, Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    let row0 = vcx
        .debug_bounds("search-transcript-0")
        .expect("first transcript hit row")
        .center();
    let row1 = vcx
        .debug_bounds("search-transcript-1")
        .expect("second transcript hit row")
        .center();
    vcx.simulate_click(row0, Modifiers::default());
    vcx.simulate_click(row1, Modifiers::default());
    vcx.run_until_parked();
    let ev = events.borrow();
    assert!(
        ev.iter().any(|s| s == "tr:R0HUD_LOC"),
        "clicking local transcript hit must emit OpenTranscript; got {ev:?}"
    );
    assert!(
        ev.iter().any(|s| s == "tr_ws:R0HUD_FOR"),
        "clicking foreign transcript hit must emit OpenTranscriptInWorkspace; got {ev:?}"
    );
}

#[gpui::test]
fn search_view_empty_states_files_tab_and_search_menu_filter_rows_work(cx: &mut TestAppContext) {
    use super::state::SearchEvent;
    use crate::search_menu::{SearchMenu, SearchMenuEvent, Snapshot};
    use gpui::{AppContext as _, Keystroke};
    use gpui_kit::component::input::InputState;
    use slackless_core::types::{File, FileId};
    use std::cell::RefCell;
    use std::rc::Rc;

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });

    // 1. SearchMenu with filter prefixes ("in:", "from:", "@", channel name) renders
    //    conversation_row, mention_pill, channel_tile, ghost_leading, and activates rows.
    let fx = Arc::new(crate::fixtures::load());
    let menu_events: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
    let me_sub = menu_events.clone();
    let menu_slot = Rc::new(RefCell::new(None));
    let menu_slot_in = menu_slot.clone();
    let fx_m = fx.clone();
    let win_m = cx.open_window(
        gpui::size(gpui::px(640.), gpui::px(760.)),
        move |window, cx| {
            let inp = cx.new(|cx| InputState::new(window, cx));
            let menu = SearchMenu::new(fx_m, inp, cx);
            cx.subscribe(&menu, move |_, _, ev: &SearchMenuEvent, _| {
                let tag = match ev {
                    SearchMenuEvent::Open(ch) => format!("open:{}", ch.as_str()),
                    SearchMenuEvent::Search(q) => format!("search:{q}"),
                    _ => "other".into(),
                };
                me_sub.borrow_mut().push(tag);
            })
            .detach();
            *menu_slot_in.borrow_mut() = Some(menu.clone());
            gpui_kit::base::Root::new(menu, window, cx)
        },
    );
    let menu = menu_slot.borrow_mut().take().expect("SearchMenu");
    let mut vcx_m = gpui_kit::VisualTestContext::from_window(win_m.into(), cx);
    let ch0 = fx.channels[0].id.clone();
    let down = Keystroke::parse("down").unwrap();
    let enter = Keystroke::parse("enter").unwrap();
    for query in ["eng", "in:eng", "from:a", "@a", "has:link deploy"] {
        vcx_m.update(|window, cx| {
            menu.update(cx, |m, cx| {
                m.open(
                    Snapshot {
                        unreads: fx.channels.iter().take(4).map(|c| c.id.clone()).collect(),
                        recents: vec![ch0.clone()],
                        mentions: vec![(ch0.clone(), 1)],
                        threads: (true, 1),
                    },
                    query,
                    cx,
                );
                let _ = m.handle_key(&down, cx);
            });
            let _ = window.draw(cx);
        });
    }
    vcx_m.update(|window, cx| {
        menu.update(cx, |m, cx| {
            m.set_query("eng", cx);
            assert!(m.handle_key(&down, cx));
            assert!(m.handle_key(&enter, cx));
        });
        let _ = window.draw(cx);
    });
    vcx_m.run_until_parked();
    assert!(
        !menu_events.borrow().is_empty(),
        "activating a channel suggestion in SearchMenu must emit an event"
    );

    // 2. SearchView empty states (no query, no hits) + Files tab with remote file hit!
    let sv_events: Rc<RefCell<Vec<&'static str>>> = Rc::new(RefCell::new(Vec::new()));
    let sv_sub = sv_events.clone();
    let sv_slot = Rc::new(RefCell::new(None));
    let sv_slot_in = sv_slot.clone();
    let fx_s = fx.clone();
    let win_s = cx.open_window(
        gpui::size(gpui::px(900.), gpui::px(820.)),
        move |window, cx| {
            let sv = SearchView::new(fx_s, None, cx);
            cx.subscribe(&sv, move |_, _, ev: &SearchEvent, _| {
                let tag = match ev {
                    SearchEvent::RemoteFiles { .. } => "remote_files",
                    SearchEvent::RemoteMessages { .. } => "remote_messages",
                    SearchEvent::OpenChannel(_) => "open_channel",
                    _ => "other",
                };
                sv_sub.borrow_mut().push(tag);
            })
            .detach();
            *sv_slot_in.borrow_mut() = Some(sv.clone());
            gpui_kit::base::Root::new(sv, window, cx)
        },
    );
    let sv = sv_slot.borrow_mut().take().expect("SearchView");
    let mut vcx_s = gpui_kit::VisualTestContext::from_window(win_s.into(), cx);
    // Empty query state & no-match query state.
    vcx_s.update(|window, cx| {
        sv.update(cx, |v, cx| v.run(String::new(), cx));
        let _ = window.draw(cx);
        sv.update(cx, |v, cx| v.run("zzznomatches999".into(), cx));
        let _ = window.draw(cx);
    });
    // Switch to Files tab and feed remote file results so file_hit_row renders.
    vcx_s.update(|window, cx| {
        sv.update(cx, |v, cx| {
            v.tab = super::state::SearchTab::Files;
            let sort = v.api_sort();
            v.set_remote_files(
                "zzznomatches999",
                sort,
                1,
                Ok(RemoteFilePage {
                    total: 1,
                    page: 1,
                    page_count: 1,
                    files: vec![File {
                        id: FileId::from("F0SRCH1"),
                        name: Some("architecture.pdf".into()),
                        title: Some("Architecture Spec".into()),
                        mimetype: Some("application/pdf".into()),
                        filetype: Some("pdf".into()),
                        size: Some(42_000),
                        user: Some(fx.self_user.clone()),
                        ..Default::default()
                    }],
                }),
                cx,
            );
        });
        let _ = window.draw(cx);
        assert_eq!(sv.read(cx).remote_files.len(), 1);
    });
}

#[gpui::test]
fn search_query_modifiers_sorts_tabs_and_empty_states_work(cx: &mut gpui::TestAppContext) {
    use slackless_core::store::{SearchQuery, Store};
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::sync::{Arc, Mutex};

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });
    let fx = Arc::new(crate::fixtures::load());
    let team = fx.teams[0].id.clone();
    let ch = fx.channels[0].id.clone();
    let ch_name = fx.channels[0]
        .name
        .clone()
        .unwrap_or_else(|| "general".into());
    let me = fx.self_user.clone();
    let me_handle = fx
        .user(&me)
        .map(|u| u.name.clone())
        .unwrap_or_else(|| "me".into());

    let mut store = Store::open_in_memory().expect("in-memory store");
    let all_users: Vec<_> = fx.people().cloned().collect();
    store.upsert_users(&team, &all_users).expect("upsert users");
    store
        .upsert_conversation(&team, &fx.channels[0])
        .expect("upsert ch");
    store
        .upsert_message(
            &team,
            &ch,
            &Message {
                ts: Ts::from("1700040001.000100"),
                user: Some(me.clone()),
                text: "Deployment runbook https://docs.example.com/runbook".into(),
                pinned_to: vec![ch.clone()],
                ..Default::default()
            },
        )
        .expect("seed searchable msg");
    let shared = Arc::new(Mutex::new(store));

    let sv_slot = Rc::new(RefCell::new(None));
    let sv_slot_in = sv_slot.clone();
    let fx_in = fx.clone();
    let win = cx.open_window(
        gpui::size(gpui::px(980.), gpui::px(760.)),
        move |window, cx| {
            let sv = SearchView::new(fx_in, Some(shared), cx);
            *sv_slot_in.borrow_mut() = Some(sv.clone());
            gpui_kit::base::Root::new(sv, window, cx)
        },
    );
    let sv = sv_slot.borrow_mut().take().expect("SearchView");
    let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);

    // Table-driven check across search modifier parsing & tab rendering.
    let queries = [
        format!("in:#{ch_name} runbook"),
        format!("from:@{me_handle} has:link runbook"),
        "before:2030-01-01 after:2020-01-01 runbook".to_owned(),
        "has:pin runbook".to_owned(),
    ];
    for q in &queries {
        vcx.update(|window, cx| {
            sv.update(cx, |v, cx| v.run(q.clone(), cx));
            let _ = window.draw(cx);
        });
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            assert!(
                !sv.read(cx).local_results.is_empty(),
                "query `{q}` must match seeded message"
            );
        });
    }

    // Exercise clicking Search tabs (Channels, People, DMs) via UI buttons and assert each renders its rows.
    vcx.update(|window, cx| {
        sv.update(cx, |v, cx| v.run(String::new(), cx));
        let _ = window.draw(cx);
    });
    for (btn_sel, expected_tab, row_sel) in [
        (
            "search-tab-channels",
            super::state::SearchTab::Channels,
            "search-ch-0",
        ),
        (
            "search-tab-people",
            super::state::SearchTab::People,
            "search-person-0",
        ),
        (
            "search-tab-dms",
            super::state::SearchTab::Dms,
            "search-dm-0",
        ),
    ] {
        let pt = vcx
            .debug_bounds(btn_sel)
            .unwrap_or_else(|| panic!("tab button {btn_sel} must render"))
            .center();
        vcx.simulate_click(pt, gpui::Modifiers::default());
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            assert_eq!(sv.read(cx).tab, expected_tab);
        });
        assert!(
            vcx.debug_bounds(row_sel).is_some(),
            "tab {btn_sel} must render {row_sel}"
        );
    }

    let parsed = SearchQuery::parse("in:#general from:@alice -spam has:link deploy");
    assert_eq!(parsed.terms, vec!["deploy"]);
}

#[gpui::test]
fn search_semantic_indexing_remote_files_and_transcript_click_work(cx: &mut gpui::TestAppContext) {
    use std::cell::RefCell;
    use std::rc::Rc;

    use super::state::SearchSource;
    use crate::search::{SearchEvent, SearchWorkspaceSource};
    use gpui::Entity;
    use slackless_core::embeddings::{Embedder, HashProjectionEmbedder};
    use slackless_core::store::{NewHuddleTranscriptSegment, SearchMode, SemanticIndex};
    use slackless_core::types::FileId;

    struct FailingEmbedder;
    impl Embedder for FailingEmbedder {
        fn dims(&self) -> usize {
            128
        }
        fn model_id(&self) -> &'static str {
            "failing-test"
        }
        fn embed_document(&self, _text: &str) -> Result<Vec<f32>, String> {
            Err("onnx unavailable".to_owned())
        }
        fn embed_batch(&self, _texts: &[&str]) -> Result<Vec<Vec<f32>>, String> {
            Err("onnx unavailable".to_owned())
        }
    }

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });

    let ws = TeamId::from("T0SEMIDX");
    let ch = ChannelId::from("C0ENG");
    let mut store = Store::open_in_memory().expect("store");
    store
        .upsert_conversation(
            &ws,
            &Conversation {
                id: ch.clone(),
                name: Some("engineering".into()),
                is_channel: true,
                is_member: true,
                ..Default::default()
            },
        )
        .expect("conv");
    store
        .upsert_message(
            &ws,
            &ch,
            &Message {
                ts: Ts::from("1700020001.000100"),
                user: Some(UserId::from("U0ALICE")),
                text: "Deploying cluster failover automation now".into(),
                ..Default::default()
            },
        )
        .expect("msg");
    store
        .insert_huddle_transcript_segment(
            &ws,
            &NewHuddleTranscriptSegment {
                channel: &ch,
                call_id: "R_IDX_HUD",
                thread_root_ts: None,
                speaker_id: Some(&UserId::from("U0ALICE")),
                lang: Some("en"),
                source: "parakeet-v3",
                text: "Cluster failover check passed in staging.",
                at_ms: 1_700_020_100_000,
            },
        )
        .expect("transcript");
    let shared_store = Arc::new(Mutex::new(store));

    let mut fx = crate::fixtures::load();
    fx.sample = true;
    let team = Team {
        id: ws.clone(),
        name: "IndexWS".into(),
        ..Default::default()
    };
    fx.teams = vec![team.clone()];
    fx.set_rail_workspaces(vec![team]);
    let fx = Arc::new(fx);

    let embedder: Arc<dyn Embedder> = Arc::new(HashProjectionEmbedder::new(128));
    let shared_idx = Arc::new(Mutex::new(SemanticIndex::open_in_memory().expect("idx")));

    let sv_slot: Rc<RefCell<Option<Entity<SearchView>>>> = Rc::new(RefCell::new(None));
    let sv_in = sv_slot.clone();
    let fx_in = fx.clone();
    let st_in = shared_store.clone();
    let win = cx.open_window(
        gpui::size(gpui::px(980.), gpui::px(760.)),
        move |window, cx| {
            let sv = SearchView::new(fx_in, Some(st_in), cx);
            *sv_in.borrow_mut() = Some(sv.clone());
            gpui_kit::base::Root::new(sv, window, cx)
        },
    );
    let sv = sv_slot.borrow_mut().take().expect("SearchView");
    let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);

    let events: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
    let ev_sub = events.clone();
    vcx.update(|_, cx| {
        cx.subscribe(&sv, move |_, ev: &SearchEvent, _| match ev {
            SearchEvent::OpenTranscript { call_id, .. } => {
                ev_sub.borrow_mut().push(format!("huddle:{call_id}"));
            }
            SearchEvent::RemoteMessages { query, .. } => {
                ev_sub.borrow_mut().push(format!("remote_msg:{query}"));
            }
            SearchEvent::RemoteFiles { query, .. } => {
                ev_sub.borrow_mut().push(format!("remote_file:{query}"));
            }
            _ => {}
        })
        .detach();
    });

    // 1. start_semantic_indexing embeds mounted workspace_sources into in-memory SemanticIndex and re-runs Hybrid search.
    vcx.update(|_, cx| {
        sv.update(cx, |v, cx| {
            v.set_workspace_sources(
                vec![SearchWorkspaceSource {
                    team_id: ws.clone(),
                    name: "IndexWS".into(),
                    store: shared_store.clone(),
                }],
                cx,
            );
            v.set_semantic_backend_for_test(embedder.clone(), shared_idx.clone());
            v.set_mode(SearchMode::Hybrid, cx);
            v.run("cluster failover".into(), cx);
            v.start_semantic_indexing(cx);
        });
    });
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        let r = sv.read(cx);
        assert!(!r.semantic_indexing);
        assert!(!r.semantic_index_empty);
        assert!(
            r.semantic_status_note
                .as_deref()
                .is_some_and(|n| n.contains("Semantic index ready")),
            "expected ready note, got {:?}",
            r.semantic_status_note
        );
        assert!(
            !r.local_results.is_empty(),
            "hybrid search after indexing must return seeded hit"
        );
        assert!(
            !r.transcript_results.is_empty(),
            "transcript search must return seeded huddle segment"
        );
    });
    assert!(shared_idx.lock().unwrap().stats().unwrap().total_docs >= 1);

    // 2. Transcripts tab click emits SearchEvent::OpenHuddleTranscript.
    vcx.update(|window, cx| {
        sv.update(cx, |v, cx| v.set_tab(SearchTab::Transcripts, cx));
        let _ = window.draw(cx);
    });
    let tr_pt = vcx
        .debug_bounds("search-transcript-0")
        .expect("search-transcript-0 must render")
        .center();
    vcx.simulate_click(tr_pt, gpui::Modifiers::default());
    vcx.run_until_parked();
    assert!(
        events.borrow().contains(&"huddle:R_IDX_HUD".to_owned()),
        "clicking transcript hit must emit OpenHuddleTranscript; got {:?}",
        events.borrow()
    );

    // 3. Failing embedder surfaces error note in start_semantic_indexing.
    vcx.update(|_, cx| {
        sv.update(cx, |v, cx| {
            v.set_semantic_backend_for_test(Arc::new(FailingEmbedder), shared_idx.clone());
            v.start_semantic_indexing(cx);
        });
    });
    vcx.run_until_parked();
    vcx.update(|_, cx| {
        let note = sv.read(cx).semantic_status_note.clone();
        assert!(
            note.as_deref()
                .is_some_and(|n| n.contains("Indexing failed: onnx unavailable")),
            "expected failure note, got {note:?}"
        );
    });

    // 4. Remote source + Files tab fetches remote messages & files, renders remote file hit, and handles remote error.
    let mut live_fx = crate::fixtures::load();
    live_fx.sample = false;
    let live_fx = Arc::new(live_fx);
    vcx.update(|window, cx| {
        sv.update(cx, |v, cx| {
            v.fixtures = live_fx;
            v.set_tab(SearchTab::Messages, cx);
            v.set_source(SearchSource::Remote, cx);
        });
        let _ = window.draw(cx);
    });
    assert!(
        events.borrow().iter().any(|e| e.starts_with("remote_msg:")),
        "switching to Remote source must request remote messages; got {:?}",
        events.borrow()
    );
    vcx.update(|window, cx| {
        sv.update(cx, |v, cx| {
            v.set_tab(SearchTab::Files, cx);
            let q = v.remote_query_string();
            let sort = v.api_sort();
            v.set_remote_files(
                &q,
                sort,
                1,
                Ok(RemoteFilePage {
                    files: vec![File {
                        id: FileId::from("F_REM_1"),
                        name: Some("failover-plan.pdf".into()),
                        title: Some("Failover Plan".into()),
                        filetype: Some("pdf".into()),
                        pretty_type: Some("PDF".into()),
                        size: Some(4096),
                        created: Some(1_700_020_000),
                        user: Some(UserId::from("U0ALICE")),
                        permalink: Some("https://example.slack.com/files/F_REM_1".into()),
                        url_private: Some("https://files.slack.com/F_REM_1".into()),
                        ..Default::default()
                    }],
                    total: 2,
                    page: 1,
                    page_count: 2,
                }),
                cx,
            );
        });
        let _ = window.draw(cx);
    });
    assert!(
        events
            .borrow()
            .iter()
            .any(|e| e.starts_with("remote_file:")),
        "switching to Files tab must request remote files; got {:?}",
        events.borrow()
    );
    vcx.update(|_, cx| {
        let r = sv.read(cx);
        assert_eq!(r.remote_files.len(), 1);
        assert_eq!(r.remote_files_total, 2);
        assert_eq!(r.remote_files_pages, 2);
    });
    vcx.update(|window, cx| {
        sv.update(cx, |v, cx| {
            let q = v.remote_query_string();
            v.set_remote_files(&q, ApiSearchSort::Score, 1, Err("rate limited".into()), cx);
        });
        let _ = window.draw(cx);
        assert_eq!(
            sv.read(cx).remote_files_error.as_deref(),
            Some("rate limited")
        );
    });
}

#[gpui::test]
fn search_view_thread_reply_hit_emits_thread_ts_on_click(cx: &mut TestAppContext) {
    use super::state::SearchEvent;
    use gpui::Modifiers;

    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });
    let fx = crate::fixtures::load();
    let team_id = fx.own_team_id().cloned().expect("sample fixture team id");
    let ch = ChannelId::from("C0ENG");
    let root_ts = Ts::from("1700000100.000100");
    let reply_ts = Ts::from("1700000105.000200");

    let mut store = Store::open_in_memory().expect("in-memory store");
    if let Some(conv) = fx.conversation(&ch) {
        store
            .upsert_conversation(&team_id, conv)
            .expect("upsert channel");
    }
    store
        .upsert_message(
            &team_id,
            &ch,
            &Message {
                ts: root_ts.clone(),
                thread_ts: Some(root_ts.clone()),
                user: Some(UserId::from("U0ALICE")),
                text: "unique-root-needle discussion".into(),
                ..Default::default()
            },
        )
        .expect("upsert root");
    store
        .upsert_message(
            &team_id,
            &ch,
            &Message {
                ts: reply_ts.clone(),
                thread_ts: Some(root_ts.clone()),
                user: Some(UserId::from("U0ALICE")),
                text: "unique-reply-needle follow up".into(),
                ..Default::default()
            },
        )
        .expect("upsert reply");
    let archive: SharedStore = Arc::new(Mutex::new(store));

    let opened = std::rc::Rc::new(std::cell::RefCell::new(
        Vec::<(ChannelId, Option<Ts>, Ts)>::new(),
    ));
    let opened_sub = opened.clone();
    let mounted = std::rc::Rc::new(std::cell::RefCell::new(None));
    let slot = mounted.clone();
    let fx_arc = Arc::new(fx);
    let (_root, vcx) = cx.add_window_view(|window, cx| {
        let view = SearchView::new(fx_arc, Some(archive), cx);
        cx.subscribe(&view, move |_, _, event, _| {
            if let SearchEvent::Open {
                channel,
                thread_ts,
                ts,
            } = event
            {
                opened_sub
                    .borrow_mut()
                    .push((channel.clone(), thread_ts.clone(), ts.clone()));
            }
        })
        .detach();
        *slot.borrow_mut() = Some(view.clone());
        gpui_kit::base::Root::new(view, window, cx)
    });
    let view = mounted.borrow_mut().take().expect("SearchView mounted");

    // 1. Clicking a thread reply hit emits thread_ts: Some(root_ts).
    vcx.update(|_, cx| {
        view.update(cx, |v, cx| v.run("unique-reply-needle".into(), cx));
    });
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    let pt = vcx
        .debug_bounds("search-hit-0")
        .expect("reply search hit row")
        .center();
    vcx.simulate_click(pt, Modifiers::default());
    vcx.run_until_parked();
    assert_eq!(
        *opened.borrow(),
        vec![(ch.clone(), Some(root_ts.clone()), reply_ts)]
    );

    // 2. Clicking a thread root (where thread_ts == ts) emits thread_ts: None.
    opened.borrow_mut().clear();
    vcx.update(|_, cx| {
        view.update(cx, |v, cx| v.run("unique-root-needle".into(), cx));
    });
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    let pt = vcx
        .debug_bounds("search-hit-0")
        .expect("root search hit row")
        .center();
    vcx.simulate_click(pt, Modifiers::default());
    vcx.run_until_parked();
    assert_eq!(*opened.borrow(), vec![(ch, None, root_ts)]);
}

#[gpui::test]
fn search_view_filter_only_search_renders_remote_cta_and_filter_display_query(
    cx: &mut TestAppContext,
) {
    use slackless_core::store::Has;

    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });
    let mut fx = crate::fixtures::load();
    fx.sample = false;
    let store = Store::open_in_memory().expect("empty in-memory store");
    let archive: SharedStore = Arc::new(Mutex::new(store));

    let mounted = std::rc::Rc::new(std::cell::RefCell::new(None));
    let slot = mounted.clone();
    let fx_arc = Arc::new(fx);
    let (_root, vcx) = cx.add_window_view(|window, cx| {
        let view = SearchView::new(fx_arc, Some(archive), cx);
        *slot.borrow_mut() = Some(view.clone());
        gpui_kit::base::Root::new(view, window, cx)
    });
    let view = mounted.borrow_mut().take().expect("SearchView mounted");

    vcx.update(|_, cx| {
        view.update(cx, |v, cx| {
            v.run_with_filters(
                String::new(),
                SearchFilters {
                    has: vec![Has::Link],
                    ..Default::default()
                },
                cx,
            );
        });
    });
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        assert_eq!(
            view.read(cx).display_query(),
            "has:link",
            "filter-only search header/empty state must display active filter summary"
        );
    });
    assert!(
        vcx.debug_bounds("search-empty-remote").is_some(),
        "filter-only search with 0 local hits on a live workspace must render search-empty-remote"
    );
}

#[gpui::test]
fn search_view_modifiers_stripped_for_channels_and_huddle_transcripts(cx: &mut TestAppContext) {
    let team_id = TeamId::from("T0MODS");
    let ch_eng = Conversation {
        id: ChannelId::from("C0ENG"),
        name: Some("eng".into()),
        is_channel: true,
        ..Default::default()
    };
    let ch_gen = Conversation {
        id: ChannelId::from("C0GENERAL"),
        name: Some("general".into()),
        is_channel: true,
        ..Default::default()
    };

    let mut store = Store::open_in_memory().expect("in-memory store");
    store
        .upsert_conversation(&team_id, &ch_eng)
        .expect("upsert eng");
    store
        .upsert_conversation(&team_id, &ch_gen)
        .expect("upsert general");
    store
        .insert_huddle_transcript_segment(
            &team_id,
            &slackless_core::store::NewHuddleTranscriptSegment {
                channel: &ch_eng.id,
                call_id: "R0HUDDLE_ENG",
                thread_root_ts: None,
                speaker_id: Some(&UserId::from("U0ALICE")),
                lang: Some("en"),
                source: "parakeet-v3",
                text: "The eng roadmap review starts right after lunch.",
                at_ms: 1_700_000_200_000,
            },
        )
        .expect("insert huddle transcript");
    let archive: SharedStore = Arc::new(Mutex::new(store));

    let mut fx = crate::fixtures::load();
    fx.sample = false;
    let team = Team {
        id: team_id,
        name: "Acme".into(),
        ..Default::default()
    };
    fx.teams = vec![team.clone()];
    fx.set_rail_workspaces(vec![team]);
    fx.channels = vec![ch_eng, ch_gen];
    fx.directory.clear();

    let view = cx.update(|cx| SearchView::new(Arc::new(fx), Some(archive), cx));
    view.update(cx, |v, cx| {
        v.run("in:#general eng".into(), cx);
    });
    cx.run_until_parked();
    view.read_with(cx, |v, _| {
        let matched: Vec<&str> = v
            .matching_channels()
            .into_iter()
            .map(|c| c.id.as_str())
            .collect();
        assert_eq!(matched, vec!["C0ENG"]);
        let cached: Vec<&str> = v.cached_channels.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(cached, vec!["C0ENG"]);
        assert_eq!(
            v.transcript_results.len(),
            1,
            "modifier-stripped free text 'eng' must match huddle transcript"
        );
        assert_eq!(v.transcript_results[0].segment.call_id, "R0HUDDLE_ENG");
    });

    // Quoted phrase terms also strip quotes before matching channels.
    view.update(cx, |v, cx| {
        v.run("\"eng\"".into(), cx);
    });
    view.read_with(cx, |v, _| {
        let cached: Vec<&str> = v.cached_channels.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(cached, vec!["C0ENG"]);
    });
}

#[gpui::test]
fn search_view_remote_sort_tab_switch_and_pagination_errors_render(cx: &mut TestAppContext) {
    use super::state::{SearchEvent, SearchSource};
    use slackless_core::store::SearchSort;
    use slackless_core::types::FileId;

    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });
    let mut fx = crate::fixtures::load();
    fx.sample = false;
    let fx = Arc::new(fx);

    let requests = std::rc::Rc::new(std::cell::RefCell::new(Vec::<String>::new()));
    let requests_sub = requests.clone();
    let mounted = std::rc::Rc::new(std::cell::RefCell::new(None));
    let slot = mounted.clone();
    let (_root, vcx) = cx.add_window_view(move |window, cx| {
        let view = SearchView::new(fx, None, cx);
        cx.subscribe(&view, move |_, _, event, _| match event {
            SearchEvent::RemoteMessages { page, .. } => {
                requests_sub.borrow_mut().push(format!("msg:{page}"));
            }
            SearchEvent::RemoteFiles { page, .. } => {
                requests_sub.borrow_mut().push(format!("file:{page}"));
            }
            _ => {}
        })
        .detach();
        *slot.borrow_mut() = Some(view.clone());
        gpui_kit::base::Root::new(view, window, cx)
    });
    let view = mounted.borrow_mut().take().expect("SearchView mounted");

    // 1. In Remote source on Channels tab, changing sort must NOT fetch remote messages.
    vcx.update(|_, cx| {
        view.update(cx, |v, cx| {
            v.run("deploy".into(), cx);
            v.set_source(SearchSource::Remote, cx);
            v.set_tab(SearchTab::Channels, cx);
        });
    });
    vcx.run_until_parked();
    requests.borrow_mut().clear();

    vcx.update(|_, cx| {
        view.update(cx, |v, cx| {
            v.set_sort(SearchSort::Recent, cx);
        });
    });
    vcx.run_until_parked();
    assert!(
        requests.borrow().is_empty(),
        "changing sort on Channels tab must not fire remote message request; got {:?}",
        requests.borrow()
    );

    // 2. Switching back to Messages tab in Remote mode with empty remote_messages refetches page 1.
    vcx.update(|_, cx| {
        view.update(cx, |v, cx| {
            v.set_tab(SearchTab::Messages, cx);
        });
    });
    vcx.run_until_parked();
    assert_eq!(
        requests.borrow().as_slice(),
        &["msg:1"],
        "switching back to Messages tab in Remote mode after sort reset must fetch page 1"
    );

    // 3. Pagination error on remote messages (page 2 fails after page 1 loaded) renders inline error row.
    vcx.update(|window, cx| {
        view.update(cx, |v, cx| {
            let q = v.remote_query_string();
            let sort = v.api_sort();
            v.set_remote_messages(
                &q,
                sort,
                1,
                Ok(RemoteMessagePage {
                    total: 2,
                    page: 1,
                    page_count: 2,
                    hits: vec![RemoteMessageHit {
                        channel: ChannelId::from("C0ENG"),
                        channel_name: Some("engineering".into()),
                        message: Message {
                            ts: Ts::from("1700000001.000100"),
                            user: Some(UserId::from("U0ALICE")),
                            text: "deploy succeeded".into(),
                            ..Default::default()
                        },
                    }],
                }),
                cx,
            );
            v.set_remote_messages(&q, sort, 2, Err("rate_limited".into()), cx);
        });
        let _ = window.draw(cx);
    });
    assert!(
        vcx.debug_bounds("search-remote-messages-error").is_some(),
        "pagination error must render inline above Load more for remote messages"
    );

    // 4. Pagination error on remote files (page 2 fails after page 1 loaded) renders inline error row.
    vcx.update(|window, cx| {
        view.update(cx, |v, cx| {
            v.set_tab(SearchTab::Files, cx);
            let q = v.remote_query_string();
            let sort = v.api_sort();
            v.set_remote_files(
                &q,
                sort,
                1,
                Ok(RemoteFilePage {
                    total: 2,
                    page: 1,
                    page_count: 2,
                    files: vec![File {
                        id: FileId::from("F0PAGERR"),
                        name: Some("deploy.pdf".into()),
                        title: Some("Deploy Plan".into()),
                        filetype: Some("pdf".into()),
                        pretty_type: Some("PDF".into()),
                        ..Default::default()
                    }],
                }),
                cx,
            );
            v.set_remote_files(&q, sort, 2, Err("timeout".into()), cx);
        });
        let _ = window.draw(cx);
    });
    assert!(
        vcx.debug_bounds("search-remote-files-error").is_some(),
        "pagination error must render inline above Load more for remote files"
    );
}
