//! The theme-free render model of message text: core's mrkdwn spans (and Block Kit's rich
//! text elements, `super::body`) resolved against the workspace into [`Segment`]s, the
//! paragraphs built from them, and the blocks a mrkdwn body splits into. Elements are built
//! from the model at paint time (`super::inline`), so the model is parsed once per message
//! and cached (`super::body`).

use std::hash::{DefaultHasher, Hasher};
use std::ops::Range;

use gpui_kit::assets::IconName;
use gpui_kit::gpui::{Hsla, ImageSource, SharedString};
use linkify::{LinkFinder, LinkKind};
use slackless_core::domain::mrkdwn::{MrkdwnSpan, Style};

use super::super::time::{
    CivilTime, date_label_absolute, format_clock_civil, now_secs, ordinal_suffix, short_date_at,
    slack_time_ago, weekday_name,
};
use super::super::{APP_ICON_SLOT, LinkTarget};
use super::inline::{DEFAULT_FLAGS, RunFlags, mention_flags};
use crate::emoji;
use crate::fixtures::Fixtures;

/// Inline text placeholder for an unresolved user mention (Slack's `.c-missing_text`):
/// non-breaking figure spaces painted on a grey pill wash inside the paragraph so it stays in
/// inline flow; omitted from copied text so clipboard output never contains figure spaces.
pub(in crate::messages) const UNRESOLVED_MENTION_PLACEHOLDER: &str =
    "\u{2007}\u{2007}\u{2007}\u{2007}\u{2007}\u{2007}\u{2007}\u{2007}";

/// What a text run draws as beyond its flags: plain text (inline code in its wash), a website
/// link (underlined when the preference asks), a reference drawn like a link without the
/// underline (channel mentions), a mention chip on its wash, an app chip on the link wash, an
/// unresolved-mention grey placeholder pill, or muted text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::messages) enum Tone {
    Text,
    Link,
    Reference,
    Mention,
    /// A mention addressed to you (your `@name`, `@here` / `@channel`, or a usergroup you belong to): Slack's yellow.
    SelfMention,
    /// An unresolved user mention: inline figure spaces on a neutral grey pill wash.
    UnresolvedMention,
    App,
    Muted,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::messages) struct RunStyle {
    pub(in crate::messages) flags: RunFlags,
    pub(in crate::messages) tone: Tone,
}

impl RunStyle {
    pub(in crate::messages) const fn plain() -> Self {
        Self {
            flags: DEFAULT_FLAGS,
            tone: Tone::Text,
        }
    }

    pub(in crate::messages) const fn with_flags(self, flags: RunFlags) -> Self {
        Self { flags, ..self }
    }
}

/// One text piece of a paragraph: its text, its runs as byte lengths, the link ranges inside
/// it, and a hash of its text for its element id.
pub(in crate::messages) struct TextPiece {
    pub(in crate::messages) text: SharedString,
    pub(in crate::messages) runs: Vec<(usize, RunStyle)>,
    pub(in crate::messages) links: Vec<(Range<usize>, LinkTarget)>,
    pub(in crate::messages) hash: u64,
}

/// One inline chunk of a paragraph: text split at its blank-line runs, a custom emoji image,
/// a link chip, or a color swatch.
pub(in crate::messages) enum Segment {
    Text {
        pieces: Vec<TextPiece>,
        /// A line break at the paragraph's start or end was cut (in a row mixed with images
        /// or chips, it would only add an empty line to the text's own box).
        lead: bool,
        trail: bool,
    },
    Image(ImageSource),
    /// Slack's chip for a link labelled with its own address (a link icon) or for a link to a
    /// message (a speech bubble): the icon and the label on a tinted pill.
    Chip {
        url: SharedString,
        label: SharedString,
        icon: IconName,
        icon_size: f32,
    },
    /// Slack's inline hex color swatch (`#RRGGBB` + rounded color square, `F-SHELL-087`).
    ColorSwatch {
        hex: String,
        color: Hsla,
    },
}

/// The preferences that shape the model of a text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::messages) struct TextOpts {
    /// Render emoji as plain `:shortcode:` text (Preferences > Messages & media).
    pub(in crate::messages) emoji_text: bool,
    /// Block Kit `mrkdwn` `verbatim: true` (`F-COLLAB-758`): skip auto-linking bare URLs.
    pub(in crate::messages) verbatim: bool,
}

/// Accumulates a paragraph's styled text and link ranges, split only at inline images.
#[derive(Default)]
pub(in crate::messages) struct ParagraphBuilder {
    text: String,
    runs: Vec<(usize, RunStyle)>,
    links: Vec<(Range<usize>, LinkTarget)>,
    segments: Vec<Segment>,
}

impl ParagraphBuilder {
    pub(in crate::messages) fn new() -> Self {
        Self::default()
    }

    pub(in crate::messages) fn push_text(&mut self, text: &str, style: RunStyle) {
        if text.is_empty() {
            return;
        }
        self.runs.push((text.len(), style));
        self.text.push_str(text);
    }

    /// A clickable range inside the paragraph's text: `target` over `text`, drawn in `style`.
    pub(in crate::messages) fn push_link(
        &mut self,
        text: &str,
        target: LinkTarget,
        style: RunStyle,
    ) {
        let start = self.text.len();
        self.push_text(text, style);
        self.links.push((start..self.text.len(), target));
    }

    /// Slack's edit marker: a muted, clickable `(edited)` run at the paragraph's end that flows
    /// and wraps with the text, underlines on hover, and opens the edit-history diff viewer.
    /// (A per-run font size is not expressible: one `StyledText` carries a single text size from
    /// its element, so the marker is muted at body size.)
    pub(super) fn push_edited(&mut self) {
        let style = RunStyle {
            tone: Tone::Muted,
            ..RunStyle::plain()
        };
        self.push_text(" ", style);
        self.push_link(
            "(edited)",
            LinkTarget::EditHistory {
                channel: slackless_core::types::ChannelId::from(""),
                ts: slackless_core::types::Ts::from(""),
            },
            style,
        );
    }

    /// An app's inline link chip (`attachment_mention`, e.g. a Jira issue): its title on the
    /// link wash after a slot the paragraph paints the app icon into, one clickable range.
    pub(super) fn push_attachment(&mut self, url: String, label: &str) {
        let start = self.text.len();
        let style = RunStyle {
            tone: Tone::App,
            ..RunStyle::plain()
        };
        self.push_text(APP_ICON_SLOT, style);
        self.push_text(label, style);
        self.links
            .push((start..self.text.len(), LinkTarget::Url(url.into())));
    }

    pub(super) fn push_image(&mut self, image: ImageSource) {
        self.flush();
        self.segments.push(Segment::Image(image));
    }

    pub(super) fn push_chip(
        &mut self,
        url: SharedString,
        label: String,
        icon: IconName,
        icon_size: f32,
    ) {
        self.flush();
        self.segments.push(Segment::Chip {
            url,
            label: label.into(),
            icon,
            icon_size,
        });
    }

    pub(super) fn push_color_swatch(&mut self, hex: String, color: Hsla) {
        self.flush();
        self.segments.push(Segment::ColorSwatch { hex, color });
    }

    pub(super) fn push_unresolved_mention(&mut self) {
        self.push_text(
            UNRESOLVED_MENTION_PLACEHOLDER,
            RunStyle {
                tone: Tone::UnresolvedMention,
                ..RunStyle::plain()
            },
        );
    }

    /// Drop the line breaks the paragraph ends with: Slack starts what follows (a code
    /// block, a quote, a list or the message's end) on its own line without them.
    pub(super) fn trim_trailing_breaks(&mut self) {
        while self.text.ends_with('\n') {
            self.text.pop();
            if let Some(last) = self.runs.last_mut() {
                last.0 -= 1;
                if last.0 == 0 {
                    self.runs.pop();
                }
            }
        }
        let new_len = self.text.len();
        self.links.retain_mut(|(range, _)| {
            if range.start >= new_len {
                return false;
            }
            if range.end > new_len {
                range.end = new_len;
            }
            range.start < range.end
        });
    }

    fn flush(&mut self) {
        if self.text.is_empty() {
            return;
        }
        let text = std::mem::take(&mut self.text);
        let runs = std::mem::take(&mut self.runs);
        let links = std::mem::take(&mut self.links);
        let mut hasher = DefaultHasher::new();
        hasher.write(text.as_bytes());
        self.segments.push(Segment::Text {
            pieces: vec![TextPiece {
                text: text.into(),
                runs,
                links,
                hash: hasher.finish(),
            }],
            lead: false,
            trail: false,
        });
    }

    /// The paragraph's segments, each text split at its blank-line runs (Slack's 8px
    /// `c-mrkdwn__br` block goes between the pieces) and, in a row mixed with images or chips,
    /// its edge line breaks cut.
    pub(super) fn finish(mut self) -> Vec<Segment> {
        self.flush();
        let single = self.segments.len() == 1;
        for segment in &mut self.segments {
            let Segment::Text {
                pieces,
                lead,
                trail,
                ..
            } = segment
            else {
                continue;
            };
            let Some(first) = pieces.first_mut() else {
                continue;
            };
            let text: &str = &first.text;
            let (mut start, mut end) = (0, text.len());
            if !single {
                if text.ends_with('\n') {
                    end -= 1;
                    *trail = true;
                    if let Some(last) = first.runs.last_mut() {
                        last.0 -= 1;
                    }
                }
                if text[start..end].starts_with('\n') {
                    start += 1;
                    *lead = true;
                    if let Some(first_run) = first.runs.first_mut() {
                        first_run.0 -= 1;
                    }
                    for (range, _) in &mut first.links {
                        *range = range.start.saturating_sub(1)..range.end.saturating_sub(1);
                    }
                }
                first.runs.retain(|run| run.0 > 0);
            }
            *pieces = paragraph_break_split(&text[start..end], &first.runs, &first.links);
        }
        self.segments
    }
}

/// `text` as one piece when it has no blank-line run, else one piece per blank-line-free
/// block, with the runs and link ranges sliced to match.
fn paragraph_break_split(
    text: &str,
    runs: &[(usize, RunStyle)],
    links: &[(Range<usize>, LinkTarget)],
) -> Vec<TextPiece> {
    let slice = |range: Range<usize>| {
        let mut out = Vec::new();
        let mut at = 0;
        for &(len, style) in runs {
            let run_end = at + len;
            let (start, end) = (at.max(range.start), run_end.min(range.end));
            if start < end {
                out.push((end - start, style));
            }
            at = run_end;
        }
        let links = links
            .iter()
            .filter_map(|(link, target)| {
                let start = link.start.max(range.start);
                let end = link.end.min(range.end);
                (start < end).then(|| ((start - range.start)..(end - range.start), target.clone()))
            })
            .collect();
        let mut hasher = DefaultHasher::new();
        hasher.write(text[range.clone()].as_bytes());
        TextPiece {
            text: text[range].to_owned().into(),
            runs: out,
            links,
            hash: hasher.finish(),
        }
    };
    let bytes = text.as_bytes();
    let mut pieces = Vec::new();
    let mut start = 0;
    let mut ix = 0;
    while ix < bytes.len() {
        if bytes[ix] != b'\n' {
            ix += 1;
            continue;
        }
        let mut end = ix;
        while end < bytes.len() && bytes[end] == b'\n' {
            end += 1;
        }
        if end - ix >= 2 {
            pieces.push(slice(start..ix));
            start = end;
        }
        ix = end;
    }
    pieces.push(slice(start..text.len()));
    pieces
}

const FULL_MONTHS: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];

fn relative_day_name(time: &CivilTime, now: &CivilTime) -> Option<&'static str> {
    match time.day_index - now.day_index {
        0 => Some("Today"),
        -1 => Some("Yesterday"),
        1 => Some("Tomorrow"),
        _ => None,
    }
}

fn format_clock_secs_civil(time: &CivilTime, second: u32, clock_24h: bool) -> String {
    if clock_24h {
        format!("{:02}:{:02}:{:02}", time.hour, time.minute, second)
    } else {
        let hour12 = match time.hour % 12 {
            0 => 12,
            hour => hour,
        };
        let meridiem = if time.hour < 12 { "AM" } else { "PM" };
        format!("{hour12}:{:02}:{:02} {meridiem}", time.minute, second)
    }
}

fn format_date_medium(time: &CivilTime) -> String {
    let month = FULL_MONTHS[(time.month.saturating_sub(1) as usize).min(11)];
    format!(
        "{month} {}{}, {}",
        time.day,
        ordinal_suffix(time.day),
        time.year
    )
}

fn format_date_long(time: &CivilTime) -> String {
    format!(
        "{}, {}",
        weekday_name(time.day_index),
        format_date_medium(time)
    )
}

fn format_ago(now_unix: i64, timestamp: i64) -> String {
    let elapsed = now_unix.saturating_sub(timestamp);
    if elapsed >= 0 {
        slack_time_ago(elapsed)
    } else {
        let ahead = elapsed.saturating_neg();
        let phrase = slack_time_ago(ahead);
        format!("in {}", phrase.strip_suffix(" ago").unwrap_or(&phrase))
    }
}

/// Format a Slack `<!date^ts^fmt>` / `RichTextElement::Date` token string against explicit
/// local civil times `time` and `now`. Returns `None` when `timestamp <= 0`, `format` is empty,
/// or `format` contains no recognized Slack date token.
pub(super) fn format_slack_date_at(
    timestamp: i64,
    time: &CivilTime,
    now_unix: i64,
    now: &CivilTime,
    format: &str,
    clock_24h: bool,
) -> Option<String> {
    if timestamp <= 0 || format.is_empty() {
        return None;
    }
    let second = u32::try_from(timestamp.rem_euclid(60)).unwrap_or(0);
    let mut out = String::with_capacity(format.len() + 16);
    let mut matched = false;
    let mut rest = format;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        rest = &rest[open..];
        let Some(close) = rest.find('}') else {
            out.push_str(rest);
            rest = "";
            break;
        };
        let token = &rest[1..close];
        let replacement = match token {
            "date_num" => Some(format!(
                "{:04}-{:02}-{:02}",
                time.year, time.month, time.day
            )),
            "date" => Some(format_date_medium(time)),
            "date_short" => Some(short_date_at(time, now)),
            "date_long" => Some(format_date_long(time)),
            "date_pretty" => Some(
                relative_day_name(time, now)
                    .map(str::to_owned)
                    .unwrap_or_else(|| format_date_medium(time)),
            ),
            "date_short_pretty" => Some(
                relative_day_name(time, now)
                    .map(str::to_owned)
                    .unwrap_or_else(|| short_date_at(time, now)),
            ),
            "date_long_pretty" => Some(
                relative_day_name(time, now)
                    .map(str::to_owned)
                    .unwrap_or_else(|| format_date_long(time)),
            ),
            "time" => Some(format_clock_civil(time, clock_24h)),
            "time_secs" => Some(format_clock_secs_civil(time, second, clock_24h)),
            "ago" => Some(format_ago(now_unix, timestamp)),
            _ => None,
        };
        if let Some(formatted) = replacement {
            out.push_str(&formatted);
            matched = true;
            rest = &rest[close + 1..];
        } else {
            out.push('{');
            rest = &rest[1..];
        }
    }
    out.push_str(rest);
    matched.then_some(out)
}

/// Format a Slack `<!date^ts^fmt>` / `RichTextElement::Date` token string in the display
/// timezone, honoring `clock_24h`. Returns `None` if `timestamp <= 0`, `format` is empty, or
/// no recognized Slack date token is present.
pub(in crate::messages) fn format_slack_date(
    timestamp: i64,
    format: &str,
    clock_24h: bool,
) -> Option<String> {
    if timestamp <= 0 || format.is_empty() {
        return None;
    }
    let now_unix = now_secs();
    let time = CivilTime::from_unix(timestamp);
    let now = CivilTime::from_unix(now_unix);
    format_slack_date_at(timestamp, &time, now_unix, &now, format, clock_24h)
}

/// Render a Slack `<!date^ts^fmt^link|fallback>` span or `RichTextElement::Date` element,
/// wrapping the formatted date in a clickable link when `url` is present and non-empty.
#[allow(clippy::too_many_arguments)]
pub(super) fn push_date(
    builder: &mut ParagraphBuilder,
    timestamp: i64,
    format: &str,
    url: Option<&str>,
    fallback: Option<&str>,
    fixtures: &Fixtures,
    opts: TextOpts,
    clock_24h: bool,
) {
    let text = format_slack_date(timestamp, format, clock_24h).unwrap_or_else(|| {
        if let Some(fb) = fallback.filter(|s| !s.is_empty()) {
            fb.to_owned()
        } else if timestamp > 0 {
            date_label_absolute(&CivilTime::from_unix(timestamp))
        } else {
            format.to_owned()
        }
    });
    if let Some(link) = url.filter(|u| !u.is_empty()) {
        push_link(
            builder,
            link.to_owned(),
            text,
            DEFAULT_FLAGS,
            fixtures,
            opts,
        );
    } else {
        builder.push_text(&text, RunStyle::plain());
    }
}

/// One line of mrkdwn as paragraph segments: core's spans resolved against the workspace,
/// with `edited` adding Slack's edit marker at the end.
#[cfg(test)]
pub(in crate::messages) fn line_segments(
    spans: &[MrkdwnSpan],
    fixtures: &Fixtures,
    opts: TextOpts,
    edited: bool,
) -> Vec<Segment> {
    line_segments_with_clock(spans, fixtures, opts, false, edited)
}

/// One line of mrkdwn as paragraph segments, honoring `clock_24h` for `<!date^...>` tokens.
pub(in crate::messages) fn line_segments_with_clock(
    spans: &[MrkdwnSpan],
    fixtures: &Fixtures,
    opts: TextOpts,
    clock_24h: bool,
    edited: bool,
) -> Vec<Segment> {
    let mut builder = ParagraphBuilder::new();
    for span in spans {
        push_span(&mut builder, span, fixtures, opts, clock_24h);
    }
    if edited {
        builder.push_edited();
    }
    builder.finish()
}

fn push_span(
    builder: &mut ParagraphBuilder,
    span: &MrkdwnSpan,
    fixtures: &Fixtures,
    opts: TextOpts,
    clock_24h: bool,
) {
    match span {
        MrkdwnSpan::Text { text, style } => push_words(builder, text, *style, fixtures, opts),
        MrkdwnSpan::Link { url, label, style } => push_link(
            builder,
            url.clone(),
            label.clone().unwrap_or_else(|| url.clone()),
            flags_of(*style),
            fixtures,
            opts,
        ),
        MrkdwnSpan::UserMention { id, label, .. } => {
            let known_user = fixtures.user(id).is_some() || *id == fixtures.self_user;
            let explicit_label = label.as_deref().filter(|l| !l.is_empty());
            if !known_user && explicit_label.is_none() {
                builder.push_unresolved_mention();
                return;
            }
            // Named as the transcript knows the user, else as the text names them.
            let name = if known_user {
                fixtures.mention_name(id)
            } else {
                explicit_label.unwrap_or(id.as_str())
            };
            let style = if *id == fixtures.self_user {
                self_mention_style()
            } else {
                mention_style(true)
            };
            builder.push_link(&format!("@{name}"), LinkTarget::Profile(id.clone()), style);
        }
        MrkdwnSpan::ChannelMention { id, name, .. } => {
            let label = name
                .as_deref()
                .map(|name| format!("#{name}"))
                .or_else(|| {
                    fixtures
                        .conversation(id)
                        .and_then(|conversation| conversation.name.as_deref())
                        .map(|name| format!("#{name}"))
                })
                .unwrap_or_else(|| format!("#{id}"));
            builder.push_link(
                &label,
                LinkTarget::Channel(id.clone()),
                mention_style(false),
            );
        }
        MrkdwnSpan::UsergroupMention { id, handle, .. } => {
            let name = handle
                .as_deref()
                .or_else(|| fixtures.usergroup_handle(id))
                .unwrap_or(id.as_str());
            builder.push_text(
                &format!("@{}", name.trim_start_matches('@')),
                usergroup_mention_style(id, fixtures),
            );
        }
        MrkdwnSpan::Broadcast { range, .. } => {
            builder.push_text(&format!("@{}", range.as_str()), self_mention_style());
        }
        MrkdwnSpan::Emoji { shortcode, style } => {
            push_emoji(builder, shortcode, fixtures, opts, flags_of(*style));
        }
        MrkdwnSpan::Date {
            timestamp,
            format,
            link,
            fallback,
        } => push_date(
            builder,
            *timestamp,
            format,
            link.as_deref(),
            Some(fallback.as_str()),
            fixtures,
            opts,
            clock_24h,
        ),
    }
}

/// The look of an `@mention` / `#channel` chip: semibold link color, on the accent wash
/// (`washed`: user mentions, user groups and specials) or plain (channel references).
pub(super) fn mention_style(washed: bool) -> RunStyle {
    RunStyle {
        flags: mention_flags(),
        tone: if washed {
            Tone::Mention
        } else {
            Tone::Reference
        },
    }
}

/// The look of a mention addressed to you: Slack's yellow highlight in place of the wash.
pub(super) fn self_mention_style() -> RunStyle {
    RunStyle {
        flags: mention_flags(),
        tone: Tone::SelfMention,
    }
}

/// The look of a `@usergroup` mention: yellow when the signed-in user belongs to the group
/// (O(1) lookup against `Fixtures::self_usergroups`), else the regular mention pill.
pub(super) fn usergroup_mention_style(
    id: &slackless_core::types::UsergroupId,
    fixtures: &Fixtures,
) -> RunStyle {
    if fixtures.is_in_usergroup(id) {
        self_mention_style()
    } else {
        mention_style(true)
    }
}

fn flags_of(style: Style) -> RunFlags {
    RunFlags {
        bold: style.contains(Style::BOLD),
        italic: style.contains(Style::ITALIC),
        strike: style.contains(Style::STRIKE),
        code: style.contains(Style::CODE),
        underline: style.contains(Style::UNDERLINE),
        semibold: false,
    }
}

/// Plain words in `style`: inline code keeps its wash; otherwise bare `http(s)://` URLs are
/// auto-linked (Slack auto-links those only, so `www.` hosts, `ftp://` and emails stay text)
/// unless `opts.verbatim` (Block Kit `verbatim: true`).
fn push_words(
    builder: &mut ParagraphBuilder,
    text: &str,
    style: Style,
    fixtures: &Fixtures,
    opts: TextOpts,
) {
    let run = RunStyle::plain().with_flags(flags_of(style));
    if run.flags.code || opts.verbatim {
        builder.push_text(text, run);
        return;
    }
    let mut finder = LinkFinder::new();
    finder.kinds(&[LinkKind::Url]);
    let mut plain_from = 0;
    for link in finder.links(text) {
        let url = link.as_str();
        if !url.starts_with("http://") && !url.starts_with("https://") {
            continue;
        }
        builder.push_text(&text[plain_from..link.start()], run);
        push_link(
            builder,
            url.to_owned(),
            url.to_owned(),
            run.flags,
            fixtures,
            opts,
        );
        plain_from = link.end();
    }
    builder.push_text(&text[plain_from..], run);
}

/// A link inside the paragraph's text: a link-colored run, clickable through its range. Like
/// Slack, a URL posted bare shows as itself, scheme and all, while a link labelled with its
/// own address minus the scheme (`github.com/…`) gets the tinted chip look. `run` is the
/// label's styling (Slack bolds `<url|*Error*>` and links inside `*…*`). Expands `:shortcode:`
/// unicode emoji inside the label (`<url|:bar_chart: Panel>`) so bot links render crisp glyphs.
pub(super) fn push_link(
    builder: &mut ParagraphBuilder,
    url: String,
    label: String,
    run: RunFlags,
    fixtures: &Fixtures,
    opts: TextOpts,
) {
    fn address(s: &str) -> &str {
        s.split_once("://")
            .map_or(s, |(_, rest)| rest)
            .trim_end_matches('/')
    }
    if label != url && address(&label) == address(&url) {
        builder.push_chip(url.into(), label, IconName::Link, 12.);
        return;
    }
    let expanded = if opts.emoji_text {
        label
    } else {
        emoji::replace_shortcodes_for(&label, fixtures)
    };
    builder.push_link(
        &expanded,
        LinkTarget::Url(url.into()),
        RunStyle {
            tone: Tone::Link,
            ..RunStyle::plain()
        }
        .with_flags(run),
    );
}

/// A `:shortcode:`: a glyph run, a custom emoji image, or its literal text (in emoji text
/// mode, or when nothing resolves it).
fn push_emoji(
    builder: &mut ParagraphBuilder,
    shortcode: &str,
    fixtures: &Fixtures,
    opts: TextOpts,
    run: RunFlags,
) {
    let style = RunStyle::plain().with_flags(run);
    if opts.emoji_text {
        builder.push_text(&format!(":{shortcode}:"), style);
        return;
    }
    match emoji::resolve(shortcode, fixtures) {
        emoji::ResolvedEmoji::Glyph(glyph) => builder.push_text(glyph, style),
        emoji::ResolvedEmoji::Image(image) => builder.push_image(image.source()),
        emoji::ResolvedEmoji::Unknown => builder.push_text(&format!(":{shortcode}:"), style),
    }
}

/// mrkdwn split at its ``` fences into `(fenced, text)` pieces: Slack renders fenced text
/// as a pre block, raw, dropping the line break just inside and outside each fence. An
/// unclosed fence stays literal; empty text pieces are left out.
pub(in crate::messages) fn mrkdwn_fences(text: &str) -> Vec<(bool, &str)> {
    let mut pieces = Vec::new();
    let mut rest = text;
    while let Some(open) = rest.find("```") {
        let inner = &rest[open + 3..];
        let Some(close) = inner.find("```") else {
            break;
        };
        let before = &rest[..open];
        pieces.push((false, before.strip_suffix('\n').unwrap_or(before)));
        let code = &inner[..close];
        let code = code.strip_prefix('\n').unwrap_or(code);
        pieces.push((true, code.strip_suffix('\n').unwrap_or(code)));
        let after = &inner[close + 3..];
        rest = after.strip_prefix('\n').unwrap_or(after);
    }
    pieces.push((false, rest));
    pieces.retain(|(fenced, piece)| *fenced || !piece.is_empty());
    pieces
}

/// Strip a Slack mrkdwn blockquote prefix (`>` or `&gt;`) and one optional following space.
pub(in crate::messages) fn strip_quote_prefix(line: &str) -> Option<&str> {
    let rest = line
        .strip_prefix("&gt;")
        .or_else(|| line.strip_prefix('>'))?;
    Some(rest.strip_prefix(' ').unwrap_or(rest))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trim_trailing_breaks_clamps_and_drops_stale_link_ranges_before_edited() {
        let link_style = RunStyle {
            tone: Tone::Link,
            ..RunStyle::plain()
        };
        let mut builder = ParagraphBuilder::new();
        builder.push_link(
            "docs\n\n",
            LinkTarget::Url("https://example.com".into()),
            link_style,
        );
        // A second link composed purely of trailing line breaks must be dropped completely.
        builder.push_link(
            "\n\n",
            LinkTarget::Url("https://dropped.example".into()),
            link_style,
        );
        builder.trim_trailing_breaks();
        builder.push_edited();

        let segments = builder.finish();
        assert_eq!(segments.len(), 1);
        let Segment::Text { pieces, .. } = &segments[0] else {
            panic!("expected single text segment");
        };
        assert_eq!(pieces.len(), 1);
        let piece = &pieces[0];
        assert_eq!(piece.text.as_ref(), "docs (edited)");
        assert_eq!(piece.links.len(), 2);
        assert_eq!(piece.links[0].0, 0..4, "first link must clamp to \"docs\"");
        assert_eq!(
            piece.links[0].1,
            LinkTarget::Url("https://example.com".into())
        );
        assert_eq!(
            piece.links[1].0,
            5..13,
            "edited marker range must cover \"(edited)\" without overlapping the link"
        );
        assert!(matches!(piece.links[1].1, LinkTarget::EditHistory { .. }));
    }

    #[test]
    fn format_slack_date_at_supports_all_tokens_12h_24h_relative_days_and_fallbacks() {
        // 2023-11-14 22:13:20 UTC (Tuesday).
        let ts = 1_700_000_000i64;
        let time = CivilTime::from_unix_with_offset(ts, 0);
        // Same day, 5 minutes later.
        let now_same = ts + 300;
        let now_same_civil = CivilTime::from_unix_with_offset(now_same, 0);
        // One day later (so `time` is Yesterday).
        let now_next = ts + 86_400;
        let now_next_civil = CivilTime::from_unix_with_offset(now_next, 0);
        // One day earlier (so `time` is Tomorrow and 2 hours in the future).
        let now_prev = ts - 86_400;
        let now_prev_civil = CivilTime::from_unix_with_offset(now_prev, 0);
        // Different year (2026-06-01 UTC).
        let now_2026 = 1_780_272_000i64;
        let now_2026_civil = CivilTime::from_unix_with_offset(now_2026, 0);

        assert_eq!(
            format_slack_date_at(ts, &time, now_same, &now_same_civil, "{date_num}", false)
                .as_deref(),
            Some("2023-11-14")
        );
        assert_eq!(
            format_slack_date_at(ts, &time, now_same, &now_same_civil, "{date}", false).as_deref(),
            Some("November 14th, 2023")
        );
        assert_eq!(
            format_slack_date_at(ts, &time, now_same, &now_same_civil, "{date_short}", false)
                .as_deref(),
            Some("Nov 14th")
        );
        assert_eq!(
            format_slack_date_at(ts, &time, now_2026, &now_2026_civil, "{date_short}", false)
                .as_deref(),
            Some("Nov 14th, 2023")
        );
        assert_eq!(
            format_slack_date_at(ts, &time, now_same, &now_same_civil, "{date_long}", false)
                .as_deref(),
            Some("Tuesday, November 14th, 2023")
        );

        // Pretty tokens: Today / Yesterday / Tomorrow / distant date.
        assert_eq!(
            format_slack_date_at(
                ts,
                &time,
                now_same,
                &now_same_civil,
                "{date_short_pretty} at {time}",
                false
            )
            .as_deref(),
            Some("Today at 10:13 PM")
        );
        assert_eq!(
            format_slack_date_at(
                ts,
                &time,
                now_same,
                &now_same_civil,
                "{date_short_pretty} at {time}",
                true
            )
            .as_deref(),
            Some("Today at 22:13")
        );
        assert_eq!(
            format_slack_date_at(
                ts,
                &time,
                now_next,
                &now_next_civil,
                "{date_pretty} / {date_long_pretty}",
                false
            )
            .as_deref(),
            Some("Yesterday / Yesterday")
        );
        assert_eq!(
            format_slack_date_at(
                ts,
                &time,
                now_prev,
                &now_prev_civil,
                "{date_short_pretty}",
                false
            )
            .as_deref(),
            Some("Tomorrow")
        );
        assert_eq!(
            format_slack_date_at(
                ts,
                &time,
                now_2026,
                &now_2026_civil,
                "{date_short_pretty} ({date_long_pretty})",
                false
            )
            .as_deref(),
            Some("Nov 14th, 2023 (Tuesday, November 14th, 2023)")
        );

        // `{time_secs}` in 12h and 24h, plus `{ago}` for past and future.
        assert_eq!(
            format_slack_date_at(
                ts,
                &time,
                now_same,
                &now_same_civil,
                "at {time_secs} ({ago})",
                false
            )
            .as_deref(),
            Some("at 10:13:20 PM (5 minutes ago)")
        );
        assert_eq!(
            format_slack_date_at(ts, &time, now_same, &now_same_civil, "at {time_secs}", true)
                .as_deref(),
            Some("at 22:13:20")
        );
        let now_future = ts - 7_200;
        let now_future_civil = CivilTime::from_unix_with_offset(now_future, 0);
        assert_eq!(
            format_slack_date_at(ts, &time, now_future, &now_future_civil, "{ago}", false)
                .as_deref(),
            Some("in 2 hours")
        );

        // Unknown tokens stay literal around valid tokens; invalid timestamp / empty format -> None.
        assert_eq!(
            format_slack_date_at(
                ts,
                &time,
                now_same,
                &now_same_civil,
                "{custom} {time}",
                true
            )
            .as_deref(),
            Some("{custom} 22:13")
        );
        assert_eq!(
            format_slack_date_at(0, &time, now_same, &now_same_civil, "{date_short}", false),
            None
        );
        assert_eq!(
            format_slack_date_at(-5, &time, now_same, &now_same_civil, "{date_short}", false),
            None
        );
        assert_eq!(
            format_slack_date_at(ts, &time, now_same, &now_same_civil, "", false),
            None
        );
        assert_eq!(
            format_slack_date_at(
                ts,
                &time,
                now_same,
                &now_same_civil,
                "no tokens here",
                false
            ),
            None
        );
    }

    #[test]
    fn mrkdwn_date_span_formats_with_clock_24h_wraps_link_and_falls_back_on_invalid_ts() {
        use slackless_core::domain::mrkdwn::parse_mrkdwn_spans;

        crate::messages::set_timezone_override(Some("UTC"));
        let fixtures = crate::fixtures::load();
        let opts = TextOpts {
            emoji_text: false,
            verbatim: false,
        };

        let raw =
            "Deploy <!date^1700000000^{date_num} at {time}^https://example.com/deploy|Nov 14>";
        let spans = parse_mrkdwn_spans(raw);

        let segs_12h = line_segments_with_clock(&spans, &fixtures, opts, false, false);
        let Segment::Text { pieces, .. } = &segs_12h[0] else {
            panic!("expected single text segment");
        };
        assert_eq!(pieces[0].text.as_ref(), "Deploy 2023-11-14 at 10:13 PM");
        assert_eq!(pieces[0].links.len(), 1);
        assert_eq!(
            pieces[0].links[0],
            (
                7..pieces[0].text.len(),
                LinkTarget::Url("https://example.com/deploy".into())
            )
        );
        assert_eq!(pieces[0].runs.last().map(|(_, s)| s.tone), Some(Tone::Link));

        let segs_24h = line_segments_with_clock(&spans, &fixtures, opts, true, false);
        let Segment::Text { pieces, .. } = &segs_24h[0] else {
            panic!("expected single text segment");
        };
        assert_eq!(pieces[0].text.as_ref(), "Deploy 2023-11-14 at 22:13");
        assert_eq!(pieces[0].links.len(), 1);

        // Invalid timestamp (0) falls back to the fallback label while keeping link wrapping.
        let invalid_spans = parse_mrkdwn_spans(
            "When: <!date^0^{date_short}^https://example.com/fallback|Fallback Date>",
        );
        let segs_fb = line_segments_with_clock(&invalid_spans, &fixtures, opts, false, false);
        let Segment::Text { pieces, .. } = &segs_fb[0] else {
            panic!("expected single text segment");
        };
        assert_eq!(pieces[0].text.as_ref(), "When: Fallback Date");
        assert_eq!(
            pieces[0].links,
            vec![(
                6..19,
                LinkTarget::Url("https://example.com/fallback".into())
            )]
        );

        crate::messages::set_timezone_override(None);
    }
}
