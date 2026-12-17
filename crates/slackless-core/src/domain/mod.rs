//! Front-end-agnostic Slack domain logic shared by GUI and CLI.
//!
//! Pure parsers, serializers, formatters, and cross-platform helpers live here so front-ends stay
//! thin and never diverge on Slack protocol rules, export formats, or update verification.

mod emoji_data;

pub mod calling;
pub mod canvas;
pub mod canvas_doc;
/// Standard Slack emoji shortcode lookup, backed by the repo's `iamcal/emoji-data` table.
pub mod emoji {
    use std::collections::HashSet;
    use std::sync::OnceLock;

    pub use super::emoji_data::{PRIMARY_COUNT, SLACK_EMOJIS};

    /// `wave` from `wave::skin-tone-3`.
    pub fn base_name(shortcode: &str) -> &str {
        shortcode.split("::").next().unwrap_or(shortcode)
    }

    /// Whether `name` is a standalone Fitzpatrick skin-tone swatch shortcode.
    fn is_skin_tone_swatch(name: &str) -> bool {
        matches!(
            name,
            "skin-tone-2"
                | "skin_tone_2"
                | "skin-tone-3"
                | "skin_tone_3"
                | "skin-tone-4"
                | "skin_tone_4"
                | "skin-tone-5"
                | "skin_tone_5"
                | "skin-tone-6"
                | "skin_tone_6"
        )
    }

    /// Lazily built set of every standard Slack (`iamcal/emoji-data`) shortcode.
    fn standard_names() -> &'static HashSet<&'static str> {
        static NAMES: OnceLock<HashSet<&'static str>> = OnceLock::new();
        NAMES.get_or_init(|| SLACK_EMOJIS.iter().map(|&(name, _)| name).collect())
    }

    /// Whether `shortcode` (with optional `::skin-tone-N` suffix) is a valid standard Slack emoji.
    pub fn is_standard_emoji(shortcode: &str) -> bool {
        let base = base_name(shortcode);
        is_skin_tone_swatch(base) || standard_names().contains(base)
    }
}
pub mod huddles;
pub mod lists;
pub mod mrkdwn;
pub mod slash;
pub mod updater;
pub mod webvtt;
