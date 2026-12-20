//! Slack `mrkdwn` escaping, unescaping, shortcode parsing, plain-text conversion, inline span
//! parsing, and [`Doc`] <-> `mrkdwn` serialization/reading.

use std::borrow::Cow;
use std::ops::Range;
use std::sync::Arc;

use crate::types::rich_text::BroadcastRange;
use crate::types::{ChannelId, UserId, UsergroupId};

use super::doc::{Atom, Attrs, Doc, LineKind, Style};
use super::parse::{ParsedDoc, Piece};

pub(super) const FENCE: &str = "```";
pub(super) const SOFT_INDENT: &str = "    ";
const WRAPPERS: [(Style, char); 3] = [
    (Style::BOLD, '*'),
    (Style::ITALIC, '_'),
    (Style::STRIKE, '~'),
];

/// The names a draft's references show as, looked up by the front-end.
pub trait Directory {
    /// The name an `@mention` of `id` shows, without the `@`.
    fn mention(&self, id: &UserId) -> String;
    /// The name a `#channel` reference to `id` shows, without the `#`.
    fn channel_name(&self, id: &ChannelId) -> String;
    /// The handle an `@group` reference to `id` shows, without the `@`.
    fn usergroup_handle(&self, id: &UsergroupId) -> String {
        id.to_string()
    }
    /// How the emoji `shortcode` shows in a draft: its glyph, or `:name:` for custom emoji.
    fn emoji_text(&self, shortcode: &str) -> Option<String>;
}

/// Default [`Directory`] that echoes raw IDs and keeps `:shortcode:` literal.
#[derive(Debug, Default, Clone, Copy)]
pub struct PlainDirectory;

impl Directory for PlainDirectory {
    fn mention(&self, id: &UserId) -> String {
        id.as_str().to_owned()
    }

    fn channel_name(&self, id: &ChannelId) -> String {
        id.as_str().to_owned()
    }

    fn emoji_text(&self, shortcode: &str) -> Option<String> {
        Some(format!(":{shortcode}:"))
    }
}

/// Escape Slack's three mrkdwn control characters (`&`, `<`, `>`); tests only.
#[cfg(any(test, feature = "test-support"))]
pub fn escape_mrkdwn(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    escape_into(&mut out, text);
    out
}

/// Undo Slack's three mrkdwn HTML escapes (`&lt;`, `&gt;`, `&amp;`), zero-copy when no `&` is present.
pub fn unescape_mrkdwn(text: &str) -> Cow<'_, str> {
    if !text.contains('&') {
        return Cow::Borrowed(text);
    }
    Cow::Owned(
        text.replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&amp;", "&"),
    )
}

/// Parse a `:shortcode:` (optionally followed by `:skin-tone-N:`) at the start of `rest`,
/// returning `(bytes_consumed, normalized_shortcode)`.
pub fn parse_shortcode(rest: &str) -> Option<(usize, String)> {
    let tail = rest.strip_prefix(':')?;
    let end = tail.find(':')?;
    let name = &tail[..end];
    let valid = !name.is_empty()
        && name.len() <= 40
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '_' | '+' | '-'));
    if !valid {
        return None;
    }
    let len = end + 2;
    let after = &rest[len..];
    if let Some(tone) = after
        .strip_prefix(":skin-tone-")
        .and_then(|tone| tone.get(..2))
        .filter(|tone| {
            let b = tone.as_bytes();
            (b'2'..=b'6').contains(&b[0]) && b[1] == b':'
        })
    {
        return Some((
            len + ":skin-tone-".len() + 2,
            format!("{name}::skin-tone-{}", &tone[..1]),
        ));
    }
    Some((len, name.to_owned()))
}

/// Replace known `:shortcode:` tokens in `text` using `resolve`.
pub fn replace_shortcodes_with(text: &str, resolve: &dyn Fn(&str) -> Option<String>) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find(':') {
        out.push_str(&rest[..start]);
        rest = &rest[start..];
        match parse_shortcode(rest).and_then(|(len, code)| Some((len, resolve(&code)?))) {
            Some((len, glyph)) => {
                out.push_str(&glyph);
                rest = &rest[len..];
            }
            None => {
                out.push(':');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// One inline span parsed from raw Slack `mrkdwn`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MrkdwnSpan {
    Text {
        text: String,
        style: Style,
    },
    Link {
        url: String,
        label: Option<String>,
        style: Style,
    },
    UserMention {
        id: UserId,
        label: Option<String>,
        style: Style,
    },
    ChannelMention {
        id: ChannelId,
        name: Option<String>,
        style: Style,
    },
    UsergroupMention {
        id: UsergroupId,
        handle: Option<String>,
        style: Style,
    },
    Broadcast {
        range: BroadcastRange,
        style: Style,
    },
    Emoji {
        shortcode: String,
        style: Style,
    },
    Date {
        timestamp: i64,
        format: String,
        link: Option<String>,
        fallback: String,
    },
}

/// Parse inline Slack `mrkdwn` into structured [`MrkdwnSpan`]s (bold, italic, strike, code,
/// links, user/channel/usergroup/broadcast mentions, emoji shortcodes, and `<!date^...>` tokens).
pub fn parse_mrkdwn_spans(text: &str) -> Vec<MrkdwnSpan> {
    let mut out = Vec::new();
    parse_spans_range(text, 0..text.len(), Style::NONE, &mut out);
    out
}

/// Convert raw Slack `mrkdwn` into clean, readable plain text (for CLI output, previews, and search).
pub fn mrkdwn_to_plain(text: &str) -> String {
    mrkdwn_to_plain_with(text, &PlainDirectory)
}

/// Whether `after` (the text following an opening ```` ``` ```` before `\n`) is a single-word
/// language tag such as `rust`, `c++`, `c#`, or `objective-c`, rather than inline code text.
fn is_fence_language_tag(after: &str) -> bool {
    if after.starts_with(char::is_whitespace) {
        return false;
    }
    let tag = after.trim_end();
    let Some(&first) = tag.as_bytes().first() else {
        return false;
    };
    first.is_ascii_alphabetic()
        && tag
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'+' | b'#' | b'.'))
}

/// Extract the language tag from a parsed [`LineKind::Fence`] line (e.g. `"```rust"` -> `Some("rust")`).
pub(super) fn fence_language(raw: &str) -> Option<&str> {
    let rest = raw.strip_prefix(FENCE)?.trim();
    (!rest.is_empty() && !rest.contains('`') && !rest.contains(char::is_whitespace)).then_some(rest)
}

/// Strip the optional leading language-tag line and surrounding fence newlines from the raw text
/// inside a ```` ```...``` ```` block.
fn strip_fence_body(inner: &str, closed: bool) -> &str {
    let body = if let Some(rest) = inner
        .strip_prefix("\r\n")
        .or_else(|| inner.strip_prefix('\n'))
    {
        rest
    } else if let Some((first_line, rest)) = inner.split_once('\n')
        && is_fence_language_tag(first_line.strip_suffix('\r').unwrap_or(first_line))
    {
        rest
    } else {
        inner
    };
    if closed {
        body.strip_suffix("\r\n")
            .or_else(|| body.strip_suffix('\n'))
            .unwrap_or(body)
    } else {
        body
    }
}

/// [`mrkdwn_to_plain`] with `@mentions`, `#channels` and `@usergroups` named through `names`.
///
/// A directory echoes a reference's id for one it does not know (as [`PlainDirectory`] does);
/// such a reference shows the label the text carries instead, else its id. `:shortcode:` emoji
/// stay literal (a front-end with a glyph table expands them afterwards).
pub fn mrkdwn_to_plain_with(text: &str, names: &dyn Directory) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(open) = rest.find(FENCE) {
        append_plain_spans(&rest[..open], names, &mut out);
        let after_open = &rest[open + FENCE.len()..];
        if let Some(close) = after_open.find(FENCE) {
            let body = strip_fence_body(&after_open[..close], true);
            out.push_str(&unescape_mrkdwn(body));
            rest = &after_open[close + FENCE.len()..];
        } else {
            let body = strip_fence_body(after_open, false);
            out.push_str(&unescape_mrkdwn(body));
            return out;
        }
    }
    append_plain_spans(rest, names, &mut out);
    out
}

fn append_plain_spans(text: &str, names: &dyn Directory, out: &mut String) {
    /// What a reference shows as: the name `resolved` through the directory, else the text's own
    /// non-empty `label`, else `id`.
    fn shown<'a>(resolved: &'a str, label: Option<&'a str>, id: &'a str) -> &'a str {
        if resolved != id {
            return resolved;
        }
        label.filter(|label| !label.is_empty()).unwrap_or(id)
    }

    for span in parse_mrkdwn_spans(text) {
        match span {
            MrkdwnSpan::Text { text, .. } => out.push_str(&text),
            MrkdwnSpan::Link { url, label, .. } => {
                out.push_str(label.as_deref().unwrap_or(&url));
            }
            MrkdwnSpan::UserMention { id, label, .. } => {
                out.push('@');
                out.push_str(shown(&names.mention(&id), label.as_deref(), id.as_str()));
            }
            MrkdwnSpan::ChannelMention { id, name, .. } => {
                out.push('#');
                out.push_str(shown(
                    &names.channel_name(&id),
                    name.as_deref(),
                    id.as_str(),
                ));
            }
            MrkdwnSpan::UsergroupMention { id, handle, .. } => {
                let known = names.usergroup_handle(&id);
                let shown = shown(&known, handle.as_deref(), id.as_str());
                if !shown.starts_with('@') {
                    out.push('@');
                }
                out.push_str(shown);
            }
            MrkdwnSpan::Broadcast { range, .. } => {
                out.push('@');
                out.push_str(range.as_str());
            }
            MrkdwnSpan::Emoji { shortcode, .. } => {
                out.push(':');
                out.push_str(&shortcode);
                out.push(':');
            }
            MrkdwnSpan::Date { fallback, .. } => out.push_str(&fallback),
        }
    }
}

fn push_span_text(out: &mut Vec<MrkdwnSpan>, chunk: &str, style: Style) {
    if chunk.is_empty() {
        return;
    }
    if let Some(MrkdwnSpan::Text { text, style: prev }) = out.last_mut()
        && *prev == style
    {
        text.push_str(chunk);
        return;
    }
    out.push(MrkdwnSpan::Text {
        text: chunk.to_owned(),
        style,
    });
}

fn parse_spans_range(line: &str, range: Range<usize>, active: Style, out: &mut Vec<MrkdwnSpan>) {
    let mut literal = range.start;
    let mut at = range.start;
    while at < range.end {
        let byte = line.as_bytes()[at];
        if !matches!(byte, b'<' | b'&' | b':' | b'*' | b'_' | b'~' | b'`') {
            at += 1;
            continue;
        }
        push_span_text(out, &line[literal..at], active);
        let here = at..range.end;
        let consumed = match byte {
            b'<' => parse_span_reference(line, here, active, out),
            b'&' => parse_span_entity(&line[here], active, out),
            b':' => parse_span_emoji(&line[here], active, out),
            b'`' => parse_span_code(&line[here], active, out),
            _ => parse_span_wrapped(line, here, active, out),
        };
        if let Some(len) = consumed {
            literal = at + len;
            at = literal;
        } else {
            literal = at;
            at += 1;
        }
    }
    push_span_text(out, &line[literal..range.end], active);
}

/// Whether `target` is a valid Slack `<url>` reference target: starts with a valid URL scheme
/// (`mailto:` or `<scheme>://`) and contains neither `<` nor whitespace.
fn is_valid_slack_link_target(target: &str) -> bool {
    if target.is_empty() || target.contains('<') || target.chars().any(char::is_whitespace) {
        return false;
    }
    if let Some(rest) = target.strip_prefix("mailto:") {
        return !rest.is_empty();
    }
    if let Some((scheme, rest)) = target.split_once("://") {
        let mut chars = scheme.chars();
        let valid_scheme = chars.next().is_some_and(|c| c.is_ascii_alphabetic())
            && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'));
        return valid_scheme && !rest.is_empty();
    }
    false
}

/// Whether `id` is a valid mention identifier (non-empty, no whitespace, no nested `<`).
fn is_valid_mention_id(id: &str) -> bool {
    !id.is_empty() && !id.contains('<') && !id.chars().any(char::is_whitespace)
}

fn parse_span_reference(
    line: &str,
    range: Range<usize>,
    active: Style,
    out: &mut Vec<MrkdwnSpan>,
) -> Option<usize> {
    let close = line[range.clone()].find('>')?;
    let body = &line[range.start + 1..range.start + close];
    let (target, label) = match body.split_once('|') {
        Some((t, l)) => (t, (!l.is_empty()).then_some(l)),
        None => (body, None),
    };
    if target.contains('<') {
        return None;
    }
    if let Some(id) = target.strip_prefix('@') {
        if !is_valid_mention_id(id) {
            return None;
        }
        out.push(MrkdwnSpan::UserMention {
            id: UserId::from(id),
            label: label.map(|l| unescape_mrkdwn(l).into_owned()),
            style: active,
        });
    } else if let Some(id) = target.strip_prefix('#') {
        if !is_valid_mention_id(id) {
            return None;
        }
        out.push(MrkdwnSpan::ChannelMention {
            id: ChannelId::from(id),
            name: label.map(|l| unescape_mrkdwn(l).into_owned()),
            style: active,
        });
    } else if let Some(id) = target.strip_prefix("!subteam^") {
        if !is_valid_mention_id(id) {
            return None;
        }
        out.push(MrkdwnSpan::UsergroupMention {
            id: UsergroupId::from(id),
            handle: label.map(|l| unescape_mrkdwn(l).into_owned()),
            style: active,
        });
    } else if let Some(rest) = target.strip_prefix("!date^") {
        let mut parts = rest.splitn(3, '^');
        let timestamp = parts.next()?.parse::<i64>().ok()?;
        let format = unescape_mrkdwn(parts.next().unwrap_or_default()).into_owned();
        let link = parts
            .next()
            .filter(|l| !l.is_empty())
            .map(|l| unescape_mrkdwn(l).into_owned());
        let fallback = label
            .map(|l| unescape_mrkdwn(l).into_owned())
            .unwrap_or_else(|| format.clone());
        out.push(MrkdwnSpan::Date {
            timestamp,
            format,
            link,
            fallback,
        });
    } else if let Some(name) = target.strip_prefix('!') {
        let br = match BroadcastRange::from(name) {
            BroadcastRange::Other(_) => return None,
            known => known,
        };
        out.push(MrkdwnSpan::Broadcast {
            range: br,
            style: active,
        });
    } else if is_valid_slack_link_target(target) {
        let (label, style) = styled_link_label(label, active);
        out.push(MrkdwnSpan::Link {
            url: unescape_mrkdwn(target).into_owned(),
            label,
            style,
        });
    } else {
        return None;
    }
    Some(close + 1)
}

/// A link label wrapped whole in `*` / `_` / `~` markers (`<url|*TypeError*>`) loses them and
/// lends its style to the link, as Slack draws a bold link; a label styled any other way (or
/// not at all) stays as written (unescaped exactly once).
fn styled_link_label(label: Option<&str>, active: Style) -> (Option<String>, Style) {
    const WRAPPED: Style = Style::BOLD.with(Style::ITALIC).with(Style::STRIKE);
    let Some(raw) = label else {
        return (None, active);
    };
    let spans = parse_mrkdwn_spans(raw);
    let mut style = Style::NONE;
    let mut text = String::with_capacity(raw.len());
    for span in &spans {
        match span {
            MrkdwnSpan::Text {
                text: chunk,
                style: own,
            } => {
                style = style.with(*own);
                text.push_str(chunk);
            }
            MrkdwnSpan::Emoji {
                shortcode,
                style: own,
            } => {
                style = style.with(*own);
                text.push(':');
                text.push_str(shortcode);
                text.push(':');
            }
            _ => return (Some(unescape_mrkdwn(raw).into_owned()), active),
        }
    }
    let whole = !spans.is_empty()
        && !style.is_plain()
        && WRAPPED.contains(style)
        && spans.iter().all(|span| match span {
            MrkdwnSpan::Text { style: own, .. } | MrkdwnSpan::Emoji { style: own, .. } => {
                *own == style
            }
            _ => false,
        });
    if whole {
        (Some(text), active.with(style))
    } else {
        (Some(unescape_mrkdwn(raw).into_owned()), active)
    }
}

fn parse_span_entity(rest: &str, active: Style, out: &mut Vec<MrkdwnSpan>) -> Option<usize> {
    let (entity, ch) = [("&amp;", "&"), ("&lt;", "<"), ("&gt;", ">")]
        .into_iter()
        .find(|(entity, _)| rest.starts_with(entity))?;
    push_span_text(out, ch, active);
    Some(entity.len())
}

fn parse_span_emoji(rest: &str, active: Style, out: &mut Vec<MrkdwnSpan>) -> Option<usize> {
    let (len, shortcode) = parse_shortcode(rest)?;
    out.push(MrkdwnSpan::Emoji {
        shortcode,
        style: active,
    });
    Some(len)
}

fn parse_span_code(rest: &str, active: Style, out: &mut Vec<MrkdwnSpan>) -> Option<usize> {
    if let Some(after_open) = rest.strip_prefix(FENCE) {
        let close = after_open.find(FENCE)?;
        let body = strip_fence_body(&after_open[..close], true);
        let decoded = unescape_mrkdwn(body);
        push_span_text(out, &decoded, active.with(Style::CODE));
        return Some(FENCE.len() + close + FENCE.len());
    }
    let close = rest[1..].find('`').filter(|len| *len > 0)? + 1;
    let decoded = unescape_mrkdwn(&rest[1..close]);
    push_span_text(out, &decoded, active.with(Style::CODE));
    Some(close + 1)
}

/// Byte length of a valid Slack `<...>` reference starting at `rest[0] == '<'`, or `None` if `<`
/// is literal punctuation (e.g. `a < b`).
fn slack_reference_len(rest: &str) -> Option<usize> {
    let close = rest.find('>')?;
    let body = &rest[1..close];
    let target = body.split_once('|').map_or(body, |(t, _)| t);
    if target.contains('<') {
        return None;
    }
    let valid = if let Some(id) = target
        .strip_prefix('@')
        .or_else(|| target.strip_prefix('#'))
        .or_else(|| target.strip_prefix("!subteam^"))
    {
        is_valid_mention_id(id)
    } else if let Some(date_rest) = target.strip_prefix("!date^") {
        date_rest
            .split('^')
            .next()
            .and_then(|ts| ts.parse::<i64>().ok())
            .is_some()
    } else if let Some(name) = target.strip_prefix('!') {
        !matches!(BroadcastRange::from(name), BroadcastRange::Other(_))
    } else {
        is_valid_slack_link_target(target)
    };
    valid.then_some(close + 1)
}

/// Find the closing inline formatting `marker` in `line[inner_start..end]`, skipping markers
/// embedded inside `` `...` `` inline code spans or valid `<...>` Slack references/links.
fn find_closing_marker(line: &str, inner_start: usize, end: usize, marker: char) -> Option<usize> {
    let is_word = |ch: Option<char>| ch.is_some_and(char::is_alphanumeric);
    let bytes = line.as_bytes();
    let mut i = inner_start;
    while i < end {
        match bytes[i] {
            b'`' => {
                if let Some(rel) = line[i + 1..end].find('`')
                    && rel > 0
                {
                    i = i + 1 + rel + 1;
                    continue;
                }
            }
            b'<' => {
                if let Some(ref_len) = slack_reference_len(&line[i..end]) {
                    i += ref_len;
                    continue;
                }
            }
            _ => {}
        }
        let ch = line[i..end].chars().next()?;
        let next = i + ch.len_utf8();
        if ch == marker
            && line[inner_start..i]
                .chars()
                .next_back()
                .is_some_and(|before| !before.is_whitespace())
            && !is_word(line[next..end].chars().next())
        {
            return Some(i);
        }
        i = next;
    }
    None
}

fn parse_span_wrapped(
    line: &str,
    range: Range<usize>,
    active: Style,
    out: &mut Vec<MrkdwnSpan>,
) -> Option<usize> {
    let marker = line[range.clone()].chars().next()?;
    let (style, _) = WRAPPERS.into_iter().find(|(_, m)| *m == marker)?;
    let is_word = |ch: Option<char>| ch.is_some_and(char::is_alphanumeric);
    let inner_start = range.start + 1;
    let opens = !active.contains(style)
        && !is_word(line[..range.start].chars().next_back())
        && line[inner_start..range.end]
            .chars()
            .next()
            .is_some_and(|ch| !ch.is_whitespace() && ch != marker);
    if !opens {
        return None;
    }
    let close = find_closing_marker(line, inner_start, range.end, marker)?;
    parse_spans_range(line, inner_start..close, active.with(style), out);
    Some(close + 1 - range.start)
}

impl Doc {
    /// The document as Slack mrkdwn, with `&`, `<` and `>` escaped in literal text.
    pub fn to_mrkdwn(&self) -> String {
        self.write_mrkdwn(false)
    }

    /// The document serialized for local draft persistence (`Style::UNDERLINE` preserved as `<u>...</u>`).
    pub fn to_draft(&self) -> String {
        self.write_mrkdwn(true)
    }

    fn write_mrkdwn(&self, keep_underline: bool) -> String {
        let parsed = self.parse();
        let mut out = String::with_capacity(self.text().len() + 16);
        let mut in_fence = false;
        let mut in_code = false;
        let mut code_multiline_fence = false;
        let mut pending_lang: Option<&str> = None;
        let mut emitted = 0usize;
        for (idx, line) in parsed.lines.iter().enumerate() {
            if line.kind == Some(LineKind::Fence) {
                in_fence = !in_fence;
                if in_code {
                    if code_multiline_fence {
                        out.push('\n');
                    }
                    out.push_str(FENCE);
                    in_code = false;
                    code_multiline_fence = false;
                }
                pending_lang = if in_fence {
                    fence_language(&self.text()[line.start..line.end])
                } else {
                    None
                };
                continue;
            }
            let is_code = line.kind == Some(LineKind::Code);
            if in_code && !is_code {
                if code_multiline_fence {
                    out.push('\n');
                }
                out.push_str(FENCE);
                code_multiline_fence = false;
            }
            if emitted > 0 {
                out.push('\n');
            }
            if is_code && !in_code {
                let lang = pending_lang.take();
                let needs_newline = lang.is_some()
                    || (parsed
                        .lines
                        .get(idx + 1)
                        .is_some_and(|next| next.kind == Some(LineKind::Code))
                        && is_fence_language_tag(&self.text()[line.content.clone()]));
                out.push_str(FENCE);
                if let Some(lang) = lang {
                    out.push_str(lang);
                }
                if needs_newline {
                    out.push('\n');
                }
                code_multiline_fence = needs_newline;
            }
            in_code = is_code;
            emitted += 1;
            match line.kind {
                Some(LineKind::Code) => {
                    escape_into(&mut out, &self.text()[line.content.clone()]);
                    continue;
                }
                Some(LineKind::Divider) => {
                    out.push_str("---");
                    continue;
                }
                Some(LineKind::Bullet) => out.push_str("\u{2022} "),
                Some(LineKind::Ordered) => {
                    out.push_str(&self.text()[line.prefix.clone()]);
                }
                Some(LineKind::Soft) => out.push_str(SOFT_INDENT),
                Some(LineKind::Quote) => out.push_str("&gt; "),
                Some(LineKind::Heading(level)) => {
                    for _ in 0..level.max(1) {
                        out.push('#');
                    }
                    out.push(' ');
                }
                Some(LineKind::Fence) | None => {}
            }
            write_inline(
                self,
                &parsed,
                line.content.clone(),
                keep_underline,
                &mut out,
            );
        }
        if in_code {
            if code_multiline_fence {
                out.push('\n');
            }
            out.push_str(FENCE);
        }
        out
    }
}

fn piece_attrs<'a>(piece: &'a Piece<'_>) -> &'a Attrs {
    match piece {
        Piece::Text { attrs, .. } | Piece::Atom { attrs, .. } => attrs,
    }
}

fn write_inline(
    doc: &Doc,
    parsed: &ParsedDoc,
    range: Range<usize>,
    keep_underline: bool,
    out: &mut String,
) {
    let pieces = parsed.pieces(doc, range);
    let mut open: Vec<(Style, &'static str)> = Vec::new();
    let mut i = 0usize;
    while i < pieces.len() {
        let attrs = piece_attrs(&pieces[i]);
        retarget(&mut open, attrs.style, &pieces, i, keep_underline, out);
        if let Some(url) = &attrs.link {
            let start = i;
            let style = attrs.style;
            while i < pieces.len()
                && piece_attrs(&pieces[i]).style == style
                && piece_attrs(&pieces[i]).link.as_deref() == Some(url.as_ref())
            {
                i += 1;
            }
            let group = &pieces[start..i];
            let is_code = style.contains(Style::CODE);
            let bare_url = matches!(
                group,
                [Piece::Text { text, .. }] if *text == url.as_ref()
            );
            out.push('<');
            escape_into(out, url);
            if !bare_url {
                out.push('|');
                if is_code {
                    out.push('`');
                }
                for piece in group {
                    match piece {
                        Piece::Text { text, .. } => escape_into(out, text),
                        Piece::Atom {
                            atom: Atom::Emoji(name),
                            ..
                        } if !is_code => {
                            out.extend([":", name.as_ref(), ":"]);
                        }
                        Piece::Atom { text, .. } => escape_into(out, text),
                    }
                }
                if is_code {
                    out.push('`');
                }
            }
            out.push('>');
            continue;
        }
        match &pieces[i] {
            Piece::Text { text, attrs } => {
                let is_code = attrs.style.contains(Style::CODE);
                if is_code {
                    out.push('`');
                }
                escape_into(out, text);
                if is_code {
                    out.push('`');
                }
            }
            Piece::Atom { atom, .. } => {
                let (before, name, after) = match atom {
                    Atom::User(id) => ("<@", id.as_str(), ">"),
                    Atom::Channel(id) => ("<#", id.as_str(), ">"),
                    Atom::Usergroup(id) => ("<!subteam^", id.as_str(), ">"),
                    Atom::Broadcast(range) => ("<!", range.as_str(), ">"),
                    Atom::Emoji(name) => (":", name.as_ref(), ":"),
                };
                out.extend([before, name, after]);
            }
        }
        i += 1;
    }
    retarget(
        &mut open,
        Style::NONE,
        &pieces,
        pieces.len(),
        keep_underline,
        out,
    );
}

fn retarget(
    open: &mut Vec<(Style, &'static str)>,
    want: Style,
    pieces: &[Piece<'_>],
    idx: usize,
    keep_underline: bool,
    out: &mut String,
) {
    let keep = open
        .iter()
        .position(|(style, _)| !want.contains(*style))
        .unwrap_or(open.len());
    for (_, close_tag) in open.drain(keep..).rev() {
        out.push_str(close_tag);
    }
    for style in [Style::BOLD, Style::ITALIC, Style::STRIKE, Style::UNDERLINE] {
        if want.contains(style)
            && !open.iter().any(|(s, _)| *s == style)
            && let Some((open_tag, close_tag)) =
                style_tags(style, open, pieces, idx, keep_underline, out)
        {
            open.push((style, close_tag));
            out.push_str(open_tag);
        }
    }
}

fn style_tags(
    style: Style,
    outer_open: &[(Style, &'static str)],
    pieces: &[Piece<'_>],
    idx: usize,
    keep_underline: bool,
    out: &str,
) -> Option<(&'static str, &'static str)> {
    match style {
        Style::BOLD => {
            if keep_underline && needs_double_delim(style, '*', outer_open, pieces, idx, out) {
                Some(("**", "**"))
            } else {
                Some(("*", "*"))
            }
        }
        Style::ITALIC => Some(("_", "_")),
        Style::STRIKE => {
            if keep_underline && needs_double_delim(style, '~', outer_open, pieces, idx, out) {
                Some(("~~", "~~"))
            } else {
                Some(("~", "~"))
            }
        }
        Style::UNDERLINE if keep_underline => Some(("<u>", "</u>")),
        _ => None,
    }
}

fn needs_double_delim(
    style: Style,
    marker: char,
    outer_open: &[(Style, &'static str)],
    pieces: &[Piece<'_>],
    idx: usize,
    out: &str,
) -> bool {
    let prev = out.chars().next_back();
    let mut run_end = idx + 1;
    while run_end < pieces.len() {
        let s = piece_attrs(&pieces[run_end]).style;
        if !s.contains(style) || outer_open.iter().any(|(o, _)| !s.contains(*o)) {
            break;
        }
        run_end += 1;
    }
    let next = next_emitted_char(pieces, outer_open, run_end);
    let abuts = |ch: Option<char>| ch.is_some_and(|c| c.is_alphanumeric() || c == marker);
    abuts(prev) || abuts(next)
}

fn next_emitted_char(
    pieces: &[Piece<'_>],
    outer_open: &[(Style, &'static str)],
    run_end: usize,
) -> Option<char> {
    let next = pieces.get(run_end)?;
    let next_attrs = piece_attrs(next);
    if let Some((_, close_tag)) = outer_open
        .iter()
        .rev()
        .find(|(s, _)| !next_attrs.style.contains(*s))
    {
        return close_tag.chars().next();
    }
    for (s, ch) in [
        (Style::BOLD, '*'),
        (Style::ITALIC, '_'),
        (Style::STRIKE, '~'),
        (Style::UNDERLINE, '<'),
    ] {
        if next_attrs.style.contains(s) && !outer_open.iter().any(|(o, _)| *o == s) {
            return Some(ch);
        }
    }
    if next_attrs.link.is_some() {
        return Some('<');
    }
    match next {
        Piece::Text { text, attrs } => {
            if attrs.style.contains(Style::CODE) {
                Some('`')
            } else {
                text.chars().next()
            }
        }
        Piece::Atom { atom, .. } => Some(match atom {
            Atom::Emoji(_) => ':',
            _ => '<',
        }),
    }
}

fn escape_into(out: &mut String, text: &str) {
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            other => out.push(other),
        }
    }
}

/// Read a [`Doc`] back from Slack `mrkdwn` into clean editable Markdown + atoms.
pub fn from_mrkdwn(text: &str, names: &dyn Directory) -> Doc {
    let mut reader = Reader {
        doc: Doc::default(),
        names,
        lines: 0,
    };
    let mut in_code = false;
    let mut list = List::default();
    for raw in text.split('\n') {
        if in_code {
            let (continues, tail) = reader.code_line(raw, false);
            in_code = continues;
            if !in_code {
                reader.begin_line("```");
                if let Some(tail) = tail.filter(|t| !t.is_empty()) {
                    reader.begin_line("");
                    reader.inline(tail, 0..tail.len(), Style::NONE);
                }
            }
            continue;
        }
        let kind = line_kind(raw, &list);
        list = match kind {
            Some((LineKind::Ordered, _)) => List {
                is_open: true,
                number: list.number + 1,
            },
            Some((LineKind::Soft, _)) => list,
            Some((LineKind::Bullet, _)) => List {
                is_open: true,
                number: 0,
            },
            _ => List::default(),
        };
        match kind {
            Some((LineKind::Code, prefix)) => {
                let after = &raw[prefix..];
                if is_fence_language_tag(after) {
                    let lang = after.trim_end();
                    reader.begin_line(&format!("{FENCE}{lang}"));
                    in_code = true;
                } else {
                    reader.begin_line("```");
                    let (continues, tail) = reader.code_line(after, true);
                    in_code = continues;
                    if !in_code {
                        reader.begin_line("```");
                        if let Some(tail) = tail.filter(|t| !t.is_empty()) {
                            reader.begin_line("");
                            reader.inline(tail, 0..tail.len(), Style::NONE);
                        }
                    }
                }
            }
            Some((LineKind::Divider, _)) => reader.begin_line("---"),
            Some((LineKind::Quote, prefix)) => {
                reader.begin_line("> ");
                reader.inline(raw, prefix..raw.len(), Style::NONE);
            }
            Some((LineKind::Heading(level), prefix)) => {
                reader.begin_line(LineKind::Heading(level).markdown_prefix());
                reader.inline(raw, prefix..raw.len(), Style::NONE);
            }
            Some((LineKind::Soft, prefix)) => {
                reader.begin_line(SOFT_INDENT);
                reader.inline(raw, prefix..raw.len(), Style::NONE);
            }
            Some((LineKind::Bullet, prefix)) => {
                reader.begin_line("- ");
                reader.inline(raw, prefix..raw.len(), Style::NONE);
            }
            Some((LineKind::Ordered, prefix)) => {
                reader.begin_line(&raw[..prefix]);
                reader.inline(raw, prefix..raw.len(), Style::NONE);
            }
            Some((LineKind::Fence, _)) | None => {
                reader.begin_line("");
                reader.inline(raw, 0..raw.len(), Style::NONE);
            }
        }
    }
    if in_code {
        reader.begin_line("```");
    }
    reader.doc
}

#[derive(Default)]
struct List {
    is_open: bool,
    number: u32,
}

fn line_kind(raw: &str, list: &List) -> Option<(LineKind, usize)> {
    if raw == "---" {
        return Some((LineKind::Divider, 3));
    }
    if raw.starts_with(FENCE) {
        return Some((LineKind::Code, FENCE.len()));
    }
    if raw.starts_with("&gt; ") {
        return Some((LineKind::Quote, "&gt; ".len()));
    }
    if raw.starts_with("> ") {
        return Some((LineKind::Quote, 2));
    }
    for (level, marker) in [(3u8, "### "), (2, "## "), (1, "# ")] {
        if raw.starts_with(marker) {
            return Some((LineKind::Heading(level), marker.len()));
        }
    }
    for bullet in ["\u{2022} ", "- "] {
        if raw.starts_with(bullet) {
            return Some((LineKind::Bullet, bullet.len()));
        }
    }
    if list.is_open && raw.starts_with(SOFT_INDENT) {
        return Some((LineKind::Soft, SOFT_INDENT.len()));
    }
    let digits = raw.bytes().take_while(u8::is_ascii_digit).count();
    let continues = raw[..digits].parse() == Ok(list.number + 1);
    (continues && raw[digits..].starts_with(". ")).then_some((LineKind::Ordered, digits + 2))
}

struct Reader<'a> {
    doc: Doc,
    names: &'a dyn Directory,
    lines: usize,
}

impl Reader<'_> {
    fn begin_line(&mut self, prefix: &str) {
        if self.lines > 0 {
            self.doc.append("\n");
        }
        self.lines += 1;
        self.doc.append(prefix);
    }

    fn code_line<'a>(&mut self, raw: &'a str, opening_fence: bool) -> (bool, Option<&'a str>) {
        let (code, continues, tail) = raw
            .split_once(FENCE)
            .map_or((raw, true, None), |(code, rest)| (code, false, Some(rest)));
        // A bare opening ```` ``` ```` or closing ```` ``` ```` line carries no code text on that
        // line itself; skip emitting a spurious blank line inside the fenced block while keeping
        // genuine blank interior lines (`!opening_fence && continues`).
        if !code.is_empty() || (!opening_fence && continues) {
            self.begin_line("");
            self.doc.append(&unescape_mrkdwn(code));
        }
        (continues, tail)
    }

    fn inline(&mut self, line: &str, range: Range<usize>, active: Style) {
        let mut literal = range.start;
        let mut at = range.start;
        while at < range.end {
            let byte = line.as_bytes()[at];
            if !matches!(byte, b'<' | b'&' | b':' | b'*' | b'_' | b'~' | b'`') {
                at += 1;
                continue;
            }
            self.doc.append(&line[literal..at]);
            let here = at..range.end;
            let consumed = match byte {
                b'<' => self
                    .underline(line, here.clone(), active)
                    .or_else(|| self.reference(line, here, active)),
                b'&' => self.entity(&line[here]),
                b':' => self.emoji(&line[here]),
                b'`' => self.code(&line[here]),
                _ => self.wrapped(line, here, active),
            };
            literal = at + consumed.unwrap_or(0);
            at = literal.max(at + 1);
        }
        self.doc.append(&line[literal..range.end]);
    }

    fn underline(&mut self, line: &str, range: Range<usize>, active: Style) -> Option<usize> {
        if active.contains(Style::UNDERLINE) || !line[range.clone()].starts_with("<u>") {
            return None;
        }
        let inner_start = range.start + 3;
        let rel_close = line[inner_start..range.end].find("</u>")?;
        if rel_close == 0 {
            return None;
        }
        let close = inner_start + rel_close;
        self.doc.append("<u>");
        self.inline(line, inner_start..close, active.with(Style::UNDERLINE));
        self.doc.append("</u>");
        Some(close + 4 - range.start)
    }

    fn reference(&mut self, line: &str, range: Range<usize>, active: Style) -> Option<usize> {
        let close = line[range.clone()].find('>')?;
        let inner = range.start + 1..range.start + close;
        let body = &line[inner.clone()];
        let (target, label) = match body.split_once('|') {
            Some((target, _)) => (target, Some(inner.start + target.len() + 1..inner.end)),
            None => (body, None),
        };
        if target.contains('<') {
            return None;
        }
        if let Some(id) = target.strip_prefix('@') {
            if !is_valid_mention_id(id) {
                return None;
            }
            let id = UserId::from(id);
            let name = self.names.mention(&id);
            self.doc.append_atom(Atom::User(id), &format!("@{name}"));
        } else if let Some(id) = target.strip_prefix('#') {
            if !is_valid_mention_id(id) {
                return None;
            }
            let id = ChannelId::from(id);
            let name = self.names.channel_name(&id);
            self.doc.append_atom(Atom::Channel(id), &format!("#{name}"));
        } else if let Some(rest) = target.strip_prefix("!subteam^") {
            if !is_valid_mention_id(rest) {
                return None;
            }
            let id = UsergroupId::from(rest);
            let shown = match label.filter(|r| !r.is_empty()) {
                Some(label_range) => {
                    let text = unescape_mrkdwn(&line[label_range]);
                    if text.starts_with('@') {
                        text.into_owned()
                    } else {
                        format!("@{text}")
                    }
                }
                None => format!("@{}", self.names.usergroup_handle(&id)),
            };
            self.doc.append_atom(Atom::Usergroup(id), &shown);
        } else if let Some(rest) = target.strip_prefix("!date^") {
            let mut parts = rest.split('^');
            let _timestamp = parts.next()?.parse::<i64>().ok()?;
            let format = parts.next().unwrap_or_default();
            let fallback = match label.filter(|r| !r.is_empty()) {
                Some(label_range) => unescape_mrkdwn(&line[label_range]).into_owned(),
                None => format.to_owned(),
            };
            self.doc.append(&fallback);
        } else if let Some(name) = target.strip_prefix('!') {
            let range = match BroadcastRange::from(name) {
                BroadcastRange::Other(_) => return None,
                known => known,
            };
            self.doc
                .append_atom(Atom::Broadcast(range), &format!("@{name}"));
        } else if is_valid_slack_link_target(target) {
            let url = unescape_mrkdwn(target);
            match label.filter(|r| !r.is_empty()) {
                Some(label_range) => {
                    self.doc.append("[");
                    self.inline(line, label_range, active);
                    self.doc.append("](");
                    self.doc.append(&url);
                    self.doc.append(")");
                }
                None => {
                    self.doc.append("[");
                    self.doc.append(&url);
                    self.doc.append("](");
                    self.doc.append(&url);
                    self.doc.append(")");
                }
            }
        } else {
            return None;
        }
        Some(close + 1)
    }

    fn entity(&mut self, rest: &str) -> Option<usize> {
        let (entity, ch) = [("&amp;", "&"), ("&lt;", "<"), ("&gt;", ">")]
            .into_iter()
            .find(|(entity, _)| rest.starts_with(entity))?;
        self.doc.append(ch);
        Some(entity.len())
    }

    fn emoji(&mut self, rest: &str) -> Option<usize> {
        let (len, shortcode) = parse_shortcode(rest)?;
        let shown = self.names.emoji_text(&shortcode)?;
        self.doc
            .append_atom(Atom::Emoji(Arc::from(shortcode)), &shown);
        Some(len)
    }

    fn code(&mut self, rest: &str) -> Option<usize> {
        let close = rest[1..].find('`').filter(|len| *len > 0)? + 1;
        self.doc.append("`");
        self.doc.append(&unescape_mrkdwn(&rest[1..close]));
        self.doc.append("`");
        Some(close + 1)
    }

    fn wrapped(&mut self, line: &str, range: Range<usize>, active: Style) -> Option<usize> {
        let marker = line[range.clone()].chars().next()?;
        let (style, _) = WRAPPERS.into_iter().find(|(_, m)| *m == marker)?;
        if active.contains(style) {
            return None;
        }
        if matches!(style, Style::BOLD | Style::STRIKE) {
            let double = if style == Style::BOLD { "**" } else { "~~" };
            if line[range.clone()].starts_with(double) {
                let inner_start = range.start + 2;
                let first = line[inner_start..range.end].chars().next()?;
                if first.is_whitespace() || first == marker {
                    return None;
                }
                let close = find_closing_double(line, inner_start, range.end, double, marker)?;
                self.doc.append(double);
                self.inline(line, inner_start..close, active.with(style));
                self.doc.append(double);
                return Some(close + 2 - range.start);
            }
        }
        let is_word = |ch: Option<char>| ch.is_some_and(char::is_alphanumeric);
        let inner_start = range.start + 1;
        let opens = !is_word(line[..range.start].chars().next_back())
            && line[inner_start..range.end]
                .chars()
                .next()
                .is_some_and(|ch| !ch.is_whitespace() && ch != marker);
        if !opens {
            return None;
        }
        let close = find_closing_marker(line, inner_start, range.end, marker)?;
        let mut buf = [0u8; 4];
        let m = marker.encode_utf8(&mut buf);
        self.doc.append(m);
        self.inline(line, inner_start..close, active.with(style));
        self.doc.append(m);
        Some(close + 1 - range.start)
    }
}

fn find_closing_double(
    line: &str,
    inner_start: usize,
    end: usize,
    double: &str,
    marker: char,
) -> Option<usize> {
    let bytes = line.as_bytes();
    let mut i = inner_start;
    while i + 2 <= end {
        match bytes[i] {
            b'`' => {
                if let Some(rel) = line[i + 1..end].find('`')
                    && rel > 0
                {
                    i = i + 1 + rel + 1;
                    continue;
                }
            }
            b'<' => {
                if let Some(ref_len) = slack_reference_len(&line[i..end]) {
                    i += ref_len;
                    continue;
                }
            }
            _ => {}
        }
        if line[i..end].starts_with(double)
            && line[inner_start..i]
                .chars()
                .next_back()
                .is_some_and(|before| !before.is_whitespace() && before != marker)
        {
            return Some(i);
        }
        let ch = line[i..end].chars().next()?;
        i += ch.len_utf8();
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_date_preserves_optional_link_and_unescapes_segments() {
        let spans = parse_mrkdwn_spans(
            "Meet <!date^1700000000^{date_short_pretty} at {time}^https://example.com/ev?a=1&amp;b=2|Nov 14 &amp; later>",
        );
        assert_eq!(
            spans,
            vec![
                MrkdwnSpan::Text {
                    text: "Meet ".to_owned(),
                    style: Style::NONE,
                },
                MrkdwnSpan::Date {
                    timestamp: 1_700_000_000,
                    format: "{date_short_pretty} at {time}".to_owned(),
                    link: Some("https://example.com/ev?a=1&b=2".to_owned()),
                    fallback: "Nov 14 & later".to_owned(),
                },
            ]
        );

        // Missing or empty link segment yields `link: None`.
        let without_link = parse_mrkdwn_spans("<!date^1700000000^{date_short}|Nov 14>");
        assert_eq!(
            without_link,
            vec![MrkdwnSpan::Date {
                timestamp: 1_700_000_000,
                format: "{date_short}".to_owned(),
                link: None,
                fallback: "Nov 14".to_owned(),
            }]
        );
        let empty_link = parse_mrkdwn_spans("<!date^1700000000^{date_short}^|Nov 14>");
        assert_eq!(empty_link, without_link);

        // Non-numeric timestamp stays literal text.
        let invalid = parse_mrkdwn_spans("<!date^not_a_ts^{date_short}|Nov 14>");
        assert_eq!(
            invalid,
            vec![MrkdwnSpan::Text {
                text: "<!date^not_a_ts^{date_short}|Nov 14>".to_owned(),
                style: Style::NONE,
            }]
        );

        // Plain-text extraction uses fallback even when a link segment is present.
        assert_eq!(
            mrkdwn_to_plain("Due <!date^1700000000^{date}^https://example.com|Nov 14>"),
            "Due Nov 14"
        );
    }

    #[test]
    fn intraword_bold_and_strike_round_trip_through_draft() {
        for (input, styled_offset, plain_offset, expected_style) in [
            ("foo**bar**baz", 5, 1, Style::BOLD),
            ("foo~~bar~~baz", 5, 1, Style::STRIKE),
            ("**foo**bar", 2, 8, Style::BOLD),
            ("foo**bar**", 5, 1, Style::BOLD),
            ("~~foo~~bar", 2, 8, Style::STRIKE),
            ("foo~~bar~~", 5, 1, Style::STRIKE),
        ] {
            let doc = from_mrkdwn(input, &PlainDirectory);
            let draft = doc.to_draft();
            assert_eq!(draft, input, "draft must keep double markers for {input:?}");
            let restored = from_mrkdwn(&draft, &PlainDirectory);
            assert_eq!(restored.text(), input);
            let parsed = restored.parse();
            assert!(
                parsed
                    .attrs_at(&restored, styled_offset)
                    .style
                    .contains(expected_style),
                "expected {expected_style:?} at offset {styled_offset} in {input:?}"
            );
            assert!(
                !parsed
                    .attrs_at(&restored, plain_offset)
                    .style
                    .contains(expected_style),
                "expected plain at offset {plain_offset} in {input:?}"
            );
            assert_eq!(restored.to_draft(), input);
        }

        // Multiple intraword spans separated by punctuation must not misparse across spans.
        let multi = from_mrkdwn("foo**a**, *b*", &PlainDirectory);
        assert_eq!(multi.to_draft(), "foo**a**, *b*");
        let multi_parsed = multi.parse();
        assert!(multi_parsed.attrs_at(&multi, 5).style.contains(Style::BOLD));
        assert!(!multi_parsed.attrs_at(&multi, 8).style.contains(Style::BOLD));
        assert!(
            multi_parsed
                .attrs_at(&multi, 11)
                .style
                .contains(Style::BOLD)
        );

        // Normal standalone `*bold*` and `~strike~` remain single-marker in drafts.
        let standalone = from_mrkdwn("hello *bold* and ~strike~", &PlainDirectory);
        assert_eq!(standalone.to_draft(), "hello *bold* and ~strike~");
    }

    #[test]
    fn linked_atoms_preserve_urls_in_mrkdwn_draft_and_restore() {
        struct EmojiDir;
        impl Directory for EmojiDir {
            fn mention(&self, id: &UserId) -> String {
                match id.as_str() {
                    "U1" => "Alice".into(),
                    other => other.into(),
                }
            }
            fn channel_name(&self, id: &ChannelId) -> String {
                id.as_str().to_owned()
            }
            fn emoji_text(&self, shortcode: &str) -> Option<String> {
                match shortcode {
                    "rocket" => Some("🚀".into()),
                    _ => None,
                }
            }
        }

        let mut emoji_doc = Doc::default();
        emoji_doc.append("[");
        emoji_doc.append_atom(Atom::Emoji(Arc::from("rocket")), "🚀");
        emoji_doc.append("](https://example.com)");
        assert_eq!(emoji_doc.to_mrkdwn(), "<https://example.com|:rocket:>");
        assert_eq!(emoji_doc.to_draft(), "<https://example.com|:rocket:>");
        let emoji_restored = from_mrkdwn(&emoji_doc.to_draft(), &EmojiDir);
        assert_eq!(emoji_restored.text(), "[🚀](https://example.com)");
        assert_eq!(emoji_restored.atoms().len(), 1);
        assert_eq!(
            emoji_restored
                .parse()
                .attrs_at(&emoji_restored, 1)
                .link
                .as_deref(),
            Some("https://example.com")
        );

        let mut mention_doc = Doc::default();
        mention_doc.append("[");
        mention_doc.append_atom(Atom::User(UserId::from("U1")), "@Alice");
        mention_doc.append("](https://example.com)");
        assert_eq!(mention_doc.to_mrkdwn(), "<https://example.com|@Alice>");
        assert_eq!(mention_doc.to_draft(), "<https://example.com|@Alice>");
        let mention_restored = from_mrkdwn(&mention_doc.to_draft(), &EmojiDir);
        assert_eq!(mention_restored.text(), "[@Alice](https://example.com)");
        assert_eq!(
            mention_restored
                .parse()
                .attrs_at(&mention_restored, 1)
                .link
                .as_deref(),
            Some("https://example.com")
        );

        let mut mixed_doc = Doc::default();
        mixed_doc.append("[ship ");
        mixed_doc.append_atom(Atom::Emoji(Arc::from("rocket")), "🚀");
        mixed_doc.append(" with ");
        mixed_doc.append_atom(Atom::User(UserId::from("U1")), "@Alice");
        mixed_doc.append("](https://example.com)");
        assert_eq!(
            mixed_doc.to_mrkdwn(),
            "<https://example.com|ship :rocket: with @Alice>"
        );
    }

    #[test]
    fn mrkdwn_to_plain_strips_triple_backtick_fences_and_preserves_code_verbatim() {
        struct AliceDir;
        impl Directory for AliceDir {
            fn mention(&self, id: &UserId) -> String {
                match id.as_str() {
                    "U1" => "alice".into(),
                    other => other.into(),
                }
            }
            fn channel_name(&self, id: &ChannelId) -> String {
                id.as_str().to_owned()
            }
            fn emoji_text(&self, _shortcode: &str) -> Option<String> {
                None
            }
        }

        // Fenced code block with language tag strips the fence & language line, keeps mrkdwn literal.
        let with_lang = "Check *this*:\n```rust\nlet x = *not bold*;\n// ping <@U1> &amp; a &lt; b\n```\nThanks <@U1>!";
        assert_eq!(
            mrkdwn_to_plain_with(with_lang, &AliceDir),
            "Check this:\nlet x = *not bold*;\n// ping <@U1> & a < b\nThanks @alice!"
        );
        assert_eq!(
            mrkdwn_to_plain("```rust\n*not bold* <@U1>\n```"),
            "*not bold* <@U1>"
        );

        // Fenced code block without language tag.
        assert_eq!(
            mrkdwn_to_plain("```\n*not bold* and <@U1> and `inner`\n```"),
            "*not bold* and <@U1> and `inner`"
        );

        // Inline triple-backtick code block.
        assert_eq!(
            mrkdwn_to_plain("Run ```*not bold* <@U1>``` now"),
            "Run *not bold* <@U1> now"
        );
        assert_eq!(mrkdwn_to_plain("```rust```"), "rust");

        // Unclosed fences (with and without language tag, and inline).
        assert_eq!(
            mrkdwn_to_plain("Before *bold*\n```rust\n*not bold* <@U1>"),
            "Before bold\n*not bold* <@U1>"
        );
        assert_eq!(mrkdwn_to_plain("```\n*not bold* <@U1>"), "*not bold* <@U1>");
        assert_eq!(mrkdwn_to_plain("```*not bold* <@U1>"), "*not bold* <@U1>");

        // Empty fences produce empty output without stray backticks.
        assert_eq!(mrkdwn_to_plain("``````"), "");
        assert_eq!(mrkdwn_to_plain("```\n```"), "");
        assert_eq!(mrkdwn_to_plain("```rust\n```"), "");

        // Single-backtick spans inside fenced blocks do not break the fence.
        assert_eq!(
            mrkdwn_to_plain("```js\nconst s = `hi *not bold* <@U1>`;\n```"),
            "const s = `hi *not bold* <@U1>`;"
        );
    }

    #[test]
    fn from_mrkdwn_preserves_fenced_code_language_tags_and_roundtrips() {
        let input = "```rust\nfn main() {}\n```";
        let doc = from_mrkdwn(input, &PlainDirectory);
        assert_eq!(doc.text(), input);
        let parsed = doc.parse();
        assert_eq!(parsed.lines.len(), 3);
        assert_eq!(parsed.lines[0].kind, Some(LineKind::Fence));
        assert_eq!(
            &doc.text()[parsed.lines[0].start..parsed.lines[0].end],
            "```rust"
        );
        assert_eq!(parsed.lines[1].kind, Some(LineKind::Code));
        assert_eq!(&doc.text()[parsed.lines[1].content.clone()], "fn main() {}");
        assert_eq!(parsed.lines[2].kind, Some(LineKind::Fence));
        assert_eq!(doc.to_mrkdwn(), input);
        assert_eq!(doc.to_draft(), input);

        // Language tags with punctuation like `c++` or `objective-c` are also preserved.
        let cpp = "```c++\nint main() { return 0; }\n```";
        let cpp_doc = from_mrkdwn(cpp, &PlainDirectory);
        assert_eq!(cpp_doc.text(), cpp);
        assert_eq!(cpp_doc.to_mrkdwn(), cpp);

        // Code starting immediately on the opening fence line (not a language tag) is kept as code.
        let no_lang = "```code &lt;T&gt;\nsecond```";
        let no_lang_doc = from_mrkdwn(no_lang, &PlainDirectory);
        assert_eq!(no_lang_doc.text(), "```\ncode <T>\nsecond\n```");
        assert_eq!(no_lang_doc.to_mrkdwn(), no_lang);

        // Multi-line plain code block whose first line looks like a single word still round-trips.
        let single_word_first = Doc::from("```\nalpha\nbeta\n```");
        let mrkdwn = single_word_first.to_mrkdwn();
        assert_eq!(mrkdwn, "```\nalpha\nbeta\n```");
        let restored = from_mrkdwn(&mrkdwn, &PlainDirectory);
        assert_eq!(restored.text(), "```\nalpha\nbeta\n```");
    }
}
