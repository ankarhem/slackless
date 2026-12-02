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
