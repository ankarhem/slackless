use super::*;
use crate::theme::SlackTheme;
use gpui_kit::component::Size;
use gpui_kit::gpui::{WindowAppearance, px};

#[test]
fn format_bytes_scales_across_units() {
    assert_eq!(format_bytes(0), "0 B");
    assert_eq!(format_bytes(512), "512 B");
    assert_eq!(format_bytes(1024), "1.0 KiB");
    assert_eq!(format_bytes(2 * 1024 * 1024), "2.0 MiB");
    assert_eq!(format_bytes(3 * 1024 * 1024 * 1024), "3.00 GiB");
}

#[test]
fn appearance_mode_key_round_trips_and_resolves_system() {
    for mode in [
        AppearanceMode::Light,
        AppearanceMode::Dark,
        AppearanceMode::System,
    ] {
        assert_eq!(AppearanceMode::from_key(mode.key()), Some(mode));
    }
    assert_eq!(AppearanceMode::from_key("unknown"), None);
    assert!(AppearanceMode::System.resolve(WindowAppearance::Dark) == SlackTheme::Dark);
    assert!(AppearanceMode::System.resolve(WindowAppearance::VibrantLight) == SlackTheme::Light);
    assert!(AppearanceMode::Light.resolve(WindowAppearance::Dark) == SlackTheme::Light);
}

#[test]
fn settings_json_is_backwards_compatible_with_partial_payloads() {
    let from_empty: Settings = serde_json::from_str("{}").expect("empty json deserializes");
    assert!(from_empty == Settings::default());

    let partial: Settings =
        serde_json::from_str(r#"{"clock_24h":true,"enter_sends":false,"zoom":4}"#)
            .expect("partial json deserializes");
    assert!(partial.clock_24h);
    assert!(!partial.enter_sends);
    assert_eq!(partial.zoom, 4);
    assert_eq!(partial.warn_external, Settings::default().warn_external);
    assert_eq!(partial.show_dock_badge, Settings::default().show_dock_badge);

    let round_trip: Settings =
        serde_json::from_str(&serde_json::to_string(&partial).unwrap()).unwrap();
    assert!(round_trip == partial);
    assert!(!round_trip.ai_summary.enabled);
    assert_eq!(
        round_trip.ai_summary.provider,
        slackless_core::summarize::AiProvider::Ollama
    );
}

#[test]
fn ai_summary_settings_never_serialize_secrets_and_resolve_defaults() {
    let mut ai = AiSummarySettings::default();
    assert!(!ai.is_ready_to_run());
    assert_eq!(ai.effective_base_url(), "http://localhost:11434/v1");
    assert_eq!(ai.effective_model(), "llama3.2");

    ai.enabled = true;
    assert!(ai.is_ready_to_run());

    ai.provider = slackless_core::summarize::AiProvider::OpenAi;
    ai.base_url.clear();
    ai.model.clear();
    assert_eq!(ai.effective_base_url(), "https://api.openai.com/v1");
    assert_eq!(ai.effective_model(), "gpt-4o-mini");

    let json = serde_json::to_string(&ai).expect("serialize ai_summary");
    assert!(!json.contains("api_key"));
    let back: AiSummarySettings = serde_json::from_str(&json).expect("deserialize ai_summary");
    assert_eq!(back, ai);
}

#[test]
fn media_cache_policy_settings_default_safely_and_convert() {
    let legacy: Settings = serde_json::from_str(r#"{"clock_24h":true}"#).unwrap();
    assert_eq!(legacy.media_cache_max_mb, 256);
    assert_eq!(legacy.media_cache_max_days, 30);
    let policy = legacy.media_cache_policy();
    assert_eq!(policy.max_bytes, 256 * 1024 * 1024);
    assert_eq!(policy.max_age_days, 30);

    let custom: Settings =
        serde_json::from_str(r#"{"media_cache_max_mb":0,"media_cache_max_days":7}"#).unwrap();
    assert_eq!(custom.media_cache_policy().max_bytes, 0);
    assert_eq!(custom.media_cache_policy().max_age_days, 7);
    let round: Settings = serde_json::from_str(&serde_json::to_string(&custom).unwrap()).unwrap();
    assert!(round == custom);

    // Option tables include the defaults and an unlimited/never escape hatch.
    assert!(MEDIA_CACHE_SIZE_OPTIONS.iter().any(|(mb, _)| *mb == 256));
    assert!(MEDIA_CACHE_SIZE_OPTIONS.iter().any(|(mb, _)| *mb == 0));
    assert!(MEDIA_CACHE_AGE_OPTIONS.iter().any(|(d, _)| *d == 30));
    assert!(MEDIA_CACHE_AGE_OPTIONS.iter().any(|(d, _)| *d == 0));
}

/// Slack's defaults reach a settings file written before they existed, and a choice the person
/// saved is kept: search starts on Slack's results and deleted messages stay hidden.
#[test]
fn slack_defaults_fill_older_settings_and_saved_choices_win() {
    let older: Settings = serde_json::from_str(r#"{"clock_24h":true}"#).unwrap();
    assert!(older.remote_search_auto);
    assert!(!older.show_deleted_messages);
    let saved: Settings =
        serde_json::from_str(r#"{"remote_search_auto":false,"show_deleted_messages":true}"#)
            .unwrap();
    assert!(!saved.remote_search_auto);
    assert!(saved.show_deleted_messages);
}

#[test]
fn spellcheck_language_timezone_and_schedule_helpers() {
    let mut s = Settings::default();
    assert_eq!(s.spellcheck_language(), Some("en_US"));
    s.language = 2;
    assert_eq!(s.spellcheck_language(), Some("sv"));
    s.language = 99;
    assert_eq!(s.spellcheck_language(), None);

    s.schedule_enabled = false;
    assert!(s.notifications_allowed_now());
    assert_eq!(s.schedule_summary(), "Off");

    s.notify_level = 0;
    assert_eq!(s.notify_level_wire(), "everything");
    s.notify_level = 1;
    assert_eq!(s.notify_level_wire(), "mentions_dms");
    s.notify_level = 2;
    assert_eq!(s.notify_level_wire(), "nothing");

    s.mobile_handoff = 3;
    assert_eq!(s.mobile_handoff_secs(), 300);
    s.schedule_days = 0;
    assert_eq!(s.schedule_days_wire(), "every_day");
    s.schedule_days = 1;
    assert_eq!(s.schedule_days_wire(), "weekdays");
    s.schedule_days = 2;
    assert_eq!(s.schedule_days_wire(), "custom");

    s.notify_level = 0;
    s.mobile_different = false;
    assert_eq!(s.mobile_notify_level_wire(), "everything");
    s.mobile_different = true;
    s.mobile_notify_level = 2;
    assert_eq!(s.mobile_notify_level_wire(), "nothing");

    s.schedule_enabled = true;
    s.schedule_days = 2;
    s.schedule_custom_days = [false; 7];
    assert!(!s.notifications_allowed_now());

    s.vip_users = "@ada, U999, Grace Hopper".to_owned();
    assert!(s.is_vip("U111", "ada", "Ada Lovelace"));
    assert!(s.is_vip("U999", "bob", "Bob"));
    assert!(s.is_vip("U222", "grace", "Grace Hopper"));
    assert!(!s.is_vip("U333", "carol", "Carol"));
    assert!(s.is_urgent_dm_breakthrough(true, "[URGENT] prod DB down"));
    assert!(s.is_urgent_dm_breakthrough(true, "\u{1F6A8} page on-call"));
    assert!(!s.is_urgent_dm_breakthrough(false, "[URGENT] channel chatter"));
    s.urgent_dm_override = false;
    assert!(!s.is_urgent_dm_breakthrough(true, "[URGENT] prod DB down"));
}

#[test]
fn quick_reactions_setting_normalizes_and_toggles() {
    let mut s = Settings::default();
    assert!(s.show_quick_reactions);
    assert_eq!(
        s.resolved_quick_reactions(),
        vec!["white_check_mark", "eyes", "raised_hands"]
    );

    s.quick_reaction_emojis = [":rocket:".into(), " fire ".into(), String::new()];
    assert_eq!(s.resolved_quick_reactions(), vec!["rocket", "fire"]);

    s.show_quick_reactions = false;
    assert!(s.resolved_quick_reactions().is_empty());
}

#[test]
fn quick_reaction_preview_resolves_custom_images_and_aliases() {
    use crate::emoji::EmojiArt;
    use crate::fixtures::EmojiImage;

    let mut fixtures = crate::fixtures::load();
    fixtures.custom_emoji.insert(
        "shipit".into(),
        EmojiImage::Url("https://cdn.example/shipit.png".into()),
    );
    fixtures
        .custom_emoji_aliases
        .insert("ship_rocket".into(), "rocket".into());

    #[derive(Debug, PartialEq, Eq)]
    enum Expected {
        Glyph(&'static str),
        Image,
    }

    for (raw, expected) in [
        ("rocket", Expected::Glyph("🚀")),
        (":rocket:", Expected::Glyph("🚀")),
        ("ship_rocket", Expected::Glyph("🚀")),
        ("shipit", Expected::Image),
        (":shipit:", Expected::Image),
        ("missing_emoji", Expected::Glyph("✅")),
    ] {
        let got =
            match sections::quick_reaction_preview_art(raw, "white_check_mark", Some(&fixtures)) {
                EmojiArt::Glyph(g) => Expected::Glyph(g),
                EmojiArt::Image(_) => Expected::Image,
                EmojiArt::Text(t) => panic!("unexpected literal fallback {t:?} for {raw:?}"),
            };
        assert_eq!(got, expected, "quick_reaction_preview_art({raw:?})");
    }
}

#[test]
fn accessible_message_verbosity_and_cross_workspace_summary_format_cleanly() {
    // Default verbosity is 0 (Standard) and survives partial JSON deserialization.
    let s: Settings = serde_json::from_str("{}").unwrap();
    assert_eq!(s.message_verbosity, 0);
    let concise: Settings = serde_json::from_str(r#"{"message_verbosity":1}"#).unwrap();
    assert_eq!(concise.message_verbosity, 1);

    // Concise (1), Standard (0), and Verbose (2) formatting
    assert_eq!(
        format_accessible_message("Alice", "9:05 AM", "Deploy  is\ngreen", 3, 2, true, 1),
        "Alice: Deploy is green"
    );
    assert_eq!(
        format_accessible_message("Alice", "9:05 AM", "Deploy is green", 3, 2, true, 0),
        "Alice, 9:05 AM: Deploy is green, 2 replies"
    );
    assert_eq!(
        format_accessible_message("Alice", "9:05 AM", "Deploy is green", 3, 1, true, 2),
        "Alice at 9:05 AM: Deploy is green (edited), 3 reactions, 1 reply"
    );
    assert_eq!(
        format_accessible_message("Bob", "10:00", "   ", 1, 0, false, 2),
        "Bob at 10:00: (attachment or empty message), 1 reaction"
    );

    // Cross-workspace summary
    assert_eq!(
        format_cross_workspace_summary(&[]),
        "No workspaces signed in."
    );
    assert_eq!(
        format_cross_workspace_summary(&[("Acme".into(), 0, false), ("Labs".into(), 0, false),]),
        "All caught up across 2 workspaces."
    );
    assert_eq!(
        format_cross_workspace_summary(&[
            ("Acme".into(), 3, true),
            ("Labs".into(), 0, true),
            ("Ops".into(), 0, false),
        ]),
        "3 workspaces: Acme: 3 mentions; Labs: unread messages; Ops: all read"
    );
}

#[test]
fn control_metrics_switches_between_clean_and_compact() {
    let clean = ControlMetrics::for_compact(false);
    assert!(!clean.compact);
    assert_eq!(clean.height, px(32.));
    assert_eq!(clean.button_size, Size::Medium);
    assert_eq!(clean.input_size, Size::Small);

    let compact = ControlMetrics::for_compact(true);
    assert!(compact.compact);
    assert_eq!(compact.height, px(28.));
    assert_eq!(compact.button_size, Size::Small);
    assert_eq!(compact.input_size, Size::Small);
}

#[test]
fn stored_timezone_migrates_legacy_indices_to_iana_zones() {
    // (stored settings, zone the settings carry, zone the clock follows when the override is on)
    for (json, stored) in [
        (
            r#"{"timezone_auto": false, "timezone": 0}"#,
            "Europe/Stockholm",
        ),
        (
            r#"{"timezone_auto": false, "timezone": 2}"#,
            "America/New_York",
        ),
        (r#"{"timezone_auto": false, "timezone": 4}"#, "Asia/Tokyo"),
        (r#"{"timezone_auto": false, "timezone": 600}"#, "UTC"),
        (
            r#"{"timezone_auto": false, "timezone": "Asia/Tokyo"}"#,
            "Asia/Tokyo",
        ),
        (
            r#"{"timezone_auto": false, "timezone": "Mars/Olympus"}"#,
            "UTC",
        ),
        (r#"{"timezone_auto": false}"#, "Europe/Stockholm"),
    ] {
        let settings: Settings = serde_json::from_str(json).expect("settings deserialize");
        assert_eq!(settings.timezone, stored, "{json}");
        assert_eq!(settings.timezone(), Some(stored), "{json}");
    }
    let automatic: Settings = serde_json::from_str(r#"{"timezone": 2}"#).unwrap();
    assert_eq!(automatic.timezone, "America/New_York");
    assert_eq!(automatic.timezone(), None);
}

#[test]
fn corrupted_out_of_bounds_settings_indices_never_panic() {
    let corrupted: Settings = serde_json::from_str(
        r#"{
            "schedule_enabled": true,
            "schedule_days": 999,
            "schedule_start": 42,
            "schedule_end": 1234,
            "notify_level": 77,
            "mobile_different": true,
            "mobile_notify_level": 88,
            "mobile_handoff": 99,
            "language": 500,
            "timezone_auto": false,
            "timezone": 600,
            "zoom": 99,
            "font": 99,
            "huddle_transcription_provider": 99
        }"#,
    )
    .expect("corrupted indices still deserialize");

    assert_eq!(
        corrupted.schedule_summary(),
        "Weekdays, 9:00 AM \u{2013} 6:00 PM"
    );
    assert_eq!(corrupted.spellcheck_language(), None);
    assert_eq!(corrupted.timezone(), Some("UTC"));
    assert_eq!(corrupted.mobile_handoff_secs(), 0);
    assert_eq!(corrupted.notify_level_wire(), "mentions_dms");
    assert_eq!(corrupted.mobile_notify_level_wire(), "mentions_dms");
    assert_eq!(corrupted.schedule_days_wire(), "weekdays");
    assert_eq!(crate::zoom::factor_for_level(corrupted.zoom), 1.0);
    assert_eq!(
        crate::theme::font_family_for(corrupted.font),
        crate::theme::FONT_FAMILIES[crate::theme::DEFAULT_FONT]
    );
    let _ = corrupted.notifications_allowed_now();
    let _ = corrupted.transcription_provider();
}

#[gpui::test]
fn integrity_status_is_isolated_per_workspace(cx: &mut gpui::TestAppContext) {
    use slackless_core::store::{IntegrityMode, IntegrityReport};
    use slackless_core::types::TeamId;

    let (_, cx) = cx.add_window_view(|_, _| gpui::Empty);
    let prefs = cx.update(Preferences::new);
    let t1 = TeamId::from("T_WS_A");
    let t2 = TeamId::from("T_WS_B");
    let ok_report = IntegrityReport {
        ok: true,
        mode: IntegrityMode::Quick,
        problems: Vec::new(),
        elapsed_ms: 4,
    };

    prefs.update(cx, |p, cx| {
        assert_eq!(p.integrity_status(None), (None, false));
        assert_eq!(p.integrity_status(Some(&t1)), (None, false));
        assert_eq!(p.integrity_status(Some(&t2)), (None, false));

        // Running & completing a check for T_WS_A must never bleed into T_WS_B.
        p.set_integrity_status(t1.clone(), None, true, cx);
        assert_eq!(p.integrity_status(Some(&t1)), (None, true));
        assert_eq!(p.integrity_status(Some(&t2)), (None, false));

        p.set_integrity_status(t1.clone(), Some(ok_report.clone()), false, cx);
        assert_eq!(
            p.integrity_status(Some(&t1)),
            (Some(ok_report.clone()), false)
        );
        assert_eq!(p.integrity_status(Some(&t2)), (None, false));

        // A failed check on T_WS_A clears only T_WS_A's report.
        p.set_integrity_status(t2.clone(), Some(ok_report.clone()), false, cx);
        p.set_integrity_status(t1.clone(), None, false, cx);
        assert_eq!(p.integrity_status(Some(&t1)), (None, false));
        assert_eq!(p.integrity_status(Some(&t2)), (Some(ok_report), false));
    });
}

#[test]
fn settings_smart_rules_and_catchup_reminder_serde_round_trip() {
    use slackless_core::rules::{NotificationRule, RuleAction};

    let from_empty: Settings = serde_json::from_str("{}").expect("empty json deserializes");
    assert!(from_empty.smart_notification_rules.is_empty());
    assert!(!from_empty.catchup_reminder_enabled);
    assert_eq!(from_empty.catchup_reminder_time, "09:00");
    assert_eq!(from_empty.catchup_reminder_last_fired_day, None);

    let s = Settings {
        catchup_reminder_enabled: true,
        catchup_reminder_time: "08:30".to_owned(),
        catchup_reminder_last_fired_day: Some("2026-11-26".to_owned()),
        smart_notification_rules: vec![NotificationRule {
            id: "r1".into(),
            name: "SEV-1 page".into(),
            enabled: true,
            action: RuleAction::BreakThroughMute,
            from_users: vec!["@oncall".into()],
            in_channels: vec!["#incidents".into()],
            keywords: vec!["sev-1".into()],
            regex_pattern: Some(r"sev-[01]".into()),
            only_threads: false,
            mentions_me: false,
            semantic_topic: Some("database outage".into()),
            semantic_threshold: Some(0.55),
        }],
        ..Default::default()
    };

    let encoded = serde_json::to_string(&s).expect("serialize settings");
    let decoded: Settings = serde_json::from_str(&encoded).expect("deserialize settings");
    assert!(decoded == s);
}

#[gpui::test]
fn preferences_smart_rule_crud_validation_and_catchup_mark(cx: &mut gpui::TestAppContext) {
    use slackless_core::rules::RuleAction;

    struct PrefsHost(Entity<Preferences>);
    impl Render for PrefsHost {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            self.0.clone()
        }
    }

    cx.update(gpui_kit::init);
    let mut prefs_slot = None;
    let window = cx.add_window(|window, cx| {
        let prefs = Preferences::new(window, cx);
        prefs_slot = Some(prefs.clone());
        PrefsHost(prefs)
    });
    let prefs = prefs_slot.expect("prefs entity");

    window
        .update(cx, |_, window, cx| {
            prefs.update(cx, |prefs, cx| {
                // Empty draft refuses to save.
                prefs.rule_editor.load_rule(None, window, cx);
                assert!(!prefs.save_rule_draft(cx));
                assert!(prefs.settings().smart_notification_rules.is_empty());

                // Invalid regex refuses to save.
                prefs
                    .rule_editor
                    .name
                    .update(cx, |s, cx| s.set_value("Broken regex", window, cx));
                prefs
                    .rule_editor
                    .regex_pattern
                    .update(cx, |s, cx| s.set_value("[unclosed(", window, cx));
                assert!(!prefs.save_rule_draft(cx));

                // Valid rule saves cleanly.
                prefs
                    .rule_editor
                    .name
                    .update(cx, |s, cx| s.set_value("Escalate SEV-1", window, cx));
                prefs
                    .rule_editor
                    .in_channels
                    .update(cx, |s, cx| s.set_value("#incidents", window, cx));
                prefs
                    .rule_editor
                    .keywords
                    .update(cx, |s, cx| s.set_value("sev-1, outage", window, cx));
                prefs
                    .rule_editor
                    .regex_pattern
                    .update(cx, |s, cx| s.set_value(r"sev-[01]", window, cx));
                prefs.rule_editor.action = RuleAction::BreakThroughMute;
                assert!(prefs.save_rule_draft(cx));
                assert_eq!(prefs.settings().smart_notification_rules.len(), 1);
                let id = prefs.settings().smart_notification_rules[0].id.clone();

                // Toggle disable/enable.
                prefs.toggle_rule_enabled(&id, cx);
                assert!(!prefs.settings().smart_notification_rules[0].enabled);
                prefs.toggle_rule_enabled(&id, cx);
                assert!(prefs.settings().smart_notification_rules[0].enabled);

                // Edit existing rule in-place.
                let existing = prefs.settings().smart_notification_rules[0].clone();
                prefs.rule_editor.load_rule(Some(&existing), window, cx);
                prefs.rule_editor.action = RuleAction::Suppress;
                assert!(prefs.save_rule_draft(cx));
                assert_eq!(prefs.settings().smart_notification_rules.len(), 1);
                assert_eq!(
                    prefs.settings().smart_notification_rules[0].action,
                    RuleAction::Suppress
                );

                // Delete rule.
                prefs.delete_rule(&id, cx);
                assert!(prefs.settings().smart_notification_rules.is_empty());

                // Semantic-topic rule refuses to save when local embedding model is not installed,
                // and saves cleanly once the model snapshot reports ready.
                prefs.rule_editor.load_rule(None, window, cx);
                prefs
                    .rule_editor
                    .name
                    .update(cx, |s, cx| s.set_value("DB outage topic", window, cx));
                prefs
                    .rule_editor
                    .semantic_topic
                    .update(cx, |s, cx| s.set_value("database outage", window, cx));
                assert!(
                    !prefs.save_rule_draft(cx),
                    "semantic topic rule must be gated when embedding model is not ready"
                );
                prefs.set_semantic_snapshot(
                    SemanticStorageSnapshot {
                        setup: slackless_core::embeddings::EmbeddingModelStatus {
                            model: slackless_core::embeddings::EmbeddingModel::default(),
                            model_ready: true,
                            model_path: std::path::PathBuf::from("/tmp/mock-model"),
                            disk_bytes: 1_024,
                            dims: 384,
                            download_size_hint: "~23 MB".to_owned(),
                        },
                        stats: slackless_core::store::SemanticIndexStats::default(),
                        embedder_loaded: false,
                    },
                    cx,
                );
                assert!(
                    prefs.save_rule_draft(cx),
                    "semantic topic rule saves once local embedding model is ready"
                );
                assert_eq!(prefs.settings().smart_notification_rules.len(), 1);
                let sem_id = prefs.settings().smart_notification_rules[0].id.clone();
                prefs.delete_rule(&sem_id, cx);

                // Mark daily catchup reminder fired.
                prefs.mark_catchup_reminder_fired("2026-11-26".to_owned(), cx);
                assert_eq!(
                    prefs.settings().catchup_reminder_last_fired_day.as_deref(),
                    Some("2026-11-26")
                );
            });
        })
        .expect("window update");
}

#[test]
fn notification_schedule_overnight_bounds_vip_urgent_and_summary_edge_cases() {
    // 2026-06-12 is Friday (weekday=5), 2026-06-13 is Saturday (6), 2026-06-14 is Sunday (0),
    // 2026-06-15 is Monday (1).
    let local_ts = |y: i64, m: u32, d: u32, h: i64| {
        slackless_core::types::time::days_from_civil(y, m, d) * 86_400 + h * 3_600
    };

    // 1. Overnight weekday schedule 22:00 -> 06:00.
    let overnight = Settings {
        schedule_enabled: true,
        schedule_days: 1, // Weekdays
        schedule_start: 22,
        schedule_end: 6,
        ..Default::default()
    };
    assert!(overnight.notifications_allowed_at(local_ts(2026, 6, 12, 23))); // Fri 23:00
    assert!(
        overnight.notifications_allowed_at(local_ts(2026, 6, 13, 2)),
        "Sat 02:00 belongs to Friday night's active weekday window"
    );
    assert!(!overnight.notifications_allowed_at(local_ts(2026, 6, 14, 23))); // Sun 23:00
    assert!(
        !overnight.notifications_allowed_at(local_ts(2026, 6, 15, 2)),
        "Mon 02:00 belongs to Sunday night's disabled window"
    );
    assert!(overnight.notifications_allowed_at(local_ts(2026, 6, 15, 22))); // Mon 22:00

    // 2. start == end is a 24h window on active days; out-of-bounds indices fall back safely.
    let full_day = Settings {
        schedule_enabled: true,
        schedule_days: 999, // falls back to Weekdays
        schedule_start: 9,
        schedule_end: 9,
        ..Default::default()
    };
    assert!(full_day.notifications_allowed_at(local_ts(2026, 6, 15, 3)));
    assert!(!full_day.notifications_allowed_at(local_ts(2026, 6, 14, 12)));

    let corrupted_hours = Settings {
        schedule_enabled: true,
        schedule_days: 0,
        schedule_start: 99,
        schedule_end: 1234,
        ..Default::default()
    };
    // Falls back to 9..18 instead of permanently silencing notifications.
    assert!(corrupted_hours.notifications_allowed_at(local_ts(2026, 6, 15, 12)));
    assert!(!corrupted_hours.notifications_allowed_at(local_ts(2026, 6, 15, 20)));

    // 3. VIP matching handles `@ space` and non-ASCII case folding.
    let vip = Settings {
        vip_users: "@ ada, @ÅSA\nU999".into(),
        ..Default::default()
    };
    assert!(vip.is_vip("U1", "ada", "Ada"));
    assert!(vip.is_vip("U2", "asa", "åsa"));
    assert!(vip.is_vip("U999", "bot", "Bot"));
    assert!(!vip.is_vip("U3", "bob", "Bob"));

    // 4. Urgent DM breakthrough handles leading whitespace/punctuation and rejects "not urgent".
    let urgent = Settings {
        urgent_dm_override: true,
        ..Default::default()
    };
    assert!(urgent.is_urgent_dm_breakthrough(true, "  urgent! prod is down"));
    assert!(urgent.is_urgent_dm_breakthrough(true, "  urgent please call"));
    assert!(!urgent.is_urgent_dm_breakthrough(true, "not urgent: fyi"));
    assert!(!urgent.is_urgent_dm_breakthrough(false, "urgent: channel msg"));

    // 5. Cross-workspace summary never panics on u32::MAX mention sum.
    let sum =
        format_cross_workspace_summary(&[("A".into(), u32::MAX, true), ("B".into(), 10, true)]);
    assert!(sum.contains("2 workspaces:"));
}

#[gpui::test]
fn set_display_prefs_filters_keywords_by_char_count_and_navigation_dedups_corrupted_order(
    cx: &mut gpui::TestAppContext,
) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::theme::init(cx);
        let s = Settings {
            keywords: "é, 🔥, x, ok, deploy".into(),
            ..Default::default()
        };
        set_display_prefs(&s, cx);
        // Single-char UTF-8 ("é", "🔥") must be filtered out just like single-char ASCII ("x").
        assert!(!matches_highlight_keyword("café", cx));
        assert!(!matches_highlight_keyword("🔥", cx));
        assert!(matches_highlight_keyword("ready to deploy now", cx));
    });

    // Corrupted duplicate/out-of-range nav_order renders cleanly without duplicate element IDs.
    let mut prefs_slot = None;
    let win = cx.add_window(|window, cx| {
        let prefs = Preferences::new(window, cx);
        prefs.update(cx, |p, cx| {
            p.settings.nav_order = [0, 0, 2, 99, 100];
            p.show(Section::Navigation, cx);
        });
        prefs_slot = Some(prefs.clone());
        gpui_kit::base::Root::new(prefs, window, cx)
    });
    let prefs = prefs_slot.unwrap();
    let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        prefs.read_with(cx, |p, _| {
            let mut sorted = p.settings.nav_order;
            sorted.sort();
            assert_eq!(sorted, [0, 1, 2, 3, 4]);
        });
    });
}

#[test]
fn dock_bounce_settings_default_wire_and_parse_match_slack() {
    let mut s = Settings::default();
    assert!(s.bounce_dock);
    assert!(!s.bounce_dock_once);
    assert_eq!(s.mac_ssb_bounce_wire(), "indefinite");

    // Partial JSON written before `bounce_dock_once` existed defaults to continuous bounce.
    let legacy: Settings = serde_json::from_str(r#"{"bounce_dock":true}"#).unwrap();
    assert!(legacy.bounce_dock);
    assert!(!legacy.bounce_dock_once);
    assert_eq!(legacy.mac_ssb_bounce_wire(), "indefinite");

    s.bounce_dock_once = true;
    assert_eq!(s.mac_ssb_bounce_wire(), "once");

    s.bounce_dock = false;
    assert_eq!(s.mac_ssb_bounce_wire(), "");

    for (raw, expect_bounce, expect_once, expect_wire) in [
        ("", false, false, ""),
        ("false", false, false, ""),
        ("none", false, false, ""),
        ("once", true, true, "once"),
        ("ONCE", true, true, "once"),
        ("indefinite", true, false, "indefinite"),
        ("continuous", true, false, "indefinite"),
        ("true", true, false, "indefinite"),
    ] {
        s.apply_mac_ssb_bounce(raw);
        assert_eq!(s.bounce_dock, expect_bounce, "raw={raw:?}");
        assert_eq!(s.bounce_dock_once, expect_once, "raw={raw:?}");
        assert_eq!(s.mac_ssb_bounce_wire(), expect_wire, "raw={raw:?}");
    }
}

#[test]
fn open_links_options_match_browser_choice_mapping() {
    assert_eq!(settings::OPEN_LINKS.len(), settings::BROWSER_CHOICES.len());
    assert_eq!(browser_choice_app(0), None);
    for (ix, &(_, expected)) in settings::BROWSER_CHOICES.iter().enumerate() {
        assert_eq!(browser_choice_app(ix), expected);
    }
    assert_eq!(browser_choice_app(99), None);
}

#[gpui::test]
fn preferences_sections_click_controls_update_settings_and_emit_events(
    cx: &mut gpui::TestAppContext,
) {
    use crate::updater::{ReleaseInfo, UpdateState};
    use slackless_core::huddle::{AudioDeviceInfo, AudioDevices, CameraDeviceInfo};
    use std::cell::RefCell;
    use std::rc::Rc;

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });

    let events: Rc<RefCell<Vec<&'static str>>> = Rc::new(RefCell::new(Vec::new()));
    let events_sub = events.clone();
    let mut prefs_slot = None;
    let win = cx.open_window(
        gpui::size(gpui::px(1100.), gpui::px(3600.)),
        |window, cx| {
            let prefs = Preferences::new(window, cx);
            cx.subscribe(&prefs, move |_, _, ev: &PreferencesEvent, _| {
                let tag = match ev {
                    PreferencesEvent::Changed => "changed",
                    PreferencesEvent::CheckForUpdates => "check_updates",
                    PreferencesEvent::InstallUpdate => "install_update",
                    PreferencesEvent::TestSpeaker(_) => "test_speaker",
                    PreferencesEvent::CompactStorage => "compact",
                    PreferencesEvent::ClearMediaCache => "clear_cache",
                    PreferencesEvent::ExportNetLog => "net_log",
                    PreferencesEvent::OpenStorageDialog => "open_storage",
                    PreferencesEvent::StartWorkspaceBackfill => "start_backfill",
                    PreferencesEvent::PauseBackfill => "pause_backfill",
                    PreferencesEvent::ResumeBackfill => "resume_backfill",
                };
                events_sub.borrow_mut().push(tag);
            })
            .detach();
            prefs_slot = Some(prefs.clone());
            gpui_kit::base::Root::new(prefs, window, cx)
        },
    );
    let prefs = prefs_slot.expect("mounted Preferences");
    let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);
    let no_mod = gpui::Modifiers::default();

    // 1. Appearance: renders theme/palette/custom controls; clicking a checkbox flips the setting & emits Changed.
    let before_gradient = vcx.update(|window, cx| {
        prefs.update(cx, |p, cx| {
            p.settings.mode = AppearanceMode::Light;
            p.settings.palette = crate::theme::Palette::Custom {
                sidebar: 1,
                accent: 2,
            };
            p.show(Section::Appearance, cx);
        });
        let _ = window.draw(cx);
        prefs.read(cx).settings().window_gradient
    });
    let grad_pt = vcx
        .debug_bounds("appearance-gradient")
        .expect("Window gradient checkbox must render in Appearance")
        .center();
    vcx.simulate_click(grad_pt, no_mod);
    vcx.run_until_parked();
    vcx.update(|_, cx| {
        assert_eq!(
            prefs.read(cx).settings().window_gradient,
            !before_gradient,
            "clicking appearance-gradient must toggle window_gradient"
        );
        assert!(events.borrow().contains(&"changed"));
    });

    // 2. Audio & video: seed audio/camera devices, click System default mic -> clears input & emits Changed.
    vcx.update(|window, cx| {
        prefs.update(cx, |p, cx| {
            p.settings.huddle_input_device = Some("Studio Mic".into());
            p.audio_devices = AudioDevices {
                inputs: vec![AudioDeviceInfo {
                    name: "Studio Mic".into(),
                    is_default: true,
                }],
                outputs: vec![AudioDeviceInfo {
                    name: "Desk Speakers".into(),
                    is_default: true,
                }],
            };
            p.cameras = vec![CameraDeviceInfo {
                index: 0,
                name: "FaceTime HD".into(),
            }];
            p.show(Section::AudioVideo, cx);
        });
        let _ = window.draw(cx);
    });
    let default_mic_pt = vcx
        .debug_bounds("prefs-mic-default")
        .expect("System default mic button rendered")
        .center();
    vcx.simulate_click(default_mic_pt, no_mod);
    vcx.run_until_parked();
    vcx.update(|_, cx| {
        assert_eq!(prefs.read(cx).settings().huddle_input_device, None);
        assert!(events.borrow().contains(&"changed"));
    });

    // 3. Notifications: enable custom schedule, toggle schedule day chip, add/save/toggle/delete a smart rule.
    vcx.update(|window, cx| {
        prefs.update(cx, |p, cx| {
            p.settings.schedule_enabled = true;
            p.settings.schedule_days = 2; // Custom days
            p.settings.catchup_reminder_enabled = true;
            p.show(Section::Notifications, cx);
        });
        let _ = window.draw(cx);
    });
    let day0_before = vcx.read(|cx| prefs.read(cx).settings().schedule_custom_days[0]);
    let day0_pt = vcx
        .debug_bounds("schedule-day-chip-0")
        .expect("schedule day chip 0 rendered")
        .center();
    vcx.simulate_click(day0_pt, no_mod);
    vcx.run_until_parked();
    assert_eq!(
        vcx.read(|cx| prefs.read(cx).settings().schedule_custom_days[0]),
        !day0_before,
        "clicking schedule-day-chip-0 must toggle custom schedule day 0"
    );

    let add_rule_pt = vcx
        .debug_bounds("smart-rule-add")
        .expect("Add rule button rendered")
        .center();
    vcx.simulate_click(add_rule_pt, no_mod);
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        prefs.update(cx, |p, cx| {
            p.rule_editor
                .name
                .update(cx, |inp, cx| inp.set_value("Pager alerts", window, cx));
            p.rule_editor
                .keywords
                .update(cx, |inp, cx| inp.set_value("sev1, outage", window, cx));
        });
        let _ = window.draw(cx);
        assert!(
            prefs.read(cx).rule_editor.open,
            "clicking Add rule must open smart rule editor"
        );
    });
    let save_rule_pt = vcx
        .debug_bounds("smart-rule-save")
        .expect("Save rule button rendered")
        .center();
    vcx.simulate_click(save_rule_pt, no_mod);
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(!prefs.read(cx).rule_editor.open);
        assert_eq!(prefs.read(cx).settings().smart_notification_rules.len(), 1);
        assert!(prefs.read(cx).settings().smart_notification_rules[0].enabled);
    });
    let toggle_rule_pt = vcx
        .debug_bounds("smart-rule-toggle-0")
        .expect("smart rule toggle rendered")
        .center();
    vcx.simulate_click(toggle_rule_pt, no_mod);
    vcx.run_until_parked();
    assert!(!vcx.read(|cx| prefs.read(cx).settings().smart_notification_rules[0].enabled));
    let del_rule_pt = vcx
        .debug_bounds("smart-rule-delete-0")
        .expect("smart rule delete button rendered")
        .center();
    vcx.simulate_click(del_rule_pt, no_mod);
    vcx.run_until_parked();
    assert!(vcx.read(|cx| {
        prefs
            .read(cx)
            .settings()
            .smart_notification_rules
            .is_empty()
    }));

    // 4. Table-driven toggle across every general section: click a real checkbox and assert the
    //    corresponding Settings field flips and PreferencesEvent::Changed is emitted.
    type SettingFlag = fn(&Settings) -> bool;
    let toggle_cases: &[(Section, &str, SettingFlag)] = &[
        (Section::Home, "home-unreads", |s| s.unreads_section),
        (Section::Navigation, "nav-dms", |s| s.show_dms),
        (Section::Accessibility, "a11y-motion", |s| s.reduce_motion),
        (Section::Messages, "msg-clock-24h", |s| s.clock_24h),
        (Section::Language, "spellcheck", |s| s.spellcheck),
        (Section::MarkAsRead, "mark-confirm", |s| s.confirm_mark_all),
    ];
    for &(section, checkbox_id, read_flag) in toggle_cases {
        let before = vcx.update(|window, cx| {
            events.borrow_mut().clear();
            prefs.update(cx, |p, cx| p.show(section, cx));
            let _ = window.draw(cx);
            read_flag(prefs.read(cx).settings())
        });
        let pt = vcx
            .debug_bounds(checkbox_id)
            .unwrap_or_else(|| panic!("checkbox {checkbox_id:?} must render"))
            .center();
        vcx.simulate_click(pt, no_mod);
        vcx.run_until_parked();
        vcx.update(|_, cx| {
            assert_eq!(
                read_flag(prefs.read(cx).settings()),
                !before,
                "clicking {checkbox_id:?} must toggle its setting"
            );
            assert!(
                events.borrow().contains(&"changed"),
                "clicking {checkbox_id:?} must emit PreferencesEvent::Changed"
            );
        });
    }

    // 5. Advanced + Updates states: Idle, Available, Downloading, UpToDate, Error.
    let release = ReleaseInfo {
        version: "9.9.9".into(),
        notes: vec!["Faster search".into()],
        html_url: "https://github.com/ankarhem/slackless/releases/tag/v9.9.9".into(),
        asset_name: "Slackless-9.9.9-arm64.tar.gz".into(),
        download_url: "https://example.invalid/Slackless.tar.gz".into(),
        sha256_url: Some("https://example.invalid/SHA256SUMS".into()),
        is_prerelease: false,
    };
    let update_cases: &[(UpdateState, &str)] = &[
        (UpdateState::Idle, "adv-upd-check"),
        (UpdateState::Available(release), "adv-upd-download"),
        (
            UpdateState::Downloading("42%".into()),
            "adv-upd-downloading",
        ),
        (UpdateState::UpToDate, "adv-upd-check-again"),
        (UpdateState::Error("timeout".into()), "adv-upd-retry"),
    ];
    for (upd_state, expected_btn) in update_cases {
        vcx.update(|window, cx| {
            prefs.update(cx, |p, cx| {
                p.update_state = upd_state.clone();
                p.show(Section::Advanced, cx);
            });
            let _ = window.draw(cx);
        });
        assert!(
            vcx.debug_bounds(expected_btn).is_some(),
            "expected button {expected_btn:?} for update state {upd_state:?}"
        );
    }

    // Clicking Check for updates emits PreferencesEvent::CheckForUpdates.
    vcx.update(|window, cx| {
        prefs.update(cx, |p, cx| {
            p.update_state = UpdateState::Idle;
            p.show(Section::Advanced, cx);
        });
        let _ = window.draw(cx);
    });
    let check_pt = vcx
        .debug_bounds("adv-upd-check")
        .expect("Check for updates button")
        .center();
    vcx.simulate_click(check_pt, no_mod);
    vcx.run_until_parked();
    assert!(events.borrow().contains(&"check_updates"));

    // 6. Advanced storage & backfill button states: Idle -> Start, Running -> Pause, Paused -> Resume,
    //    plus OpenStorageDialog, CompactStorage, ClearMediaCache, and AI provider switching.
    let adv_events: std::rc::Rc<std::cell::RefCell<Vec<&'static str>>> =
        std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let adv_ref = adv_events.clone();
    vcx.update(|_, cx| {
        cx.subscribe(&prefs, move |_, ev: &PreferencesEvent, _| match ev {
            PreferencesEvent::OpenStorageDialog => adv_ref.borrow_mut().push("open_storage"),
            PreferencesEvent::StartWorkspaceBackfill => adv_ref.borrow_mut().push("bf_start"),
            PreferencesEvent::PauseBackfill => adv_ref.borrow_mut().push("bf_pause"),
            PreferencesEvent::ResumeBackfill => adv_ref.borrow_mut().push("bf_resume"),
            PreferencesEvent::CompactStorage => adv_ref.borrow_mut().push("compact"),
            PreferencesEvent::ClearMediaCache => adv_ref.borrow_mut().push("prune"),
            _ => {}
        })
        .detach();
    });

    let bf_cases = [
        (
            slackless_core::BackfillStatus::Idle,
            false,
            "adv-backfill-start",
            "adv-backfill-pause",
            "bf_start",
        ),
        (
            slackless_core::BackfillStatus::Running,
            false,
            "adv-backfill-pause",
            "adv-backfill-resume",
            "bf_pause",
        ),
        (
            slackless_core::BackfillStatus::Idle,
            true,
            "adv-backfill-resume",
            "adv-backfill-start",
            "bf_resume",
        ),
    ];
    for (status, paused, must_show, must_hide, expected_ev) in bf_cases {
        vcx.update(|window, cx| {
            prefs.update(cx, |p, cx| {
                p.storage_stats = Some(StorageInfo {
                    db_bytes: 512_000,
                    wal_bytes: 4_096,
                    freelist_bytes: 1_024,
                    media_cache_bytes: 128_000,
                    messages: 420,
                    revisions: 12,
                    conversations: 14,
                    users: 28,
                    offline_queued: 3,
                });
                p.backfill_progress = Some(slackless_core::WorkspaceBackfillProgress {
                    status,
                    paused,
                    total_channels: 10,
                    completed_channels: 4,
                    messages_stored: 420,
                    replies_stored: 30,
                    ..Default::default()
                });
                p.show(Section::Advanced, cx);
            });
            let _ = window.draw(cx);
        });
        assert!(
            vcx.debug_bounds(must_hide).is_none(),
            "backfill state ({status:?}, paused={paused}) must hide {must_hide}"
        );
        let btn = vcx
            .debug_bounds(must_show)
            .unwrap_or_else(|| panic!("expected {must_show} button"))
            .center();
        vcx.simulate_click(btn, no_mod);
        vcx.run_until_parked();
        assert!(
            adv_events.borrow().contains(&expected_ev),
            "clicking {must_show} must emit {expected_ev}; got {:?}",
            *adv_events.borrow()
        );
    }

    for (sel, expected_ev) in [
        ("adv-open-storage", "open_storage"),
        ("adv-compact-db", "compact"),
        ("adv-prune-media", "prune"),
    ] {
        let pt = vcx
            .debug_bounds(sel)
            .unwrap_or_else(|| panic!("button {sel} must render"))
            .center();
        vcx.simulate_click(pt, no_mod);
        vcx.run_until_parked();
        assert!(adv_events.borrow().contains(&expected_ev));
    }

    // 7. Extra update states (Checking, cached available_update on Idle -> click InstallUpdate),
    //    AI summary provider switching + status card states, and AudioVideo speaker device selection.
    let beta_rel = ReleaseInfo {
        version: "9.9.10-beta.1".into(),
        notes: vec!["Beta feature".into()],
        html_url: "https://github.com/ankarhem/slackless/releases/tag/v9.9.10-beta.1".into(),
        asset_name: "Slackless-9.9.10-beta.1-arm64.tar.gz".into(),
        download_url: "https://example.invalid/beta.tar.gz".into(),
        sha256_url: None,
        is_prerelease: true,
    };
    vcx.update(|window, cx| {
        prefs.update(cx, |p, cx| {
            p.update_state = UpdateState::Checking;
            p.show(Section::Advanced, cx);
        });
        let _ = window.draw(cx);
    });
    assert!(vcx.debug_bounds("adv-upd-checking").is_some());

    vcx.update(|window, cx| {
        prefs.update(cx, |p, cx| {
            p.update_state = UpdateState::Idle;
            p.available_update = Some(beta_rel.clone());
            p.ai_test_running = true;
            p.ai_key_status_note = Some("Key saved".into());
            p.show(Section::Advanced, cx);
        });
        let _ = window.draw(cx);
    });
    let cached_dl = vcx
        .debug_bounds("adv-upd-download-cached")
        .expect("cached update download button")
        .center();
    vcx.simulate_click(cached_dl, no_mod);
    vcx.run_until_parked();
    assert!(events.borrow().contains(&"install_update"));

    // AI provider switch updates provider + default base URL/model and renders ok/err test status.
    for (ok, msg) in [
        (true, "Connected in 120ms"),
        (false, "HTTP 401 unauthorized"),
    ] {
        vcx.update(|window, cx| {
            prefs.update(cx, |p, cx| {
                p.ai_test_running = false;
                p.ai_test_status = Some((ok, msg.into()));
                p.show(Section::Advanced, cx);
            });
            let _ = window.draw(cx);
        });
    }
    let openai_pt = vcx
        .debug_bounds("adv-ai-provider-openai")
        .expect("OpenAI provider button")
        .center();
    vcx.simulate_click(openai_pt, no_mod);
    vcx.run_until_parked();
    assert_eq!(
        prefs.read_with(&vcx, |p, _| p.settings().ai_summary.provider),
        slackless_core::summarize::AiProvider::OpenAi
    );

    // AudioVideo section speaker selection updates huddle_output_device without probing hardware.
    vcx.update(|window, cx| {
        prefs.update(cx, |p, cx| {
            p.audio_devices = slackless_core::huddle::AudioDevices {
                inputs: vec![slackless_core::huddle::AudioDeviceInfo {
                    name: "USB Mic".into(),
                    is_default: true,
                }],
                outputs: vec![slackless_core::huddle::AudioDeviceInfo {
                    name: "Studio Monitors".into(),
                    is_default: false,
                }],
            };
            p.show(Section::AudioVideo, cx);
        });
        let _ = window.draw(cx);
    });
    let spk0 = vcx
        .debug_bounds("prefs-spk-0")
        .expect("speaker device chip")
        .center();
    vcx.simulate_click(spk0, no_mod);
    vcx.run_until_parked();
    assert_eq!(
        prefs.read_with(&vcx, |p, _| p.settings().huddle_output_device.clone()),
        Some("Studio Monitors".to_owned())
    );
    let spk_def = vcx
        .debug_bounds("prefs-spk-default")
        .expect("system default speaker chip")
        .center();
    vcx.simulate_click(spk_def, no_mod);
    vcx.run_until_parked();
    assert_eq!(
        prefs.read_with(&vcx, |p, _| p.settings().huddle_output_device.clone()),
        None
    );
}

#[gpui::test]
fn preferences_smart_rules_editor_actions_thresholds_and_toggle_work(
    cx: &mut gpui::TestAppContext,
) {
    use gpui::Modifiers;
    use slackless_core::rules::{NotificationRule, RuleAction};

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });

    let prefs_slot = std::rc::Rc::new(std::cell::RefCell::new(None));
    let slot_in = prefs_slot.clone();
    let win = cx.open_window(
        gpui::size(gpui::px(900.), gpui::px(3400.)),
        move |window, cx| {
            let p = Preferences::new(window, cx);
            *slot_in.borrow_mut() = Some(p.clone());
            gpui_kit::base::Root::new(p, window, cx)
        },
    );
    let prefs = prefs_slot.borrow_mut().take().expect("Preferences");
    let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);

    // Seed 1 smart notification rule + open the inline rule editor with a semantic topic & score.
    vcx.update(|window, cx| {
        prefs.update(cx, |p, cx| {
            let mut s = p.settings().clone();
            s.smart_notification_rules = vec![NotificationRule {
                id: "rule-1".into(),
                name: "Prod incidents".into(),
                enabled: true,
                action: RuleAction::BreakThroughMute,
                keywords: vec!["outage".into()],
                ..Default::default()
            }];
            p.load_settings(s, window, cx);
            p.rule_editor.open = true;
            p.rule_editor.action = RuleAction::BreakThroughMute;
            p.rule_editor
                .semantic_topic
                .update(cx, |ta, cx| ta.set_value("production outage", window, cx));
            p.rule_editor
                .test_message
                .update(cx, |ta, cx| ta.set_value("prod API outage", window, cx));
            p.rule_editor.semantic_test_cache = Some((
                "prod API outage".into(),
                "production outage".into(),
                Some(0.88),
            ));
            p.show(Section::Notifications, cx);
        });
        let _ = window.draw(cx);
    });

    // 1. Toggle rule 0 enabled -> flips enabled to false.
    let tog_pt = vcx
        .debug_bounds("smart-rule-toggle-0")
        .expect("smart-rule-toggle-0")
        .center();
    vcx.simulate_click(tog_pt, Modifiers::default());
    vcx.run_until_parked();
    assert!(
        !prefs.read_with(&vcx, |p, _| p.settings().smart_notification_rules[0]
            .enabled),
        "clicking smart-rule-toggle-0 must disable rule 0"
    );

    // 2. Click action chip 1 (PriorityHighlight) and semantic threshold chip 1.
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    let act1 = vcx
        .debug_bounds("rule-action-chip-1")
        .expect("rule-action-chip-1")
        .center();
    vcx.simulate_click(act1, Modifiers::default());
    let th1 = vcx
        .debug_bounds("rule-sem-thresh-1")
        .expect("rule-sem-thresh-1")
        .center();
    vcx.simulate_click(th1, Modifiers::default());
    vcx.run_until_parked();
    vcx.read(|cx| {
        let p = prefs.read(cx);
        assert_eq!(p.rule_editor.action, RuleAction::ALL[1]);
        assert_eq!(p.rule_editor.semantic_threshold_idx, 1);
    });
}

#[gpui::test]
fn preferences_inputs_and_advanced_actions_update_settings_and_emit_events(
    cx: &mut gpui::TestAppContext,
) {
    use gpui::Modifiers;
    use std::cell::RefCell;
    use std::rc::Rc;

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });

    let events: Rc<RefCell<Vec<&'static str>>> = Rc::new(RefCell::new(Vec::new()));
    let ev_sub = events.clone();
    let prefs_slot: Rc<RefCell<Option<Entity<Preferences>>>> = Rc::new(RefCell::new(None));
    let slot_in = prefs_slot.clone();
    let win = cx.open_window(
        gpui::size(gpui::px(1100.), gpui::px(3600.)),
        move |window, cx| {
            let p = Preferences::new(window, cx);
            cx.subscribe(&p, move |_, _, ev: &PreferencesEvent, _| {
                let tag = match ev {
                    PreferencesEvent::Changed => "changed",
                    PreferencesEvent::CheckForUpdates => "check_updates",
                    PreferencesEvent::InstallUpdate => "install_update",
                    _ => "other",
                };
                ev_sub.borrow_mut().push(tag);
            })
            .detach();
            *slot_in.borrow_mut() = Some(p.clone());
            gpui_kit::base::Root::new(p, window, cx)
        },
    );
    let prefs = prefs_slot.borrow_mut().take().expect("Preferences");
    let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);

    let (catchup_in, excl_in, proto_in, proxy_in, ai_url_in, ai_model_in, qr0_in, rule_name_in) =
        vcx.update(|_, cx| {
            let p = prefs.read(cx);
            (
                p.catchup_time_input.clone(),
                p.excluded_channels.clone(),
                p.protocol_allowlist_input.clone(),
                p.proxy_input.clone(),
                p.ai_base_url_input.clone(),
                p.ai_model_input.clone(),
                p.quick_reaction_inputs[0].clone(),
                p.rule_editor.name.clone(),
            )
        });
    vcx.update(|window, cx| {
        use gpui_kit::component::input::InputEvent;
        prefs.update(cx, |p, _| {
            p.ai_test_status = Some((true, "previous".into()));
        });
        excl_in.update(cx, |s, cx| {
            s.set_value("#noisy, #bots", window, cx);
            cx.emit(InputEvent::Change);
        });
        for (field, val) in [
            (&catchup_in, "09:30"),
            (&proto_in, "  zoommtg, figma  "),
            (&proxy_in, "http://127.0.0.1:8080"),
            (&ai_url_in, "http://localhost:11434/v1"),
            (&ai_model_in, "qwen3:8b"),
            (&qr0_in, ":fire:"),
            (&rule_name_in, "VIP rule"),
        ] {
            field.update(cx, |s, cx| {
                s.set_value(val, window, cx);
                cx.emit(InputEvent::Change);
            });
        }
    });
    vcx.run_until_parked();
    vcx.read(|cx| {
        let p = prefs.read(cx);
        assert_eq!(p.settings().catchup_reminder_time, "09:30");
        assert_eq!(p.settings().excluded_channels, "#noisy, #bots");
        assert_eq!(p.settings().protocol_allowlist, "zoommtg, figma");
        assert_eq!(p.settings().proxy_url, "http://127.0.0.1:8080");
        assert_eq!(
            p.settings().ai_summary.base_url,
            "http://localhost:11434/v1"
        );
        assert_eq!(p.settings().ai_summary.model, "qwen3:8b");
        assert_eq!(p.settings().quick_reaction_emojis[0], "fire");
        assert!(p.ai_test_status.is_none());
    });
    assert!(
        events.borrow().iter().filter(|e| **e == "changed").count() >= 7,
        "text input updates must emit Changed events; got {:?}",
        events.borrow()
    );

    let sample_release = crate::updater::ReleaseInfo {
        version: "2099.01.01-1".into(),
        html_url: "https://example.invalid/rel".into(),
        download_url: "https://example.invalid/app.tar.gz".into(),
        asset_name: "Slackless.tar.gz".into(),
        sha256_url: None,
        notes: vec!["Faster search".into()],
        is_prerelease: false,
    };
    for (state, cached, sel, click_ev) in [
        (
            crate::updater::UpdateState::Available(sample_release.clone()),
            None,
            "adv-upd-download",
            "install_update",
        ),
        (
            crate::updater::UpdateState::Idle,
            Some(sample_release),
            "adv-upd-download-cached",
            "install_update",
        ),
        (
            crate::updater::UpdateState::UpToDate,
            None,
            "adv-upd-check-again",
            "check_updates",
        ),
        (
            crate::updater::UpdateState::Error("offline".into()),
            None,
            "adv-upd-retry",
            "check_updates",
        ),
    ] {
        events.borrow_mut().clear();
        vcx.update(|window, cx| {
            prefs.update(cx, |p, cx| {
                p.show(Section::Advanced, cx);
                p.set_update_state(state, cached, cx);
            });
            let _ = window.draw(cx);
        });
        let pt = vcx
            .debug_bounds(sel)
            .unwrap_or_else(|| panic!("update control {sel} must render"))
            .center();
        vcx.simulate_click(pt, Modifiers::default());
        vcx.run_until_parked();
        assert_eq!(events.borrow().as_slice(), &[click_ev]);
    }
}

#[gpui::test]
fn preferences_window_close_action_stops_mic_probe_and_removes_window(
    cx: &mut gpui::TestAppContext,
) {
    use gpui_kit::gpui::Focusable as _;
    use std::cell::RefCell;
    use std::rc::Rc;

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });

    let prefs_slot: Rc<RefCell<Option<Entity<Preferences>>>> = Rc::new(RefCell::new(None));
    let win_slot: Rc<RefCell<Option<Entity<window::PreferencesWindow>>>> =
        Rc::new(RefCell::new(None));
    let prefs_in = prefs_slot.clone();
    let win_in = win_slot.clone();
    let handle = cx.open_window(
        gpui::size(gpui::px(920.), gpui::px(640.)),
        move |window, cx| {
            let prefs = Preferences::new(window, cx);
            let prefs_win = cx.new(|cx| window::PreferencesWindow::new(prefs.clone(), window, cx));
            *prefs_in.borrow_mut() = Some(prefs);
            *win_in.borrow_mut() = Some(prefs_win.clone());
            gpui_kit::base::Root::new(prefs_win, window, cx)
        },
    );
    let prefs = prefs_slot.borrow_mut().take().expect("Preferences entity");
    let prefs_win = win_slot
        .borrow_mut()
        .take()
        .expect("PreferencesWindow entity");
    let win_any: gpui::AnyWindowHandle = handle.into();
    let mut vcx = gpui_kit::VisualTestContext::from_window(win_any, cx);

    let (before_audio_gen, before_cam_gen) = vcx.update(|window, cx| {
        assert_eq!(
            window.focused(cx),
            Some(prefs_win.read(cx).focus_handle(cx)),
            "PreferencesWindow must focus its FocusHandle on open"
        );
        prefs.update(cx, |p, _| {
            p.audio_loading = true;
            p.mic_level = 0.65;
            p.camera_preview_on = true;
        });
        let _ = window.draw(cx);
        let p = prefs.read(cx);
        (p.audio_probe_gen, p.camera_probe_gen)
    });

    assert!(
        vcx.update(|_, cx| cx.windows().contains(&win_any)),
        "PreferencesWindow must be open before CloseWindow"
    );

    vcx.dispatch_action(crate::menu_bar::CloseWindow);
    vcx.run_until_parked();
    drop(vcx);

    assert!(
        !cx.update(|cx| cx.windows()).contains(&win_any),
        "CloseWindow dispatched via PreferencesWindow FocusHandle must close the window"
    );
    cx.read(|cx| {
        let p = prefs.read(cx);
        assert_eq!(
            p.audio_probe_gen,
            before_audio_gen.wrapping_add(1),
            "CloseWindow must invoke stop_mic_probe and bump audio_probe_gen"
        );
        assert!(!p.audio_loading, "stop_mic_probe must clear audio_loading");
        assert_eq!(p.mic_level, 0.0, "stop_mic_probe must reset mic_level");
        assert_eq!(
            p.camera_probe_gen,
            before_cam_gen.wrapping_add(1),
            "stop_mic_probe must also stop camera preview"
        );
        assert!(
            !p.camera_preview_on,
            "stop_mic_probe must clear camera_preview_on"
        );
    });
}

#[gpui::test]
fn audio_video_stt_setup_uses_cached_snapshot_and_refreshes_async_on_provider_change(
    cx: &mut gpui::TestAppContext,
) {
    use slackless_core::huddle::{ProviderSetupStatus, TranscriptionProvider};
    use std::cell::RefCell;
    use std::path::PathBuf;
    use std::rc::Rc;

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });

    let prefs_slot: Rc<RefCell<Option<Entity<Preferences>>>> = Rc::new(RefCell::new(None));
    let slot_in = prefs_slot.clone();
    let win = cx.open_window(
        gpui::size(gpui::px(1000.), gpui::px(1800.)),
        move |window, cx| {
            let p = Preferences::new(window, cx);
            *slot_in.borrow_mut() = Some(p.clone());
            gpui_kit::base::Root::new(p, window, cx)
        },
    );
    let prefs = prefs_slot.borrow_mut().take().expect("Preferences");
    let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);

    // 1. Seed a synthetic cached snapshot for Parakeet and render without triggering disk probing.
    let seeded = ProviderSetupStatus {
        provider: TranscriptionProvider::ParakeetV3,
        model_ready: true,
        binary_ready: true,
        model_path: PathBuf::from("/tmp/synthetic-parakeet"),
        disk_bytes: 123_456,
        download_size_hint: "~640 MB",
        binary_path: Some(PathBuf::from("/tmp/libonnxruntime.dylib")),
    };
    let seeded_clone = seeded.clone();
    vcx.update(|window, cx| {
        prefs.update(cx, |p, cx| {
            p.section = Section::AudioVideo;
            p.settings.huddle_transcription_provider = 1;
            p.stt_probed_provider = Some(TranscriptionProvider::ParakeetV3);
            p.stt_setup_snapshot = Some(seeded_clone);
            cx.notify();
        });
        let _ = window.draw(cx);
    });
    assert!(
        vcx.debug_bounds("prefs-stt-status-card").is_some(),
        "cached STT status card must render"
    );
    assert!(
        vcx.debug_bounds("prefs-stt-delete").is_some(),
        "cached model_ready snapshot must render Remove model button without re-probing disk"
    );
    vcx.read(|cx| {
        assert_eq!(
            prefs.read(cx).stt_setup_snapshot.as_ref(),
            Some(&seeded),
            "render must read cached stt_setup_snapshot rather than synchronously probing disk"
        );
    });

    // 2. Switching provider bumps generation, clears mismatched cache, and refreshes asynchronously.
    let gen_before = vcx.read(|cx| prefs.read(cx).stt_setup_gen);
    vcx.update(|_, cx| {
        prefs.update(cx, |p, cx| p.set_transcription_provider(2, cx));
    });
    vcx.read(|cx| {
        let p = prefs.read(cx);
        assert!(
            p.stt_setup_gen > gen_before,
            "provider change must advance stt_setup_gen"
        );
        assert!(
            p.stt_setup_snapshot
                .as_ref()
                .is_none_or(|s| s.provider == TranscriptionProvider::WhisperTurbo),
            "provider change must drop stale Parakeet snapshot immediately"
        );
    });
    vcx.run_until_parked();
    vcx.read(|cx| {
        let p = prefs.read(cx);
        assert_eq!(
            p.stt_setup_snapshot.as_ref().map(|s| s.provider),
            Some(TranscriptionProvider::WhisperTurbo),
            "background probe must populate stt_setup_snapshot for newly selected provider"
        );
    });

    // 3. on_reopen refreshes asynchronously when on AudioVideo; switching to SlackBuiltIn clears snapshot.
    let gen_reopen = vcx.read(|cx| prefs.read(cx).stt_setup_gen);
    vcx.update(|_, cx| {
        prefs.update(cx, |p, cx| p.on_reopen(cx));
    });
    assert!(vcx.read(|cx| prefs.read(cx).stt_setup_gen) > gen_reopen);
    vcx.run_until_parked();

    vcx.update(|_, cx| {
        prefs.update(cx, |p, cx| p.set_transcription_provider(0, cx));
    });
    vcx.run_until_parked();
    vcx.read(|cx| {
        assert!(
            prefs.read(cx).stt_setup_snapshot.is_none(),
            "SlackBuiltIn needs no local setup snapshot"
        );
    });
}

#[gpui::test]
fn language_manual_timezone_pick_disables_automatic_and_updates_effective_timezone(
    cx: &mut gpui::TestAppContext,
) {
    use gpui_kit::gpui::{Modifiers, point};
    use std::cell::RefCell;
    use std::rc::Rc;

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });

    let prefs_slot: Rc<RefCell<Option<Entity<Preferences>>>> = Rc::new(RefCell::new(None));
    let slot_in = prefs_slot.clone();
    let win = cx.open_window(
        gpui::size(gpui::px(1000.), gpui::px(900.)),
        move |window, cx| {
            let p = Preferences::new(window, cx);
            *slot_in.borrow_mut() = Some(p.clone());
            gpui_kit::base::Root::new(p, window, cx)
        },
    );
    let prefs = prefs_slot.borrow_mut().take().expect("Preferences");
    let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);

    // Defaults start with timezone_auto == true (effective timezone() == None).
    vcx.update(|window, cx| {
        prefs.update(cx, |p, cx| {
            assert!(p.settings().timezone_auto);
            assert_eq!(p.settings().timezone(), None);
            p.settings.timezone = "UTC".to_owned();
            p.show(Section::Language, cx);
        });
        let _ = window.draw(cx);
    });

    // Click the time zone dropdown trigger to expand the manual options.
    let tz_bounds = vcx
        .debug_bounds("tz-select")
        .expect("time zone select must render");
    vcx.simulate_click(tz_bounds.center(), Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        assert_eq!(prefs.read(cx).open_select, Some("tz"));
        let _ = window.draw(cx);
    });

    // Click the first manual option ("Europe/Stockholm") below the trigger.
    let opt0_pt = point(tz_bounds.center().x, tz_bounds.bottom() + px(22.));
    vcx.simulate_click(opt0_pt, Modifiers::default());
    vcx.run_until_parked();

    vcx.read(|cx| {
        let p = prefs.read(cx);
        assert_eq!(p.open_select, None, "picking a time zone closes the menu");
        assert!(
            !p.settings().timezone_auto,
            "picking a manual time zone must turn off timezone_auto"
        );
        assert_eq!(
            p.settings().timezone(),
            Some("Europe/Stockholm"),
            "effective settings.timezone() must reflect the newly picked manual zone"
        );
    });
}

#[gpui::test]
fn appearance_custom_hex_inputs_notify_and_update_preview_swatches(cx: &mut gpui::TestAppContext) {
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });

    let prefs_slot: Rc<RefCell<Option<Entity<Preferences>>>> = Rc::new(RefCell::new(None));
    let slot_in = prefs_slot.clone();
    let notifies = Rc::new(Cell::new(0usize));
    let notifies_obs = notifies.clone();
    let win = cx.open_window(
        gpui::size(gpui::px(1100.), gpui::px(2400.)),
        move |window, cx| {
            let p = Preferences::new(window, cx);
            cx.observe(&p, move |_, _, _| {
                notifies_obs.set(notifies_obs.get() + 1);
            })
            .detach();
            *slot_in.borrow_mut() = Some(p.clone());
            gpui_kit::base::Root::new(p, window, cx)
        },
    );
    let prefs = prefs_slot.borrow_mut().take().expect("Preferences");
    let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);

    let (sb_input, ac_input) = vcx.update(|window, cx| {
        prefs.update(cx, |p, cx| p.show(Section::Appearance, cx));
        let _ = window.draw(cx);
        let p = prefs.read(cx);
        (p.custom_sidebar_hex.clone(), p.custom_accent_hex.clone())
    });
    assert!(vcx.debug_bounds("custom-sidebar-hex-swatch").is_some());
    assert!(vcx.debug_bounds("custom-accent-hex-swatch").is_some());

    for (field, selector, bad, good) in [
        (&sb_input, "custom-sidebar-hex-swatch", "#ZZZ", "#224466"),
        (&ac_input, "custom-accent-hex-swatch", "nope", "#11AA55"),
    ] {
        let before = notifies.get();
        vcx.update(|window, cx| {
            field.update(cx, |s, cx| {
                s.set_value(bad, window, cx);
                cx.emit(InputEvent::Change);
            });
        });
        vcx.run_until_parked();
        assert!(
            notifies.get() > before,
            "typing in {selector} input must notify Preferences"
        );
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        assert!(
            vcx.debug_bounds(selector).is_none(),
            "invalid hex must hide live preview swatch {selector}"
        );

        let before_valid = notifies.get();
        vcx.update(|window, cx| {
            field.update(cx, |s, cx| {
                s.set_value(good, window, cx);
                cx.emit(InputEvent::Change);
            });
        });
        vcx.run_until_parked();
        assert!(
            notifies.get() > before_valid,
            "typing valid hex in {selector} input must notify Preferences"
        );
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        assert!(
            vcx.debug_bounds(selector).is_some(),
            "valid hex must restore live preview swatch {selector}"
        );
    }
}

#[gpui::test]
fn advanced_ai_connection_test_ignores_stale_completions_after_edits_or_provider_switch(
    cx: &mut gpui::TestAppContext,
) {
    use gpui_kit::gpui::Modifiers;
    use slackless_core::summarize::{AiProvider, ConnectionTestResult};
    use std::cell::RefCell;
    use std::rc::Rc;

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });

    let prefs_slot: Rc<RefCell<Option<Entity<Preferences>>>> = Rc::new(RefCell::new(None));
    let slot_in = prefs_slot.clone();
    let win = cx.open_window(
        gpui::size(gpui::px(1100.), gpui::px(3600.)),
        move |window, cx| {
            let p = Preferences::new(window, cx);
            *slot_in.borrow_mut() = Some(p.clone());
            gpui_kit::base::Root::new(p, window, cx)
        },
    );
    let prefs = prefs_slot.borrow_mut().take().expect("Preferences");
    let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);

    let dummy_ok = |detail: &str| ConnectionTestResult {
        provider: AiProvider::Ollama,
        endpoint: "http://localhost:11434/v1".into(),
        model: "llama3.2".into(),
        available_models_count: Some(1),
        model_listed: Some(true),
        latency_ms: 42,
        detail: detail.to_owned(),
    };

    let (url_in, model_in) = vcx.update(|window, cx| {
        prefs.update(cx, |p, cx| p.show(Section::Advanced, cx));
        let _ = window.draw(cx);
        let p = prefs.read(cx);
        (p.ai_base_url_input.clone(), p.ai_model_input.clone())
    });

    // 1. Editing base_url invalidates an in-flight test generation.
    let gen1 = vcx.update(|_, cx| {
        prefs.update(cx, |p, _| {
            p.ai_test_gen = p.ai_test_gen.wrapping_add(1);
            p.ai_test_running = true;
            p.ai_test_gen
        })
    });
    vcx.update(|window, cx| {
        url_in.update(cx, |s, cx| {
            s.set_value("http://localhost:1234/v1", window, cx);
            cx.emit(InputEvent::Change);
        });
    });
    vcx.run_until_parked();
    vcx.update(|_, cx| {
        prefs.update(cx, |p, cx| {
            assert_ne!(p.ai_test_gen, gen1);
            assert!(!p.ai_test_running);
            assert!(!p.apply_ai_connection_test_result(gen1, Ok(dummy_ok("stale url")), cx));
            assert!(p.ai_test_status.is_none());
        });
    });

    // 2. Editing model invalidates an in-flight test generation.
    let gen2 = vcx.update(|_, cx| {
        prefs.update(cx, |p, _| {
            p.ai_test_gen = p.ai_test_gen.wrapping_add(1);
            p.ai_test_running = true;
            p.ai_test_gen
        })
    });
    vcx.update(|window, cx| {
        model_in.update(cx, |s, cx| {
            s.set_value("qwen3:8b", window, cx);
            cx.emit(InputEvent::Change);
        });
    });
    vcx.run_until_parked();
    vcx.update(|_, cx| {
        prefs.update(cx, |p, cx| {
            assert_ne!(p.ai_test_gen, gen2);
            assert!(!p.ai_test_running);
            assert!(!p.apply_ai_connection_test_result(gen2, Err("stale model".into()), cx));
            assert!(p.ai_test_status.is_none());
        });
    });

    // 3. Switching provider preset invalidates an in-flight test generation.
    let gen3 = vcx.update(|window, cx| {
        let g = prefs.update(cx, |p, cx| {
            p.ai_test_gen = p.ai_test_gen.wrapping_add(1);
            p.ai_test_running = true;
            cx.notify();
            p.ai_test_gen
        });
        let _ = window.draw(cx);
        g
    });
    let openai_pt = vcx
        .debug_bounds("adv-ai-provider-openai")
        .expect("OpenAI provider button must render")
        .center();
    vcx.simulate_click(openai_pt, Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|_, cx| {
        prefs.update(cx, |p, cx| {
            assert_eq!(p.settings().ai_summary.provider, AiProvider::OpenAi);
            assert_ne!(p.ai_test_gen, gen3);
            assert!(!p.ai_test_running);
            assert!(!p.apply_ai_connection_test_result(gen3, Ok(dummy_ok("stale provider")), cx));
            assert!(p.ai_test_status.is_none());

            // 4. A matching current generation applies cleanly.
            p.ai_test_gen = p.ai_test_gen.wrapping_add(1);
            let gen4 = p.ai_test_gen;
            p.ai_test_running = true;
            assert!(p.apply_ai_connection_test_result(gen4, Ok(dummy_ok("connected")), cx));
            assert!(!p.ai_test_running);
            assert_eq!(p.ai_test_status, Some((true, "connected".to_owned())));
        });
    });
}

#[gpui::test]
fn camera_preview_guards_double_start_and_bumps_gen_on_restart(cx: &mut gpui::TestAppContext) {
    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });

    let prefs_slot: std::rc::Rc<std::cell::RefCell<Option<Entity<Preferences>>>> =
        std::rc::Rc::new(std::cell::RefCell::new(None));
    let slot_in = prefs_slot.clone();
    let win = cx.open_window(
        gpui::size(gpui::px(1100.), gpui::px(3000.)),
        move |window, cx| {
            let p = Preferences::new(window, cx);
            *slot_in.borrow_mut() = Some(p.clone());
            gpui_kit::base::Root::new(p, window, cx)
        },
    );
    let prefs = prefs_slot.borrow_mut().take().expect("Preferences");
    let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);

    vcx.update(|_, cx| {
        prefs.update(cx, |p, cx| {
            let gen0 = p.camera_probe_gen;
            p.start_camera_preview(cx);
            assert!(
                p.camera_preview_on,
                "start_camera_preview must turn preview on immediately"
            );
            let gen1 = p.camera_probe_gen;
            assert_eq!(gen1, gen0.wrapping_add(1));

            // Calling start_camera_preview again while already active must be a no-op.
            p.start_camera_preview(cx);
            assert_eq!(
                p.camera_probe_gen, gen1,
                "overlapping start_camera_preview must be ignored while already active"
            );

            // Guard also holds while a start is still in flight.
            p.camera_preview_on = false;
            p.camera_preview_starting = true;
            p.start_camera_preview(cx);
            assert_eq!(
                p.camera_probe_gen, gen1,
                "overlapping start_camera_preview must be ignored while starting"
            );

            // Switching camera devices restarts cleanly with a bumped generation.
            p.camera_preview_on = true;
            p.camera_preview_starting = false;
            p.restart_camera_preview(cx);
            assert_eq!(
                p.camera_probe_gen,
                gen1.wrapping_add(1),
                "restart_camera_preview must bump camera_probe_gen for serialized device switch"
            );
            assert!(p.camera_preview_on);

            p.stop_camera_preview(cx);
            assert!(!p.camera_preview_on);
            assert!(!p.camera_preview_starting);
        });
    });
}

#[gpui::test]
fn single_line_preferences_inputs_do_not_insert_newline_on_enter(cx: &mut gpui::TestAppContext) {
    use gpui_kit::gpui::Focusable as _;

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });

    let prefs_slot: std::rc::Rc<std::cell::RefCell<Option<Entity<Preferences>>>> =
        std::rc::Rc::new(std::cell::RefCell::new(None));
    let slot_in = prefs_slot.clone();
    let win = cx.open_window(
        gpui::size(gpui::px(1100.), gpui::px(3000.)),
        move |window, cx| {
            let p = Preferences::new(window, cx);
            *slot_in.borrow_mut() = Some(p.clone());
            gpui_kit::base::Root::new(p, window, cx)
        },
    );
    let prefs = prefs_slot.borrow_mut().take().expect("Preferences");
    let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);

    let proxy_in = vcx.update(|window, cx| {
        prefs.update(cx, |p, cx| p.show(Section::Advanced, cx));
        let _ = window.draw(cx);
        let proxy = prefs.read(cx).proxy_input.clone();
        proxy.update(cx, |s, cx| {
            s.set_value("http://127.0.0.1:8080", window, cx);
            s.focus_handle(cx).focus(window, cx);
        });
        let _ = window.draw(cx);
        proxy
    });

    vcx.simulate_keystrokes("enter");
    vcx.run_until_parked();

    vcx.read(|cx| {
        let val = proxy_in.read(cx).value();
        assert!(
            !val.contains('\n'),
            "pressing Enter in single-line Preferences InputState must not insert a newline; got {val:?}"
        );
        assert_eq!(val, "http://127.0.0.1:8080");
    });
}

#[gpui::test]
fn software_updates_install_error_retries_install_instead_of_recheck(
    cx: &mut gpui::TestAppContext,
) {
    use gpui_kit::gpui::Modifiers;
    use std::cell::RefCell;
    use std::rc::Rc;

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });

    let events: Rc<RefCell<Vec<&'static str>>> = Rc::new(RefCell::new(Vec::new()));
    let prefs_slot: Rc<RefCell<Option<Entity<Preferences>>>> = Rc::new(RefCell::new(None));
    let slot_in = prefs_slot.clone();
    let ev_sub = events.clone();
    let win = cx.open_window(
        gpui::size(gpui::px(1100.), gpui::px(3000.)),
        move |window, cx| {
            let p = Preferences::new(window, cx);
            cx.subscribe(&p, move |_, _, ev: &PreferencesEvent, _| {
                let tag = match ev {
                    PreferencesEvent::CheckForUpdates => "check_updates",
                    PreferencesEvent::InstallUpdate => "install_update",
                    _ => "other",
                };
                ev_sub.borrow_mut().push(tag);
            })
            .detach();
            *slot_in.borrow_mut() = Some(p.clone());
            gpui_kit::base::Root::new(p, window, cx)
        },
    );
    let prefs = prefs_slot.borrow_mut().take().expect("Preferences");
    let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);

    let sample_release = crate::updater::ReleaseInfo {
        version: "2099.01.01-1".into(),
        html_url: "https://example.invalid/rel".into(),
        download_url: "https://example.invalid/app.tar.gz".into(),
        asset_name: "Slackless.tar.gz".into(),
        sha256_url: None,
        notes: vec!["Fix crash".into()],
        is_prerelease: false,
    };

    // 1. Install error with cached release renders the install-retry button and emits InstallUpdate.
    vcx.update(|window, cx| {
        set_update_install_error(true, cx);
        prefs.update(cx, |p, cx| {
            p.show(Section::Advanced, cx);
            p.set_update_state(
                crate::updater::UpdateState::Error("checksum mismatch".into()),
                Some(sample_release.clone()),
                cx,
            );
        });
        let _ = window.draw(cx);
    });
    assert!(
        vcx.debug_bounds("adv-upd-retry").is_none(),
        "install error must not render the check-error retry button"
    );
    let install_retry_pt = vcx
        .debug_bounds("adv-upd-retry-install")
        .expect("install error retry button must render")
        .center();
    vcx.simulate_click(install_retry_pt, Modifiers::default());
    vcx.run_until_parked();
    assert_eq!(events.borrow().as_slice(), &["install_update"]);

    // 2. Check error (even with a cached release) renders the check-retry button and emits CheckForUpdates.
    events.borrow_mut().clear();
    vcx.update(|window, cx| {
        set_update_install_error(false, cx);
        prefs.update(cx, |p, cx| {
            p.set_update_state(
                crate::updater::UpdateState::Error("network unreachable".into()),
                Some(sample_release),
                cx,
            );
        });
        let _ = window.draw(cx);
    });
    assert!(
        vcx.debug_bounds("adv-upd-retry-install").is_none(),
        "check error must not render the install-error retry button"
    );
    let check_retry_pt = vcx
        .debug_bounds("adv-upd-retry")
        .expect("check error retry button must render")
        .center();
    vcx.simulate_click(check_retry_pt, Modifiers::default());
    vcx.run_until_parked();
    assert_eq!(events.borrow().as_slice(), &["check_updates"]);
}
