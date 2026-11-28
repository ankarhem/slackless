//! The picker's emoji catalog and tabs, and authoritative Slack (`iamcal/emoji-data`) shortcode
//! lookup backed by [`super::slack_data`] with `emojis` crate metadata (skin tones, CLDR names,
//! and GitHub aliases for search/normalization).

use std::collections::HashMap;
use std::sync::OnceLock;

use gpui_kit::assets::IconName;

use super::slack_data::{PRIMARY_COUNT, SLACK_EMOJIS};

/// One emoji in the picker's catalog: the Slack shortcode it is named and picked by, and the
/// `emojis` crate entry it draws as (glyph, CLDR name, skin tones).
pub(super) struct Emoji {
    pub(super) name: &'static str,
    pub(super) emoji: &'static emojis::Emoji,
}

impl Emoji {
    /// Whether search `query` (lowercase, `_` between words) is part of one of the emoji's names:
    /// its Slack shortcode, a GitHub shortcode, or its CLDR name (`party` for `tada`).
    pub(super) fn matches(&self, query: &str) -> bool {
        self.name.contains(query)
            || self.emoji.shortcodes().any(|code| code.contains(query))
            || normalize_cldr_name(self.emoji.name(), false).contains(query)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Category {
    Frequent,
    People,
    Nature,
    Food,
    Travel,
    Activity,
    Objects,
    Symbols,
    Flags,
    Custom,
}

/// The picker's tabs in Slack's order with outline icons: the search glyph Slack shows for
/// Frequently Used first, then the kit's nearest match for each of Slack's own (a heart for its
/// peace sign, a volleyball for its football, a hash for its logo).
pub(super) const TABS: [(Category, IconName); 10] = [
    (Category::Frequent, IconName::Search),
    (Category::People, IconName::FaceGrinning),
    (Category::Nature, IconName::Leaf),
    (Category::Food, IconName::Hamburger),
    (Category::Travel, IconName::Plane),
    (Category::Activity, IconName::Volleyball),
    (Category::Objects, IconName::Lightbulb),
    (Category::Symbols, IconName::Heart),
    (Category::Flags, IconName::Flag),
    (Category::Custom, IconName::Hash),
];

/// The picker's categories in Slack's order, under Slack's section titles: the Slack shortcodes
/// of every emoji in the section, in Slack's order. Glyphs, skin tones and names to search come
/// from the `emojis` crate through [`lookup`]; the flags follow Slack's naming (`flag-se`, the
/// bare code for the ten oldest).
#[rustfmt::skip]
pub(super) const CATALOG: [(Category, &str, &[&str]); 8] = [
    (Category::People, "Smileys & People", &[
        "grinning", "smiley", "smile", "grin", "laughing", "sweat_smile", "joy",
        "rolling_on_the_floor_laughing", "slightly_smiling_face", "upside_down_face", "wink",
        "blush", "innocent", "heart_eyes", "star-struck", "kissing_heart", "yum",
        "stuck_out_tongue", "thinking_face", "face_with_raised_eyebrow", "neutral_face",
        "expressionless", "no_mouth", "smirk", "unamused", "face_with_rolling_eyes", "grimacing",
        "relieved", "pensive", "sleepy", "sleeping", "mask", "face_with_thermometer", "nerd_face",
        "sunglasses", "confused", "worried", "open_mouth", "astonished", "flushed", "cry", "sob",
        "scream", "rage", "skull", "clown_face", "ghost", "robot_face", "wave", "raised_hand",
        "ok_hand", "v", "crossed_fingers", "point_up", "thumbsup", "thumbsdown", "clap",
        "raised_hands", "pray", "muscle", "handshake", "eyes", "brain", "face_palm", "shrug",
    ]),
    (Category::Nature, "Animals & Nature", &[
        "dog", "cat", "fox_face", "bear", "panda_face", "unicorn_face", "bee", "bug", "butterfly",
        "turtle", "octopus", "whale", "sunflower", "rose", "seedling", "evergreen_tree",
        "palm_tree", "cactus", "fallen_leaf", "sunny", "cloud", "rainbow", "snowflake", "zap",
        "fire", "droplet", "ocean", "star", "sparkles", "crescent_moon",
    ]),
    (Category::Food, "Food & Drink", &[
        "coffee", "tea", "beer", "wine_glass", "pizza", "hamburger", "fries", "taco", "sushi",
        "ramen", "sandwich", "cake", "birthday", "doughnut", "cookie", "apple", "banana", "avocado",
        "popcorn", "ice_cream",
    ]),
    (Category::Travel, "Travel & Places", &[
        "rocket", "airplane", "car", "bus", "train2", "bike", "ship", "house", "house_with_garden",
        "office", "earth_africa", "mountain", "beach_with_umbrella", "world_map", "tent",
        "construction",
    ]),
    (Category::Activity, "Activities", &[
        "tada", "confetti_ball", "balloon", "gift", "trophy", "sports_medal", "soccer", "basketball",
        "tennis", "video_game", "dart", "game_die", "art", "guitar", "headphones", "microphone",
        "runner", "bicyclist",
    ]),
    (Category::Objects, "Objects", &[
        "computer", "keyboard", "iphone", "bulb", "calendar", "spiral_calendar_pad", "memo",
        "pencil2", "books", "package", "lock", "key", "hammer_and_wrench", "gear", "mag", "link",
        "paperclip", "pushpin", "chart_with_upwards_trend", "bell", "hourglass", "alarm_clock",
        "money_with_wings", "speech_balloon", "email",
    ]),
    (Category::Symbols, "Symbols", &[
        "heart", "orange_heart", "yellow_heart", "green_heart", "blue_heart", "purple_heart",
        "broken_heart", "100", "white_check_mark", "heavy_check_mark", "x", "warning", "no_entry",
        "question", "exclamation", "bangbang", "recycle", "zzz", "red_circle", "large_green_circle",
        "large_blue_circle", "arrow_up", "arrow_down", "repeat", "new", "sos",
    ]),
    (Category::Flags, "Flags", &[
        "checkered_flag", "triangular_flag_on_post", "crossed_flags", "waving_black_flag",
        "waving_white_flag", "rainbow-flag", "transgender_flag", "pirate_flag", "flag-ar",
        "flag-at", "flag-au", "flag-be", "flag-br", "flag-ca", "flag-ch", "cn", "de", "flag-dk",
        "flag-ee", "es", "flag-eu", "flag-fi", "fr", "gb", "flag-ie", "flag-in", "flag-is", "it",
        "jp", "kr", "flag-mx", "flag-nl", "flag-no", "flag-nz", "flag-pl", "flag-pt", "flag-se",
        "flag-ua", "us", "flag-za",
    ]),
];

/// Slack's "Getting Work Done" section, under Frequently Used and without a tab of its own.
pub(super) const WORK: [&str; 26] = [
    "white_check_mark",
    "eyes",
    "raised_hands",
    "pray",
    "heavy_plus_sign",
    "clap",
    "bulb",
    "dart",
    "wave",
    "thumbsup",
    "tada",
    "one",
    "two",
    "three",
    "mega",
    "white_circle",
    "large_blue_circle",
    "red_circle",
    "cool",
    "ok",
    "sos",
    "rotating_light",
    "rocket",
    "fire",
    "heart",
    "100",
];

/// Frequently Used when the user's prefs carry no `emoji_use` (the sample workspace).
pub(super) const FREQUENT_SEED: &[&str] = &[
    "thumbsup",
    "white_check_mark",
    "eyes",
    "raised_hands",
    "tada",
    "joy",
    "heart",
    "pray",
    "fire",
    "rocket",
    "100",
    "shipit",
];

/// Slack's cap on Frequently Used: four rows.
pub(super) const FREQUENT_MAX: usize = 36;

/// One searchable entry for composer `:emoji` autocomplete: a valid Slack shortcode, plus any
/// non-Slack search terms (GitHub shortcodes and normalized CLDR name) on primary entries so
/// typing `:thinking`, `:rofl`, `:facepalm`, or `:sweden` still finds the emoji while always
/// displaying and inserting Slack's real shortcode.
pub(super) struct AutocompleteEntry {
    pub(super) shortcode: &'static str,
    pub(super) aliases: Vec<String>,
}

/// Strip U+FE0F variation selectors so `iamcal/emoji-data` and `emojis` crate glyphs always match
/// regardless of whether a presentation selector is present.
fn strip_fe0f(s: &str) -> String {
    s.chars().filter(|&c| c != '\u{FE0F}').collect()
}

/// Map every valid Slack (`iamcal/emoji-data`) shortcode -> its exact Unicode glyph.
fn slack_by_name() -> &'static HashMap<&'static str, &'static str> {
    static INDEX: OnceLock<HashMap<&'static str, &'static str>> = OnceLock::new();
    INDEX.get_or_init(|| {
        let mut map = HashMap::with_capacity(SLACK_EMOJIS.len());
        for &(name, glyph) in SLACK_EMOJIS {
            map.entry(name).or_insert(glyph);
        }
        map
    })
}

/// Map every Unicode glyph (both exact and with U+FE0F stripped) -> Slack's canonical primary
/// shortcode (e.g. `"🤔"` -> `"thinking_face"`, `"🤣"` -> `"rolling_on_the_floor_laughing"`).
fn slack_primary_by_unicode() -> &'static HashMap<String, &'static str> {
    static INDEX: OnceLock<HashMap<String, &'static str>> = OnceLock::new();
    INDEX.get_or_init(|| {
        let mut map = HashMap::with_capacity(PRIMARY_COUNT * 2);
        for &(name, glyph) in &SLACK_EMOJIS[..PRIMARY_COUNT] {
            map.entry(glyph.to_owned()).or_insert(name);
            let stripped = strip_fe0f(glyph);
            if stripped != glyph {
                map.entry(stripped).or_insert(name);
            }
        }
        map
    })
}

/// Look up the `emojis` crate metadata record for a Unicode `glyph` (tolerating U+FE0F differences).
pub(super) fn emoji_for_glyph(glyph: &str) -> Option<&'static emojis::Emoji> {
    if let Some(e) = emojis::get(glyph) {
        return Some(e);
    }
    let stripped = strip_fe0f(glyph);
    if stripped != glyph
        && let Some(e) = emojis::get(&stripped)
    {
        return Some(e);
    }
    let with_fe0f = format!("{glyph}\u{FE0F}");
    emojis::get(&with_fe0f)
}

/// The catalog entry a shortcode denotes, under the catalog's own Slack name: `thumbsup` itself,
/// or another name for the same emoji (`+1`, `satisfied` for `laughing`, `facepalm` for
/// `face_palm`).
pub(super) fn lookup(name: &str) -> Option<&'static Emoji> {
    static INDEX: OnceLock<HashMap<&'static emojis::Emoji, Emoji>> = OnceLock::new();
    let index = INDEX.get_or_init(|| {
        let mut index = HashMap::new();
        for (_, _, list) in CATALOG {
            for &name in list {
                if let Some(emoji) = slack_emoji(name) {
                    index.insert(emoji, Emoji { name, emoji });
                }
            }
        }
        index
    });
    slack_emoji(name)
        .or_else(|| crate_emoji(name))
        .and_then(|emoji| index.get(emoji))
}

/// Standalone Fitzpatrick skin-tone swatch shortcodes (`:skin-tone-2:`..`:skin-tone-6:`).
pub(super) fn skin_tone_swatch(name: &str) -> Option<&'static str> {
    Some(match name {
        "skin-tone-2" | "skin_tone_2" => "\u{1F3FB}",
        "skin-tone-3" | "skin_tone_3" => "\u{1F3FC}",
        "skin-tone-4" | "skin_tone_4" => "\u{1F3FD}",
        "skin-tone-5" | "skin_tone_5" => "\u{1F3FE}",
        "skin-tone-6" | "skin_tone_6" => "\u{1F3FF}",
        _ => return None,
    })
}

fn canonical_skin_tone_swatch_name(name: &str) -> Option<&'static str> {
    Some(match name {
        "skin-tone-2" | "skin_tone_2" => "skin-tone-2",
        "skin-tone-3" | "skin_tone_3" => "skin-tone-3",
        "skin-tone-4" | "skin_tone_4" => "skin-tone-4",
        "skin-tone-5" | "skin_tone_5" => "skin-tone-5",
        "skin-tone-6" | "skin_tone_6" => "skin-tone-6",
        _ => return None,
    })
}

/// Normalize an official Unicode CLDR emoji name (e.g. `"man mage"`, `"flag: Sweden"`,
/// `"men’s room"`) into an underscored lowercase lookup key. When `strip_punct` is true,
/// colons and apostrophes are dropped rather than converted into separators.
fn normalize_cldr_name(name: &str, strip_punct: bool) -> String {
    let mut out = String::with_capacity(name.len());
    let mut prev_sep = true;
    for ch in name.chars() {
        if strip_punct && matches!(ch, ':' | '\'' | '\u{2019}') {
            continue;
        }
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_sep = false;
        } else if !prev_sep {
            out.push('_');
            prev_sep = true;
        }
    }
    while out.ends_with('_') {
        out.pop();
    }
    out
}

/// Lazily indexed map over every default/untone emoji in `emojis::iter()`, keyed by GitHub
/// shortcodes and normalized CLDR names — used ONLY to translate non-Slack aliases (like GitHub's
/// `:thinking:` or `:rofl:`) into canonical Slack shortcodes, never to falsely render non-Slack
/// shortcodes on incoming Slack messages.
fn unicode_index() -> &'static HashMap<String, &'static emojis::Emoji> {
    static INDEX: OnceLock<HashMap<String, &'static emojis::Emoji>> = OnceLock::new();
    INDEX.get_or_init(|| {
        let mut map = HashMap::with_capacity(4096);
        let default_emojis = emojis::iter().filter(|emoji| {
            emoji.skin_tone().is_none() || emoji.skin_tone() == Some(emojis::SkinTone::Default)
        });
        for emoji in default_emojis.clone() {
            for shortcode in emoji.shortcodes() {
                map.entry(shortcode.to_owned()).or_insert(emoji);
            }
        }
        for emoji in default_emojis {
            let name = emoji.name();
            let norm = normalize_cldr_name(name, false);
            if !norm.is_empty() {
                map.entry(norm).or_insert(emoji);
            }
            let stripped = normalize_cldr_name(name, true);
            if !stripped.is_empty() {
                map.entry(stripped).or_insert(emoji);
            }
        }
        map
    })
}

/// A GitHub shortcode or normalized Unicode CLDR name in the `emojis` crate.
fn crate_emoji(key: &str) -> Option<&'static emojis::Emoji> {
    emojis::get_by_shortcode(key).or_else(|| unicode_index().get(key).copied())
}

/// Strictly resolve a valid Slack standard shortcode (`iamcal/emoji-data` + `skin-tone-2..6`)
/// into its Unicode glyph. Non-Slack GitHub shortcodes like `"thinking"` or `"rofl"` return
/// `None` so displayed messages match official Slack 1:1.
pub(super) fn slack_glyph(name: &str) -> Option<&'static str> {
    skin_tone_swatch(name).or_else(|| slack_by_name().get(name).copied())
}

/// Strictly resolve a valid Slack shortcode to its `emojis` crate metadata entry (if present in
/// `emojis 0.9`).
pub(super) fn slack_emoji(name: &str) -> Option<&'static emojis::Emoji> {
    slack_glyph(name).and_then(emoji_for_glyph)
}

/// Normalize a base emoji name (no `::skin-tone-N` suffix) to a valid Slack shortcode:
/// - Already-valid Slack shortcodes (including aliases like `thumbsup`, `+1`, `poop`, `flag-us`)
///   are preserved verbatim.
/// - Non-Slack GitHub shortcodes and CLDR names (like `thinking`, `rofl`, `facepalm`, `hugs`,
///   `sweden`, `1st_place_medal`) are mapped via their Unicode glyph to Slack's canonical
///   primary shortcode (`thinking_face`, `rolling_on_the_floor_laughing`, `face_palm`,
///   `hugging_face`, `flag-se`, `first_place_medal`).
pub(super) fn canonical_slack_base(name: &str) -> Option<&'static str> {
    if let Some(swatch) = canonical_skin_tone_swatch_name(name) {
        return Some(swatch);
    }
    if let Some((&valid, _)) = slack_by_name().get_key_value(name) {
        return Some(valid);
    }
    let emoji = crate_emoji(name).or_else(|| {
        let underscored = name.replace('-', "_");
        (underscored != name)
            .then(|| crate_emoji(&underscored))
            .flatten()
    })?;
    let glyph = emoji.as_str();
    let by_unicode = slack_primary_by_unicode();
    by_unicode
        .get(glyph)
        .copied()
        .or_else(|| by_unicode.get(&strip_fe0f(glyph)).copied())
}

/// Precomputed list of every valid Slack standard shortcode for composer `:emoji` autocomplete,
/// enriched with GitHub shortcodes & CLDR names as secondary search terms on primary entries.
pub(super) fn autocomplete_standard_entries() -> &'static [AutocompleteEntry] {
    static ENTRIES: OnceLock<Vec<AutocompleteEntry>> = OnceLock::new();
    ENTRIES.get_or_init(|| {
        let slack_names = slack_by_name();
        let mut entries = Vec::with_capacity(SLACK_EMOJIS.len());
        for (ix, &(shortcode, glyph)) in SLACK_EMOJIS.iter().enumerate() {
            let mut aliases = Vec::new();
            if ix < PRIMARY_COUNT
                && let Some(emoji) = emoji_for_glyph(glyph)
            {
                for gh in emoji.shortcodes() {
                    if gh != shortcode && !slack_names.contains_key(gh) {
                        aliases.push(gh.to_owned());
                    }
                }
                let cldr = normalize_cldr_name(emoji.name(), false);
                if !cldr.is_empty()
                    && cldr != shortcode
                    && !slack_names.contains_key(cldr.as_str())
                    && !aliases.iter().any(|a| a == &cldr)
                {
                    aliases.push(cldr);
                }
            }
            entries.push(AutocompleteEntry { shortcode, aliases });
        }
        entries
    })
}
