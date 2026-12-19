use super::catalog::{CATALOG, FREQUENT_MAX, WORK, lookup};
use super::gifs::filter_gif_presets;
use super::resolve::{
    base_name, normalize_emoji_query, record_frequent, search_emoji_choices, tone_of, toned,
    toned_choice,
};
use super::*;
use crate::blockkit::Json;
use crate::blockkit::serde_json::{self, json};

#[test]
fn frequent_emoji_follow_the_emoji_use_counts() {
    // Slack sends the pref JSON-encoded; skin tones and aliases count toward one emoji, and
    // a name that resolves to nothing (a deleted custom emoji) drops out.
    let uses = json!({
        "joy": 3,
        "+1": 2,
        "thumbsup::skin-tone-3": 2,
        "tada": 3,
        "shipit": 1,
        "partying_face": 1,
        "deleted_custom": 9,
    });
    let prefs = json!({ "emoji_use": uses.to_string() });
    assert_eq!(
        frequent_from_prefs(&prefs, |name| name == "shipit"),
        ["thumbsup", "joy", "tada", "partying_face", "shipit"]
    );
    let many: serde_json::Map<String, Json> = CATALOG[0]
        .2
        .iter()
        .map(|name| ((*name).to_owned(), json!(1)))
        .collect();
    let prefs = json!({ "emoji_use": many });
    assert_eq!(frequent_from_prefs(&prefs, |_| false).len(), FREQUENT_MAX);
    assert!(frequent_from_prefs(&json!({}), |_| true).is_empty());
}

#[test]
fn skin_tone_follows_the_preferred_tone() {
    assert_eq!(
        skin_tone_from_prefs(&json!({ "preferred_skin_tone": "" })),
        1
    );
    assert_eq!(
        skin_tone_from_prefs(&json!({ "preferred_skin_tone": "4" })),
        4
    );
    assert_eq!(
        skin_tone_from_prefs(&json!({ "preferred_skin_tone": 6 })),
        6
    );
    assert_eq!(
        skin_tone_from_prefs(&json!({ "preferred_skin_tone": "9" })),
        1
    );
}

#[test]
fn getting_work_done_resolves_every_emoji() {
    let missing: Vec<_> = WORK.iter().filter(|name| glyph(name).is_none()).collect();
    assert!(missing.is_empty(), "{missing:?}");
}

#[test]
fn slack_circle_square_and_alias_shortcodes_resolve() {
    for code in [
        "large_yellow_circle",
        "large_orange_circle",
        "large_purple_circle",
        "large_brown_circle",
        "large_green_circle",
        "large_blue_circle",
        "large_yellow_square",
        "large_red_square",
        "spiral_calendar_pad",
        "spiral_note_pad",
        "robot_face",
        "hugging_face",
        "thinking_face",
        "female-technologist",
        "male-technologist",
    ] {
        assert!(
            display_glyph(code).is_some(),
            "expected Slack shortcode :{code}: to resolve"
        );
    }
}

#[test]
fn crate_built_catalog_keeps_slack_names_and_glyphs() {
    // The catalog is built from the crate. Slack spells these shortcodes differently from it (an
    // alias entry or a `flag-XX` code); each keeps the glyph the hand-kept catalog drew it as.
    for (name, glyph) in [
        ("rolling_on_the_floor_laughing", "🤣"),
        ("star-struck", "🤩"),
        ("thinking_face", "🤔"),
        ("face_with_raised_eyebrow", "🤨"),
        ("face_with_rolling_eyes", "🙄"),
        ("robot_face", "🤖"),
        ("face_palm", "🤦"),
        ("unicorn_face", "🦄"),
        ("sports_medal", "🏅"),
        ("beach_with_umbrella", "🏖️"),
        ("train2", "🚆"),
        ("spiral_calendar_pad", "🗓️"),
        ("large_green_circle", "🟢"),
        ("waving_black_flag", "🏴"),
        ("waving_white_flag", "🏳️"),
        ("rainbow-flag", "🏳️‍🌈"),
        ("flag-se", "🇸🇪"),
        ("flag-eu", "🇪🇺"),
        ("flag-za", "🇿🇦"),
    ] {
        assert_eq!(
            lookup(name).map(|emoji| emoji.emoji.as_str()),
            Some(glyph),
            ":{name}:"
        );
    }
    // Other names for a catalog emoji resolve to the catalog's own name.
    for (alias, canonical) in [
        ("+1", "thumbsup"),
        ("-1", "thumbsdown"),
        ("hand", "raised_hand"),
        ("facepalm", "face_palm"),
        ("simple_smile", "slightly_smiling_face"),
    ] {
        assert_eq!(
            lookup(alias).map(|emoji| emoji.name),
            Some(canonical),
            ":{alias}:"
        );
    }
    // Every catalog shortcode is its own catalog entry (a typo, or two names for one emoji, would
    // drop it from the picker), and no section shrinks below the hand-kept catalog's size.
    let lost: Vec<&str> = CATALOG
        .iter()
        .flat_map(|(_, _, list)| list.iter().copied())
        .filter(|&name| lookup(name).map(|emoji| emoji.name) != Some(name))
        .collect();
    assert!(lost.is_empty(), "{lost:?}");
    let sizes = CATALOG.map(|(_, _, list)| list.len());
    let minimums = [65, 30, 20, 16, 18, 25, 26, 40];
    assert!(
        sizes.iter().zip(minimums).all(|(size, min)| *size >= min),
        "{sizes:?}"
    );
}

#[test]
fn catalog_aliases_and_skin_tone_modifiers_work() {
    // Catalog aliases map to the canonical catalog emoji.
    assert_eq!(lookup("+1").map(|e| e.name), Some("thumbsup"));
    assert_eq!(lookup("-1").map(|e| e.name), Some("thumbsdown"));
    assert_eq!(
        lookup("simple_smile").map(|e| e.name),
        Some("slightly_smiling_face")
    );
    assert_eq!(lookup("hand").map(|e| e.name), Some("raised_hand"));
    assert_eq!(lookup("facepalm").map(|e| e.name), Some("face_palm"));

    // Base name & tone parsing.
    assert_eq!(base_name("wave::skin-tone-3"), "wave");
    assert_eq!(base_name("wave"), "wave");
    assert_eq!(tone_of("wave"), 1);
    assert_eq!(tone_of("wave::skin-tone-2"), 2);
    assert_eq!(tone_of("wave::skin-tone-6"), 6);
    assert_eq!(tone_of("wave::skin-tone-1"), 1);
    assert_eq!(tone_of("wave::skin-tone-7"), 1);
    assert_eq!(tone_of("wave::other"), 1);

    assert_eq!(
        toned_choice("wave", lookup("wave").unwrap().emoji, 1).name,
        "wave"
    );
    assert_eq!(
        toned_choice("wave", lookup("wave").unwrap().emoji, 4).name,
        "wave::skin-tone-4"
    );

    // A skin-tone capable emoji gets the Fitzpatrick modifier, which replaces the variation
    // selector; a non-skin emoji ignores the tone.
    let wave = lookup("wave").unwrap();
    assert_eq!(toned(wave.emoji, 1), "👋");
    assert_eq!(toned(wave.emoji, 2), "👋\u{1F3FB}");
    assert_eq!(toned(wave.emoji, 6), "👋\u{1F3FF}");

    let victory = lookup("v").unwrap();
    let toned_v = toned(victory.emoji, 3);
    assert!(!toned_v.contains('\u{FE0F}'));
    assert!(toned_v.contains('\u{1F3FC}'));

    let rocket = lookup("rocket").unwrap();
    assert_eq!(toned(rocket.emoji, 5), "🚀");

    // `glyph` ignores skin-tone suffix; `display_glyph` applies it (including unicode fallback).
    assert_eq!(glyph("wave::skin-tone-4"), Some("👋"));
    assert_eq!(
        display_glyph("wave::skin-tone-4").as_deref(),
        Some("👋\u{1F3FD}")
    );
    let fallback_toned = display_glyph("raised_back_of_hand::skin-tone-5");
    assert!(fallback_toned.is_some_and(|g| g.contains('\u{1F3FE}')));
}

#[test]
fn parse_and_replace_shortcodes_handles_edge_cases() {
    assert_eq!(parse_shortcode(":smile: rest"), Some((7, "smile".into())));
    assert_eq!(
        parse_shortcode(":+1::skin-tone-3: ok"),
        Some((17, "+1::skin-tone-3".into()))
    );
    // Rejects empty, uppercase, spaces, missing closing colon, and overly long (>40) names.
    assert_eq!(parse_shortcode("::"), None);
    assert_eq!(parse_shortcode(":Smile:"), None);
    assert_eq!(parse_shortcode(":two words:"), None);
    assert_eq!(parse_shortcode(":unclosed"), None);
    let too_long = format!(":{}:", "a".repeat(41));
    assert_eq!(parse_shortcode(&too_long), None);

    // `replace_shortcodes` replaces known standard/toned codes while leaving unknown & prose intact.
    assert_eq!(
        replace_shortcodes("Go :rocket: :wave::skin-tone-2: :unknown_xyz: 12:30!"),
        "Go 🚀 👋\u{1F3FB} :unknown_xyz: 12:30!"
    );
}

#[test]
fn emoji_art_resolves_glyph_custom_image_and_literal_fallback() {
    let fixtures = crate::fixtures::load();
    assert!(matches!(EmojiArt::of("rocket", &fixtures), EmojiArt::Glyph(g) if g == "🚀"));
    assert!(matches!(
        EmojiArt::of("shipit", &fixtures),
        EmojiArt::Image(_)
    ));
    assert!(matches!(
        EmojiArt::of("shipit::skin-tone-3", &fixtures),
        EmojiArt::Image(_)
    ));
    assert!(matches!(
        EmojiArt::of("definitely_missing_emoji", &fixtures),
        EmojiArt::Text(t) if t == ":definitely_missing_emoji:"
    ));
}

#[test]
fn resolve_covers_standard_custom_aliases_tones_and_unknown() {
    let mut fixtures = crate::fixtures::load();
    fixtures
        .custom_emoji_aliases
        .insert("black_square".into(), "black_large_square".into());
    fixtures
        .custom_emoji_aliases
        .insert("dark_box".into(), "black_square".into());
    fixtures
        .custom_emoji_aliases
        .insert("thumbsup_alias".into(), "thumbsup".into());
    fixtures
        .custom_emoji_aliases
        .insert("thumbsup_alias_2".into(), "thumbsup_alias".into());
    fixtures
        .custom_emoji_aliases
        .insert("loop_a".into(), "loop_b".into());
    fixtures
        .custom_emoji_aliases
        .insert("loop_b".into(), "loop_a".into());
    fixtures
        .custom_emoji_aliases
        .insert("dangling".into(), "not_a_real_emoji".into());

    #[derive(Debug, PartialEq, Eq)]
    enum Expected {
        Glyph(&'static str),
        Image,
        Text(&'static str),
    }

    let cases = [
        ("rocket", Expected::Glyph("🚀")),
        ("shipit", Expected::Image),
        ("shipit::skin-tone-3", Expected::Image),
        ("black_square", Expected::Glyph("⬛")),
        ("black_square::skin-tone-2", Expected::Glyph("⬛")),
        ("dark_box", Expected::Glyph("⬛")),
        ("thumbsup_alias::skin-tone-3", Expected::Glyph("👍🏼")),
        ("thumbsup_alias_2::skin-tone-4", Expected::Glyph("👍🏽")),
        ("loop_a", Expected::Text(":loop_a:")),
        ("dangling", Expected::Text(":dangling:")),
        (
            "definitely_missing_emoji",
            Expected::Text(":definitely_missing_emoji:"),
        ),
    ];

    for (shortcode, expected) in cases {
        let resolved = match resolve(shortcode, &fixtures) {
            ResolvedEmoji::Glyph(glyph) => Expected::Glyph(glyph),
            ResolvedEmoji::Image(_) => Expected::Image,
            ResolvedEmoji::Unknown => Expected::Text(match expected {
                Expected::Text(literal) => literal,
                _ => "",
            }),
        };
        assert_eq!(resolved, expected, "resolve({shortcode:?})");

        let art = EmojiArt::of(shortcode, &fixtures);
        match expected {
            Expected::Glyph(want) => {
                assert!(
                    matches!(art, EmojiArt::Glyph(got) if got == want),
                    "{shortcode}"
                );
            }
            Expected::Image => {
                assert!(matches!(art, EmojiArt::Image(_)), "{shortcode}");
            }
            Expected::Text(want) => {
                assert!(
                    matches!(art, EmojiArt::Text(ref got) if got == want),
                    "{shortcode}"
                );
            }
        }
    }
}

#[test]
fn search_ranking_query_normalization_and_frequent_tracking() {
    assert_eq!(normalize_emoji_query("  Thumbs Up  "), "thumbs_up");

    // Standard results come before custom emoji, and tone applies only to skin-capable matches.
    let mut fixtures = crate::fixtures::load();
    fixtures.custom_emoji.insert(
        "wave_custom".into(),
        crate::fixtures::EmojiImage::Url("https://example.com/wave_custom.png".into()),
    );
    let results = search_emoji_choices("wave", 4, &fixtures);
    assert!(results.len() >= 2);
    assert_eq!(results[0].name, "wave::skin-tone-4");
    assert_eq!(results[0].glyph.as_deref(), Some("👋\u{1F3FD}"));
    let last = results.last().expect("custom wave emoji");
    assert_eq!(last.name, "wave_custom");
    assert_eq!(last.glyph, None);

    assert!(search_emoji_choices("zzz_no_match_zzz", 1, &fixtures).is_empty());

    // The crate's other names for an emoji find it too, after every shortcode match: its CLDR
    // name (`party popper`) or a GitHub shortcode (`facepalm`).
    let mut empty_fx = crate::fixtures::load();
    empty_fx.custom_emoji.clear();
    empty_fx.custom_emoji_aliases.clear();
    let names = |query: &str| -> Vec<String> {
        search_emoji_choices(query, 1, &empty_fx)
            .into_iter()
            .map(|choice| choice.name)
            .collect()
    };
    let party = names("party");
    let partying_ix = party
        .iter()
        .position(|n| n == "partying_face")
        .expect("partying_face matches by shortcode");
    let tada_ix = party
        .iter()
        .position(|n| n == "tada")
        .expect("tada matches via CLDR party popper");
    assert!(
        partying_ix < tada_ix,
        "direct shortcode match must rank before CLDR alias match: {party:?}"
    );
    assert!(names("facepalm").iter().any(|n| n == "face_palm"));
    let face = names("face");
    assert!(
        face[0].starts_with("face"),
        "prefix shortcode match must lead `face` search: {face:?}"
    );
    assert!(face.iter().any(|n| n == "slightly_smiling_face"));

    // `record_frequent` deduplicates toned names by base, moves to front, and caps at FREQUENT_MAX.
    let mut freq: Vec<String> = (0..FREQUENT_MAX).map(|i| format!("e{i}")).collect();
    record_frequent(&mut freq, "e5::skin-tone-3");
    assert_eq!(freq.len(), FREQUENT_MAX);
    assert_eq!(freq[0], "e5");
    assert_eq!(freq.iter().filter(|n| n.as_str() == "e5").count(), 1);

    record_frequent(&mut freq, "brand_new");
    assert_eq!(freq.len(), FREQUENT_MAX);
    assert_eq!(freq[0], "brand_new");

    // Offline GIF presets filter case-insensitively.
    assert_eq!(filter_gif_presets("").len(), 12);
    let thumbs = filter_gif_presets("THUMBS");
    assert_eq!(thumbs.len(), 1);
    assert_eq!(thumbs[0].0, "Thumbs up");
}

#[test]
fn cldr_gendered_zwj_flags_and_skin_toned_slack_shortcodes_resolve() {
    // Previously missing CLDR + gendered ZWJ shortcodes with and without skin tones.
    assert_eq!(display_glyph("male_mage").as_deref(), Some("🧙‍♂️"));
    assert_eq!(
        display_glyph("male_mage::skin-tone-2").as_deref(),
        Some("🧙🏻‍♂️")
    );
    assert_eq!(
        display_glyph("male_mage::skin-tone-4").as_deref(),
        Some("🧙🏽‍♂️")
    );
    assert_eq!(
        display_glyph("female_mage::skin-tone-3").as_deref(),
        Some("🧙🏼‍♀️")
    );
    assert_eq!(display_glyph("briefs").as_deref(), Some("🩲"));

    // Regional indicator flag-XX resolution (both catalog and non-catalog ISO codes).
    assert_eq!(display_glyph("flag-se").as_deref(), Some("🇸🇪"));
    assert_eq!(display_glyph("flag-us").as_deref(), Some("🇺🇸"));
    assert_eq!(display_glyph("flag-gb").as_deref(), Some("🇬🇧"));
    assert_eq!(display_glyph("flag-jp").as_deref(), Some("🇯🇵"));
    assert_eq!(display_glyph("flag-zz"), None);

    // Slack professions, fantasy characters, prefixes, and hyphenated ZWJ tones.
    assert_eq!(display_glyph("male-technologist").as_deref(), Some("👨‍💻"));
    assert_eq!(
        display_glyph("female-scientist::skin-tone-5").as_deref(),
        Some("👩🏾‍🔬")
    );
    assert_eq!(display_glyph("male_vampire").as_deref(), Some("🧛‍♂️"));
    assert_eq!(display_glyph("female_elf").as_deref(), Some("🧝‍♀️"));
    assert_eq!(display_glyph("large_yellow_circle").as_deref(), Some("🟡"));
    assert_eq!(
        display_glyph("man-shrugging::skin-tone-3").as_deref(),
        Some("🤷🏼‍♂️")
    );
    assert_eq!(display_glyph("female-doctor").as_deref(), Some("👩‍⚕️"));
    assert_eq!(display_glyph("male-doctor").as_deref(), Some("👨‍⚕️"));
    assert_eq!(display_glyph("sleuth_or_spy").as_deref(), Some("🕵️"));
    assert_eq!(
        display_glyph("man_in_business_suit_levitating").as_deref(),
        Some("🕴️")
    );
    assert_eq!(
        display_glyph("speaking_head_in_silhouette").as_deref(),
        Some("🗣️")
    );
    assert_eq!(display_glyph("skin-tone-4").as_deref(), Some("\u{1F3FD}"));

    // Older Slack names GitHub or CLDR spell the same way need no alias entry of their own.
    for (name, glyph) in [
        ("poop", "💩"),
        ("female_sign", "♀️"),
        ("sign_of_the_horns", "🤘"),
        ("eye-in-speech-bubble", "👁️‍🗨️"),
        ("male-detective", "🕵️‍♂️"),
        ("face_with_hand_over_mouth", "🤭"),
    ] {
        assert_eq!(display_glyph(name).as_deref(), Some(glyph), ":{name}:");
    }

    // Inline parsing & shortcode replacement end-to-end.
    assert_eq!(
        parse_shortcode(":male_mage::skin-tone-4:"),
        Some((24, "male_mage::skin-tone-4".into()))
    );
    assert_eq!(
        replace_shortcodes(":male_mage::skin-tone-4: :briefs:"),
        "🧙🏽‍♂️ 🩲"
    );
}

#[test]
fn slack_shortcode_strictness_normalization_and_autocomplete() {
    // Non-Slack GitHub shortcodes MUST NOT falsely render as emojis on incoming Slack messages
    // (otherwise the sender sees an emoji while colleagues on official Slack see `:thinking:`).
    for github_only in [
        "thinking",
        "rofl",
        "facepalm",
        "hugs",
        "roll_eyes",
        "raised_eyebrow",
        "1st_place_medal",
        "beach_umbrella",
        "sweden",
        "green_circle",
    ] {
        assert_eq!(
            display_glyph(github_only),
            None,
            "GitHub-only shortcode :{github_only}: must not render as a Slack emoji"
        );
    }

    // Slack's exact `medal` (military 🎖️) and `train` (tram 🚋) vs `sports_medal` (🏅) & `train2` (🚆).
    assert_eq!(display_glyph("medal").as_deref(), Some("🎖️"));
    assert_eq!(display_glyph("sports_medal").as_deref(), Some("🏅"));
    assert_eq!(display_glyph("train").as_deref(), Some("🚋"));
    assert_eq!(display_glyph("train2").as_deref(), Some("🚆"));

    // Outgoing/typed normalization turns GitHub/CLDR aliases into canonical Slack shortcodes
    // while keeping already-valid Slack shortcodes & aliases intact.
    for (input, expected) in [
        ("thinking", "thinking_face"),
        ("thinking_face", "thinking_face"),
        ("rofl", "rolling_on_the_floor_laughing"),
        ("facepalm", "face_palm"),
        ("facepalm::skin-tone-3", "face_palm::skin-tone-3"),
        ("hugs", "hugging_face"),
        ("roll_eyes", "face_with_rolling_eyes"),
        ("raised_eyebrow", "face_with_raised_eyebrow"),
        ("1st_place_medal", "first_place_medal"),
        ("beach_umbrella", "beach_with_umbrella"),
        ("sweden", "flag-se"),
        ("green_circle", "large_green_circle"),
        ("thumbsup", "thumbsup"),
        ("+1", "+1"),
        ("+1::skin-tone-4", "+1::skin-tone-4"),
        ("poop", "poop"),
        ("flag-us", "flag-us"),
    ] {
        assert_eq!(
            canonical_slack_shortcode(input).as_deref(),
            Some(expected),
            "canonical_slack_shortcode({input:?})"
        );
    }
    assert_eq!(canonical_slack_shortcode("definitely_not_an_emoji"), None);

    // Composer `:emoji` autocomplete suggests ONLY valid Slack shortcodes (plus custom emoji),
    // yet still finds emojis when searched by GitHub alias (`thinking`, `rofl`, `facepalm`, `sweden`).
    let ac = |q: &str| search_autocomplete_shortcodes(q, std::iter::empty(), 8);
    assert!(ac("thin").contains(&"thinking_face".to_owned()));
    assert!(!ac("thin").contains(&"thinking".to_owned()));
    assert_eq!(ac("thinking")[0], "thinking_face");
    assert!(ac("rofl").contains(&"rolling_on_the_floor_laughing".to_owned()));
    assert!(!ac("rofl").contains(&"rofl".to_owned()));
    assert!(ac("facepalm").contains(&"face_palm".to_owned()));
    assert!(!ac("facepalm").contains(&"facepalm".to_owned()));
    assert!(ac("sweden").contains(&"flag-se".to_owned()));
    assert!(!ac("sweden").contains(&"sweden".to_owned()));

    // Every entry in `SLACK_EMOJIS` resolves via `display_glyph`.
    for &(name, expected) in super::slack_data::SLACK_EMOJIS {
        assert_eq!(
            display_glyph(name).as_deref(),
            Some(expected),
            "Slack shortcode :{name}: failed to resolve"
        );
    }
}

#[gpui_kit::gpui::test]
fn emoji_picker_filters_picks_switches_to_gifs_and_syncs_workspace(
    cx: &mut gpui_kit::TestAppContext,
) {
    use slackless_core::api::GifItem;
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::sync::Arc;

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });
    let mut fx = crate::fixtures::load();
    fx.sample = false;
    let fx_arc = Arc::new(fx);

    let events: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
    let ev_sub = events.clone();
    let picker_slot: Rc<RefCell<Option<gpui_kit::Entity<EmojiPicker>>>> =
        Rc::new(RefCell::new(None));
    let picker_slot_in = picker_slot.clone();
    let fx_in = fx_arc.clone();
    let (_root, vcx) = cx.add_window_view(move |window, cx| {
        let picker = EmojiPicker::new(fx_in, window, cx);
        cx.subscribe(&picker, move |_, _, ev: &EmojiPickerEvent, _| {
            let tag = match ev {
                EmojiPickerEvent::Pick(c) => format!("pick:{}", c.name),
                EmojiPickerEvent::PickGif(g) => format!("gif:{}", g.id),
                EmojiPickerEvent::SearchGifs(q) => format!("search_gif:{q}"),
                EmojiPickerEvent::RunGiphy(q) => format!("giphy:{q}"),
                EmojiPickerEvent::ToneChanged(t) => format!("tone:{t}"),
            };
            ev_sub.borrow_mut().push(tag);
        })
        .detach();
        *picker_slot_in.borrow_mut() = Some(picker.clone());
        gpui_kit::base::Root::new(picker, window, cx)
    });
    let picker = picker_slot
        .borrow_mut()
        .take()
        .expect("mounted EmojiPicker");

    // 1. Open Emoji tab with external Slack Connect notice, search "tada", Enter picks it & updates frequent().
    vcx.update(|window, cx| {
        picker.update(cx, |p, cx| {
            p.set_external_channel(true, cx);
            p.open_tab(PickerTab::Emoji, true, window, cx);
        });
        let _ = window.draw(cx);
    });
    vcx.simulate_input("tada");
    vcx.simulate_keystrokes("enter");
    vcx.run_until_parked();
    vcx.update(|_, cx| {
        assert!(
            events.borrow().iter().any(|e| e == "pick:tada"),
            "pressing Enter on 'tada' must emit EmojiPickerEvent::Pick('tada'), got {:?}",
            events.borrow()
        );
        assert_eq!(
            picker.read(cx).frequent().first().map(String::as_str),
            Some("tada")
        );
    });

    // 2. Open GIFs tab -> emits SearchGifs(""), load results, Enter picks first GIF, then sync_workspace clears.
    events.borrow_mut().clear();
    vcx.update(|window, cx| {
        picker.update(cx, |p, cx| p.open_tab(PickerTab::Gifs, true, window, cx));
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
    assert!(
        events.borrow().contains(&"search_gif:".to_owned()),
        "opening GIFs tab in live mode must emit SearchGifs(''), got {:?}",
        events.borrow()
    );
    vcx.update(|window, cx| {
        picker.update(cx, |p, cx| {
            p.set_gif_results(
                "",
                vec![
                    GifItem {
                        id: "g_party".into(),
                        title: "Party".into(),
                        url: "https://media.example/p.gif".into(),
                        preview_url: "https://media.example/p_p.gif".into(),
                        still_url: "https://media.example/p_s.gif".into(),
                    },
                    GifItem {
                        id: "g_ship".into(),
                        title: "Ship it".into(),
                        url: "https://media.example/s.gif".into(),
                        preview_url: "https://media.example/s_p.gif".into(),
                        still_url: "https://media.example/s_s.gif".into(),
                    },
                ],
                cx,
            );
        });
        let _ = window.draw(cx);
    });
    vcx.simulate_keystrokes("enter");
    vcx.run_until_parked();
    assert!(
        events.borrow().contains(&"gif:g_party".to_owned()),
        "pressing Enter on loaded GIFs must emit PickGif('g_party'), got {:?}",
        events.borrow()
    );
    vcx.update(|window, cx| {
        picker.update(cx, |p, cx| p.sync_workspace(fx_arc.clone(), window, cx));
        let _ = window.draw(cx);
        assert!(picker.read(cx).gif_results.is_empty());
    });
}

#[gpui::test]
fn emoji_picker_restore_hover_skin_tone_and_cell_pick_emit_events(cx: &mut gpui::TestAppContext) {
    use gpui::Modifiers;
    use gpui_kit::VisualTestContext;
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::sync::Arc;

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });
    let fx = Arc::new(crate::fixtures::load());
    let events: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
    let ev_cb = events.clone();
    let slot = Rc::new(RefCell::new(None));
    let slot_in = slot.clone();
    let win = cx.open_window(
        gpui::size(gpui::px(460.), gpui::px(640.)),
        move |window, cx| {
            let picker = EmojiPicker::new(fx, window, cx);
            cx.subscribe(&picker, move |_, _, ev: &EmojiPickerEvent, _| {
                let tag = match ev {
                    EmojiPickerEvent::Pick(c) => format!("pick:{}", c.name),
                    EmojiPickerEvent::ToneChanged(t) => format!("tone:{t}"),
                    _ => "other".to_owned(),
                };
                ev_cb.borrow_mut().push(tag);
            })
            .detach();
            *slot_in.borrow_mut() = Some(picker.clone());
            gpui_kit::base::Root::new(picker, window, cx)
        },
    );
    let picker = slot.borrow_mut().take().expect("EmojiPicker");
    let mut vcx = VisualTestContext::from_window(win.into(), cx);
    vcx.update(|window, cx| {
        picker.update(cx, |p, cx| {
            p.restore(Some(vec!["rocket".into(), "tada".into()]), Some(2), cx);
            p.open_tab(PickerTab::Emoji, true, window, cx);
        });
        let _ = window.draw(cx);
        assert_eq!(picker.read(cx).frequent(), ["rocket", "tada"]);
    });

    // Hover and click cell (1, 0) (first emoji under Frequently Used) -> emits Pick and updates hovered preview.
    let cell_pt = vcx
        .debug_bounds("emoji-cell-1-0")
        .expect("emoji-cell-1-0")
        .center();
    vcx.simulate_mouse_move(cell_pt, None, Modifiers::default());
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(
            picker.read(cx).hovered_name().is_some(),
            "hovering emoji cell must populate footer preview"
        );
    });
    vcx.simulate_click(cell_pt, Modifiers::default());
    vcx.run_until_parked();
    assert!(
        events.borrow().iter().any(|e| e == "pick:rocket"),
        "clicking rocket cell must emit Pick(rocket), got {:?}",
        events.borrow()
    );

    // Open skin tone selector -> pick tone 4 -> emits ToneChanged(4) and closes tone strip.
    let tone_open = vcx
        .debug_bounds("emoji-skin-tone")
        .expect("emoji-skin-tone")
        .center();
    vcx.simulate_click(tone_open, Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    let tone4 = vcx
        .debug_bounds("emoji-tone-4")
        .expect("emoji-tone-4")
        .center();
    vcx.simulate_click(tone4, Modifiers::default());
    vcx.run_until_parked();
    assert!(
        events.borrow().iter().any(|e| e == "tone:4"),
        "selecting tone 4 must emit ToneChanged(4), got {:?}",
        events.borrow()
    );
    assert!(
        vcx.debug_bounds("emoji-skin-tone").is_some(),
        "picking a tone must collapse tone strip back to skin-tone button"
    );
}

#[gpui::test]
fn gif_picker_live_results_debounce_eviction_and_preset_filtering_work(
    cx: &mut gpui::TestAppContext,
) {
    use gpui_kit::VisualTestContext;
    use slackless_core::api::GifItem;
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::sync::Arc;
    use std::time::Duration;

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });

    let mut fx = crate::fixtures::load();
    fx.sample = false;
    let fx = Arc::new(fx);

    let searches: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
    let search_cb = searches.clone();
    let slot = Rc::new(RefCell::new(None));
    let slot_in = slot.clone();
    let win = cx.open_window(
        gpui::size(gpui::px(420.), gpui::px(520.)),
        move |window, cx| {
            let picker = EmojiPicker::new(fx, window, cx);
            cx.subscribe(&picker, move |_, _, ev: &EmojiPickerEvent, _| {
                if let EmojiPickerEvent::SearchGifs(q) = ev {
                    search_cb.borrow_mut().push(q.clone());
                }
            })
            .detach();
            *slot_in.borrow_mut() = Some(picker.clone());
            gpui_kit::base::Root::new(picker, window, cx)
        },
    );
    let picker = slot.borrow_mut().take().expect("EmojiPicker");
    let mut vcx = VisualTestContext::from_window(win.into(), cx);

    // Opening GIFs tab in live mode emits immediate featured SearchGifs("").
    vcx.update(|window, cx| {
        picker.update(cx, |p, cx| {
            p.open_tab(PickerTab::Gifs, true, window, cx);
        });
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
    assert_eq!(searches.borrow().as_slice(), &[""]);

    let gif1 = GifItem {
        id: "g1".into(),
        title: "Party".into(),
        still_url: "https://example.invalid/g1_still.gif".into(),
        preview_url: "https://example.invalid/g1_anim.gif".into(),
        url: "https://example.invalid/g1.gif".into(),
    };
    let gif2 = GifItem {
        id: "g2".into(),
        title: "Dance".into(),
        still_url: "https://example.invalid/g2_still.gif".into(),
        preview_url: "https://example.invalid/g2_anim.gif".into(),
        url: "https://example.invalid/g2.gif".into(),
    };

    // Stale query results are ignored; matching query populates grid and tracks stale URLs on replace.
    vcx.update(|window, cx| {
        picker.update(cx, |p, cx| {
            p.set_gif_results("other", vec![gif1.clone()], cx);
            assert!(p.gif_results.is_empty());

            p.set_gif_results("", vec![gif1.clone()], cx);
            assert_eq!(p.gif_results.len(), 1);
            assert!(!p.gif_loading);

            p.active_anim_url = Some(gif1.preview_url.clone());
            p.hovered_gif = Some(0);
            p.set_gif_results("", vec![gif2.clone()], cx);
            assert_eq!(p.gif_results.len(), 1);
            assert_eq!(p.gif_results[0].id, "g2");
            assert!(
                p.stale_gif_urls.contains(&gif1.still_url)
                    && p.stale_gif_urls.contains(&gif1.preview_url),
                "replacing gif results must queue previous URLs for eviction"
            );
        });
        let _ = window.draw(cx);
    });

    // Debounced search fires after 200ms timer elapses.
    vcx.update(|_, cx| {
        picker.update(cx, |p, cx| {
            p.gif_query = "cats".into();
            p.request_gifs(true, cx);
        });
    });
    vcx.executor().advance_clock(Duration::from_millis(250));
    vcx.run_until_parked();
    assert_eq!(searches.borrow().as_slice(), &["", "cats"]);

    // release_gifs clears all state and drains stale URLs cleanly.
    vcx.update(|window, cx| {
        picker.update(cx, |p, cx| {
            p.release_gifs(window, cx);
            assert!(p.gif_results.is_empty());
            assert!(p.stale_gif_urls.is_empty());
            assert!(p.active_anim_url.is_none());
            assert!(p.gif_loaded_query.is_none());
        });
    });

    // Offline preset filter is case-insensitive and matches substrings.
    let matches = super::gifs::filter_gif_presets("DANC");
    assert_eq!(matches.len(), 1);
    assert_eq!(matches[0].0, "Dancing");
    assert_eq!(super::gifs::filter_gif_presets("").len(), 12);
}

#[test]
fn search_emoji_choices_searches_full_slack_table_with_skin_tones() {
    let mut fixtures = crate::fixtures::load();
    fixtures.custom_emoji.clear();
    fixtures.custom_emoji_aliases.clear();

    // Non-catalog Slack standard emojis must all be searchable.
    for (query, expected_glyph) in [
        ("rotating_light", "🚨"),
        ("heavy_plus_sign", "➕"),
        ("one", "1\u{FE0F}\u{20E3}"),
        ("melting_face", "🫠"),
    ] {
        let found = search_emoji_choices(query, 4, &fixtures);
        let first = found
            .first()
            .unwrap_or_else(|| panic!("expected search match for {query:?}"));
        assert_eq!(first.name, query, "non-skin-tone {query:?} keeps base name");
        assert_eq!(first.glyph.as_deref(), Some(expected_glyph), "{query:?}");
    }

    // Skin-tone-capable non-catalog standard emoji receive the active tone.
    let hand = search_emoji_choices("raised_back_of_hand", 4, &fixtures);
    assert_eq!(
        hand.first().map(|c| (c.name.as_str(), c.glyph.as_deref())),
        Some(("raised_back_of_hand::skin-tone-4", Some("🤚🏽")))
    );
    let mage = search_emoji_choices("male_mage", 4, &fixtures);
    assert_eq!(
        mage.first().map(|c| (c.name.as_str(), c.glyph.as_deref())),
        Some(("male_mage::skin-tone-4", Some("🧙🏽‍♂️")))
    );
}

#[gpui::test]
fn custom_emoji_aliases_preserve_glyph_and_skin_tone_in_search_and_custom_tab(
    cx: &mut gpui::TestAppContext,
) {
    use std::sync::Arc;

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });

    let mut fixtures = crate::fixtures::load();
    fixtures.skin_tone = 4;
    fixtures
        .custom_emoji_aliases
        .insert("yes_hand".into(), "thumbsup".into());

    // Search resolves custom alias of standard emoji with glyph & active skin tone.
    let results = search_emoji_choices("yes_hand", 4, &fixtures);
    assert_eq!(
        results,
        vec![EmojiChoice {
            name: "yes_hand::skin-tone-4".into(),
            glyph: Some("👍🏽".into()),
        }]
    );
    assert_eq!(
        search_emoji_choices("yes_hand", 1, &fixtures),
        vec![EmojiChoice {
            name: "yes_hand".into(),
            glyph: Some("👍".into()),
        }]
    );

    // Picker's Custom tab (`custom_choices`) also resolves custom aliases with glyph & skin tone.
    let fx = Arc::new(fixtures);
    let (_root, vcx) = cx.add_window_view(move |window, cx| {
        let picker = EmojiPicker::new(fx, window, cx);
        let custom: Vec<EmojiChoice> = picker.read(cx).custom_choices().collect();
        assert!(
            custom.contains(&EmojiChoice {
                name: "yes_hand::skin-tone-4".into(),
                glyph: Some("👍🏽".into()),
            }),
            "Custom tab must resolve custom alias with glyph and tone, got {custom:?}"
        );
        gpui_kit::base::Root::new(picker, window, cx)
    });
    vcx.run_until_parked();
}

#[gpui_kit::gpui::test]
fn live_gif_picker_enter_ignores_stale_results_while_loading_and_never_runs_giphy(
    cx: &mut gpui_kit::TestAppContext,
) {
    use slackless_core::api::GifItem;
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::sync::Arc;
    use std::time::Duration;

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });
    let mut fx = crate::fixtures::load();
    fx.sample = false;
    let fx = Arc::new(fx);

    let events: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
    let ev_sub = events.clone();
    let picker_slot: Rc<RefCell<Option<gpui_kit::Entity<EmojiPicker>>>> =
        Rc::new(RefCell::new(None));
    let picker_slot_in = picker_slot.clone();
    let (_root, vcx) = cx.add_window_view(move |window, cx| {
        let picker = EmojiPicker::new(fx, window, cx);
        cx.subscribe(&picker, move |_, _, ev: &EmojiPickerEvent, _| {
            let tag = match ev {
                EmojiPickerEvent::Pick(c) => format!("pick:{}", c.name),
                EmojiPickerEvent::PickGif(g) => format!("gif:{}", g.id),
                EmojiPickerEvent::SearchGifs(q) => format!("search_gif:{q}"),
                EmojiPickerEvent::RunGiphy(q) => format!("giphy:{q}"),
                EmojiPickerEvent::ToneChanged(t) => format!("tone:{t}"),
            };
            ev_sub.borrow_mut().push(tag);
        })
        .detach();
        *picker_slot_in.borrow_mut() = Some(picker.clone());
        gpui_kit::base::Root::new(picker, window, cx)
    });
    let picker = picker_slot
        .borrow_mut()
        .take()
        .expect("mounted EmojiPicker");

    // Open live GIFs tab and load featured results for "".
    vcx.update(|window, cx| {
        picker.update(cx, |p, cx| p.open_tab(PickerTab::Gifs, true, window, cx));
        picker.update(cx, |p, cx| {
            p.set_gif_results(
                "",
                vec![GifItem {
                    id: "featured_1".into(),
                    title: "Featured".into(),
                    url: "https://media.example/f.gif".into(),
                    preview_url: "https://media.example/f_p.gif".into(),
                    still_url: "https://media.example/f_s.gif".into(),
                }],
                cx,
            );
        });
        let _ = window.draw(cx);
    });
    events.borrow_mut().clear();

    // Type "cats": gif_loading becomes true while stale featured results are still in gif_results.
    vcx.simulate_input("cats");
    vcx.update(|_, cx| {
        assert!(
            picker.read(cx).gif_loading,
            "typing a new query must enter gif_loading"
        );
    });

    // Pressing Enter while loading flushes debounce (SearchGifs) once, cancels the pending timer,
    // and MUST NOT pick stale featured GIF or RunGiphy.
    vcx.simulate_keystrokes("enter");
    vcx.executor().advance_clock(Duration::from_millis(250));
    vcx.run_until_parked();
    assert_eq!(
        *events.borrow(),
        vec!["search_gif:cats"],
        "Enter while loading must flush SearchGifs once and never pick stale GIF or RunGiphy"
    );
    events.borrow_mut().clear();

    // Pressing Enter again while still awaiting response (debounce already flushed) emits nothing.
    vcx.simulate_keystrokes("enter");
    vcx.run_until_parked();
    assert!(
        events.borrow().is_empty(),
        "Enter while request already in flight must emit nothing, got {:?}",
        events.borrow()
    );

    // After empty results arrive for "cats", Enter MUST NOT trigger offline RunGiphy fallback.
    vcx.update(|window, cx| {
        picker.update(cx, |p, cx| p.set_gif_results("cats", vec![], cx));
        let _ = window.draw(cx);
    });
    events.borrow_mut().clear();
    vcx.simulate_keystrokes("enter");
    vcx.run_until_parked();
    assert!(
        events.borrow().is_empty(),
        "Enter on empty live GIF results must emit no RunGiphy or PickGif, got {:?}",
        events.borrow()
    );

    // When the 200ms debounce timer fires on its own, `gif_debounce` is cleared so pressing Enter
    // while the request is still in flight does not emit a duplicate SearchGifs.
    vcx.simulate_input("2");
    vcx.executor().advance_clock(Duration::from_millis(250));
    vcx.run_until_parked();
    assert_eq!(
        *events.borrow(),
        vec!["search_gif:cats2"],
        "debounce timer must emit SearchGifs once for updated query"
    );
    events.borrow_mut().clear();
    vcx.simulate_keystrokes("enter");
    vcx.run_until_parked();
    assert!(
        events.borrow().is_empty(),
        "Enter after debounce timer has fired must not emit duplicate SearchGifs, got {:?}",
        events.borrow()
    );
}
