//! Shortcode resolution, skin-tone modifiers, inline rendering, preferences, and search helpers.

use std::collections::HashMap;

use gpui_kit::gpui::{
    AnyElement, ImageSource, IntoElement as _, ParentElement as _, Pixels, Styled as _, div, px,
};
use slackless_core::domain::mrkdwn::replace_shortcodes_with;

use super::catalog::{
    CATALOG, FREQUENT_MAX, autocomplete_standard_entries, canonical_slack_base, emoji_for_glyph,
    lookup, slack_glyph,
};
use super::picker::EmojiChoice;
use crate::blockkit::{Json, serde_json};
use crate::fixtures::{EmojiImage, Fixtures};

/// `wave` from `wave::skin-tone-3`.
pub(crate) fn base_name(shortcode: &str) -> &str {
    shortcode.split("::").next().unwrap_or(shortcode)
}

/// The Slack skin tone (2..=6) a shortcode carries; 1 is the default yellow.
pub(super) fn tone_of(shortcode: &str) -> u8 {
    shortcode
        .split("::")
        .nth(1)
        .and_then(|suffix| suffix.strip_prefix("skin-tone-"))
        .and_then(|tone| tone.parse().ok())
        .filter(|tone| (2..=6).contains(tone))
        .unwrap_or(1)
}

/// `emoji` under Slack skin `tone` (2..=6) when it takes one; its default glyph otherwise
/// (`with_skin_tone` drops the variation selector, as the modifier implies emoji presentation).
pub(super) fn toned(emoji: &'static emojis::Emoji, tone: u8) -> &'static str {
    skin_tone(tone)
        .and_then(|skin| emoji.with_skin_tone(skin))
        .unwrap_or(emoji)
        .as_str()
}

/// The `emojis` crate's skin tone for Slack tone `tone` (2..=6); `None` for the default.
fn skin_tone(tone: u8) -> Option<emojis::SkinTone> {
    match tone {
        2 => Some(emojis::SkinTone::Light),
        3 => Some(emojis::SkinTone::MediumLight),
        4 => Some(emojis::SkinTone::Medium),
        5 => Some(emojis::SkinTone::MediumDark),
        6 => Some(emojis::SkinTone::Dark),
        _ => None,
    }
}

/// The default glyph for a bare Slack shortcode (`palm_tree`, no colons; a skin-tone suffix is
/// ignored), if it is a valid Slack standard emoji (`iamcal/emoji-data`).
pub(crate) fn glyph(shortcode: &str) -> Option<&'static str> {
    slack_glyph(base_name(shortcode))
}

/// Apply Slack skin `tone` (1 = default, 2..=6 = Fitzpatrick) to a valid Slack standard base name.
fn standard_glyph_for(base: &str, tone: u8) -> Option<&'static str> {
    let glyph = slack_glyph(base)?;
    if tone == 1 {
        return Some(glyph);
    }
    Some(emoji_for_glyph(glyph).map_or(glyph, |emoji| toned(emoji, tone)))
}

/// The glyph a valid Slack shortcode displays as, with its `::skin-tone-N` suffix applied.
/// Non-Slack GitHub shortcodes (like `thinking` or `rofl`) return `None` so displayed messages
/// match official Slack 1:1.
pub(crate) fn display_glyph(shortcode: &str) -> Option<String> {
    standard_glyph_for(base_name(shortcode), tone_of(shortcode)).map(str::to_owned)
}

/// Borrowed resolution of a Slack `:shortcode:` against the standard table and a workspace's
/// custom emoji (including custom aliases of standard emoji). Zero heap allocation.
#[derive(Clone, Copy)]
pub(crate) enum ResolvedEmoji<'a> {
    Glyph(&'static str),
    Image(&'a EmojiImage),
    Unknown,
}

impl ResolvedEmoji<'_> {
    /// Whether this shortcode resolved to a standard/aliased glyph or a workspace custom image.
    pub(crate) fn is_known(self) -> bool {
        !matches!(self, Self::Unknown)
    }

    /// The resolved Unicode glyph, if this shortcode maps to a standard emoji (directly or
    /// through a workspace custom alias).
    pub(crate) fn glyph(self) -> Option<&'static str> {
        match self {
            Self::Glyph(glyph) => Some(glyph),
            Self::Image(_) | Self::Unknown => None,
        }
    }
}

/// Follow a custom-emoji alias chain in `fixtures` without allocating.
/// Bounded to guard against cycles if `custom_emoji_aliases` was populated directly.
fn resolve_alias_target<'a>(name: &'a str, fixtures: &'a Fixtures) -> Option<&'a str> {
    let mut current = fixtures.custom_emoji_alias(name)?;
    for _ in 0..16 {
        if current == name {
            return None;
        }
        match fixtures.custom_emoji_alias(current) {
            Some(next) => current = next,
            None => return Some(current),
        }
    }
    None
}

/// Resolve a Slack base emoji `name` (without `::skin-tone-N`) with an explicit skin `tone`
/// (1 = default, 2..=6 = Fitzpatrick) against the standard table, then workspace custom aliases
/// of standard emoji, then workspace custom images.
pub(crate) fn resolve_with_tone<'a>(
    name: &str,
    tone: u8,
    fixtures: &'a Fixtures,
) -> ResolvedEmoji<'a> {
    if let Some(glyph) = standard_glyph_for(name, tone) {
        return ResolvedEmoji::Glyph(glyph);
    }
    if let Some(target) = resolve_alias_target(name, fixtures) {
        let target_tone = if tone != 1 { tone } else { tone_of(target) };
        if let Some(glyph) = standard_glyph_for(base_name(target), target_tone) {
            return ResolvedEmoji::Glyph(glyph);
        }
    }
    if let Some(image) = fixtures.custom_emoji(name) {
        return ResolvedEmoji::Image(image);
    }
    ResolvedEmoji::Unknown
}

/// Single resolution point for a Slack shortcode (`name` or `name::skin-tone-N`, no colons)
/// against the standard table, workspace custom aliases of standard emoji, and workspace custom
/// images. Zero heap allocation.
pub(crate) fn resolve<'a>(shortcode: &str, fixtures: &'a Fixtures) -> ResolvedEmoji<'a> {
    resolve_with_tone(base_name(shortcode), tone_of(shortcode), fixtures)
}

/// Normalize a standard emoji shortcode (preserving any `::skin-tone-N` suffix) into a valid
/// Slack shortcode. Already-valid Slack shortcodes (`thinking_face`, `thumbsup`, `+1`, `flag-se`)
/// stay as-is; GitHub/CLDR aliases (`thinking`, `rofl`, `facepalm`, `hugs`, `sweden`) map to
/// Slack's canonical shortcode (`thinking_face`, `rolling_on_the_floor_laughing`, `face_palm`,
/// `hugging_face`, `flag-se`).
pub(crate) fn canonical_slack_shortcode(shortcode: &str) -> Option<String> {
    let canonical = canonical_slack_base(base_name(shortcode))?;
    let tone = tone_of(shortcode);
    if tone == 1 {
        Some(canonical.to_owned())
    } else {
        Some(format!("{canonical}::skin-tone-{tone}"))
    }
}

fn autocomplete_rank(name: &str, query: &str) -> Option<u8> {
    if query.is_empty() || name == query {
        Some(0)
    } else if name.starts_with(query) {
        Some(1)
    } else if name
        .split(|c: char| !c.is_alphanumeric())
        .any(|word| word.starts_with(query))
    {
        Some(2)
    } else if name.contains(query) {
        Some(3)
    } else {
        None
    }
}

/// Rank composer `:emoji` autocomplete suggestions using workspace custom emoji and official
/// Slack (`iamcal/emoji-data`) shortcodes. Non-Slack GitHub/CLDR aliases (like `thinking`,
/// `rofl`, `facepalm`, `sweden`) are searched as secondary match keys and emit Slack's canonical
/// shortcode so outgoing messages always render for colleagues on official Slack.
pub(crate) fn search_autocomplete_shortcodes<'a>(
    query: &str,
    custom: impl Iterator<Item = &'a str>,
    limit: usize,
) -> Vec<String> {
    let mut best_rank: HashMap<&str, u8> = HashMap::new();
    let mut record = |shortcode: &'a str, rank: u8| {
        best_rank
            .entry(shortcode)
            .and_modify(|prev| *prev = (*prev).min(rank))
            .or_insert(rank);
    };

    for name in custom {
        if let Some(rank) = autocomplete_rank(name, query) {
            record(name, rank);
        }
    }
    for entry in autocomplete_standard_entries() {
        if let Some(rank) = autocomplete_rank(entry.shortcode, query) {
            record(entry.shortcode, rank);
        } else if !query.is_empty()
            && let Some(alias_rank) = entry
                .aliases
                .iter()
                .filter_map(|alias| autocomplete_rank(alias, query))
                .min()
        {
            // Secondary alias match (e.g. `:rofl` -> `rolling_on_the_floor_laughing`):
            // ranks after direct Slack shortcode matches of the same tier.
            record(entry.shortcode, alias_rank + 4);
        }
    }

    let mut ranked: Vec<(&str, u8)> = best_rank.into_iter().collect();
    ranked.sort_unstable_by(|(a_name, a_rank), (b_name, b_rank)| {
        a_rank.cmp(b_rank).then_with(|| a_name.cmp(b_name))
    });
    ranked
        .into_iter()
        .take(limit)
        .map(|(name, _)| name.to_owned())
        .collect()
}

/// One emoji at `size`: the unicode glyph, the workspace custom image, or a literal `:name:`.
pub(crate) fn emoji_element(shortcode: &str, fixtures: &Fixtures, size: Pixels) -> AnyElement {
    EmojiArt::of(shortcode, fixtures).element(size)
}

/// What a shortcode draws as, resolved once so it can be drawn later without the fixtures
/// (a tooltip builder): a glyph, a workspace emoji image, or its `:shortcode:` text.
#[derive(Clone)]
pub(crate) enum EmojiArt {
    Glyph(&'static str),
    Image(ImageSource),
    Text(String),
}

impl EmojiArt {
    pub(crate) fn of(shortcode: &str, fixtures: &Fixtures) -> Self {
        match resolve(shortcode, fixtures) {
            ResolvedEmoji::Glyph(glyph) => Self::Glyph(glyph),
            ResolvedEmoji::Image(image) => Self::Image(image.source()),
            ResolvedEmoji::Unknown => Self::Text(format!(":{shortcode}:")),
        }
    }

    /// The emoji at `size`: a glyph's font size, an image's side.
    pub(crate) fn element(&self, size: Pixels) -> AnyElement {
        match self {
            Self::Glyph(glyph) => div().text_size(size).child(*glyph).into_any_element(),
            // A Picture: animated custom emoji play, as in Slack.
            Self::Image(source) => div()
                .flex_none()
                .size(size)
                .child(crate::media::Picture::new(source.clone()).radius(px(2.)))
                .into_any_element(),
            Self::Text(text) => div().child(text.clone()).into_any_element(),
        }
    }
}

/// A `:shortcode:` (optionally followed by `:skin-tone-N:`) at the start of `rest`: its byte
/// length and the shortcode in Slack's `name::skin-tone-N` form. Core's parser, shared with
/// the CLI; only the name syntax is checked, callers resolve it to a glyph or a custom emoji.
pub(crate) use slackless_core::domain::mrkdwn::parse_shortcode;

/// `text` with known `:shortcode:`s replaced by their glyphs (plain_text with `emoji: true`).
pub(crate) fn replace_shortcodes(text: &str) -> String {
    replace_shortcodes_with(text, &display_glyph)
}

/// `text` with standard and workspace-aliased `:shortcode:`s replaced by their glyphs.
pub(crate) fn replace_shortcodes_for(text: &str, fixtures: &Fixtures) -> String {
    replace_shortcodes_with(text, &|code| {
        resolve(code, fixtures).glyph().map(str::to_owned)
    })
}

/// Slack's Frequently Used from the user's prefs: the `emoji_use` counts (a JSON object, sent
/// JSON-encoded in a string) summed per emoji over skin tones and aliases, most used first with
/// ties by name, at most [`FREQUENT_MAX`]. Names that are neither a standard emoji nor one of
/// the workspace's custom emoji (`is_custom`), say a deleted one, are dropped as Slack drops
/// them. Empty when the pref is absent.
pub(crate) fn frequent_from_prefs(prefs: &Json, is_custom: impl Fn(&str) -> bool) -> Vec<String> {
    let decoded;
    let uses = match prefs.get("emoji_use") {
        Some(Json::String(text)) => {
            decoded = serde_json::from_str::<Json>(text).unwrap_or_default();
            &decoded
        }
        Some(uses) => uses,
        None => return Vec::new(),
    };
    let mut counts: HashMap<&str, u64> = HashMap::new();
    for (name, count) in uses.as_object().into_iter().flatten() {
        let base = base_name(name);
        let name = lookup(base).map_or(base, |emoji| emoji.name);
        let Some(count) = count.as_u64() else {
            continue;
        };
        if glyph(name).is_some() || is_custom(name) {
            *counts.entry(name).or_default() += count;
        }
    }
    let mut ranked: Vec<(&str, u64)> = counts.into_iter().collect();
    ranked.sort_by(|(a, x), (b, y)| y.cmp(x).then_with(|| a.cmp(b)));
    ranked
        .into_iter()
        .take(FREQUENT_MAX)
        .map(|(name, _)| name.to_owned())
        .collect()
}

/// The user's skin tone from Slack's `preferred_skin_tone` pref (`""` or `"2"`..`"6"`): 1, the
/// default yellow, unless a Fitzpatrick tone is set.
pub(crate) fn skin_tone_from_prefs(prefs: &Json) -> u8 {
    prefs
        .get("preferred_skin_tone")
        .and_then(|tone| match tone {
            Json::String(text) => text.parse().ok(),
            tone => tone.as_u64().and_then(|tone| u8::try_from(tone).ok()),
        })
        .filter(|tone| (2..=6).contains(tone))
        .unwrap_or(1)
}

/// Move `picked_name`'s base shortcode to the front of `frequent`, deduplicating and capping at [`FREQUENT_MAX`].
pub(super) fn record_frequent(frequent: &mut Vec<String>, picked_name: &str) {
    let base = base_name(picked_name).to_owned();
    frequent.retain(|name| *name != base);
    frequent.insert(0, base);
    frequent.truncate(FREQUENT_MAX);
}

/// Normalize a user's emoji search query (trimmed, lowercased, spaces to underscores).
pub(super) fn normalize_emoji_query(raw: &str) -> String {
    raw.trim().to_lowercase().replace(' ', "_")
}

/// Shortcode `name` drawn as `emoji` under skin `tone`: Slack's `::skin-tone-N` name and the
/// Fitzpatrick glyph when the emoji takes a tone, else both as they are.
pub(super) fn toned_choice(name: &str, emoji: &'static emojis::Emoji, tone: u8) -> EmojiChoice {
    let toned = skin_tone(tone).and_then(|skin| emoji.with_skin_tone(skin));
    EmojiChoice {
        name: match toned {
            Some(_) => format!("{name}::skin-tone-{tone}"),
            None => name.to_owned(),
        },
        glyph: Some(toned.unwrap_or(emoji).as_str().to_owned()),
    }
}

/// Build an [`EmojiChoice`] for `name` under skin `tone`, resolving standard emojis,
/// workspace custom aliases of standard emojis, and workspace custom images.
pub(super) fn choice_for(name: &str, tone: u8, fixtures: &Fixtures) -> Option<EmojiChoice> {
    match resolve_with_tone(name, tone, fixtures) {
        ResolvedEmoji::Glyph(glyph) => {
            let toned_name = if tone != 1
                && matches!(
                    resolve_with_tone(name, 1, fixtures),
                    ResolvedEmoji::Glyph(base) if base != glyph
                ) {
                format!("{name}::skin-tone-{tone}")
            } else {
                name.to_owned()
            };
            Some(EmojiChoice {
                name: toned_name,
                glyph: Some(glyph.to_owned()),
            })
        }
        ResolvedEmoji::Image(_) => Some(EmojiChoice {
            name: name.to_owned(),
            glyph: None,
        }),
        ResolvedEmoji::Unknown => None,
    }
}

/// Search all standard Slack emoji whose shortcode matches `query`, then those another of whose
/// names matches (a GitHub shortcode or the CLDR name: `party` finds `tada`), then workspace
/// custom emoji (including custom aliases resolved with `tone`).
pub(super) fn search_emoji_choices(query: &str, tone: u8, fixtures: &Fixtures) -> Vec<EmojiChoice> {
    let mut best_by_glyph: HashMap<&'static str, (u8, &'static str)> = HashMap::new();
    let mut record = |glyph: &'static str, shortcode: &'static str, rank: u8| {
        best_by_glyph
            .entry(glyph)
            .and_modify(|prev| {
                if (rank, shortcode.len(), shortcode) < (prev.0, prev.1.len(), prev.1) {
                    *prev = (rank, shortcode);
                }
            })
            .or_insert((rank, shortcode));
    };

    for entry in autocomplete_standard_entries() {
        let Some(base_glyph) = slack_glyph(entry.shortcode) else {
            continue;
        };
        if let Some(rank) = autocomplete_rank(entry.shortcode, query) {
            record(base_glyph, entry.shortcode, rank);
        } else if !query.is_empty()
            && let Some(alias_rank) = entry
                .aliases
                .iter()
                .filter_map(|alias| autocomplete_rank(alias, query))
                .min()
        {
            // Secondary alias/CLDR match ranks after every direct shortcode match.
            record(base_glyph, entry.shortcode, alias_rank + 4);
        }
    }

    // Preserve catalog alias/CLDR matching for entries whose GitHub shortcodes overlap Slack names.
    for (_, _, list) in CATALOG {
        for &name in list {
            if let Some(emoji) = lookup(name)
                && emoji.matches(query)
                && let Some(base_glyph) = slack_glyph(emoji.name)
            {
                let rank = autocomplete_rank(emoji.name, query).unwrap_or(8);
                record(base_glyph, emoji.name, rank);
            }
        }
    }

    let mut ranked: Vec<(u8, &'static str)> = best_by_glyph.into_values().collect();
    ranked.sort_unstable_by(|(a_rank, a_name), (b_rank, b_name)| {
        a_rank.cmp(b_rank).then_with(|| a_name.cmp(b_name))
    });

    ranked
        .into_iter()
        .filter_map(|(_, name)| choice_for(name, tone, fixtures))
        .chain(
            fixtures
                .custom_emoji_names()
                .filter(|name| name.contains(query))
                .filter_map(|name| choice_for(name, tone, fixtures)),
        )
        .collect()
}
