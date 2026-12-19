//! Message bodies as theme-free models: a mrkdwn body's blocks, a Block Kit `rich_text`
//! block's containers, the body model that holds them for one message, and the cache the
//! transcript keeps between frames. Block Kit (`unknown`) blocks render live, in block order,
//! from [`BodyModel::parts`].

use std::cell::RefCell;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::rc::Rc;
use std::sync::Arc;

use gpui_kit::assets::IconName;
use gpui_kit::gpui::SharedString;
use slackless_core::domain::mrkdwn::{parse_mrkdwn_spans, unescape_mrkdwn};
use slackless_core::types::rich_text::{
    ListStyle, RichTextContainer, RichTextElement, RichTextList,
};
use slackless_core::types::{Block, Edited, Message};

use super::super::LinkTarget;
use super::CodeModel;
use super::inline::{flags, hex_color, unicode_glyph};
#[cfg(test)]
use super::model::line_segments;
use super::model::{
    ParagraphBuilder, RunStyle, Segment, TextOpts, Tone, line_segments_with_clock, mention_style,
    mrkdwn_fences, push_date, push_link, self_mention_style, strip_quote_prefix,
    usergroup_mention_style,
};
use crate::fixtures::Fixtures;

/// One block of a mrkdwn body: its text split at ``` fences, then into lines.
pub(in crate::messages) enum MrkdwnBlock {
    Code(CodeModel),
    /// A run of blank lines: Slack's 8px `c-mrkdwn__br` block, not empty text lines.
    Break,
    Line(Vec<Segment>),
    /// Consecutive `>` lines behind one quote bar: `None` is an empty quoted line's gap.
    Quote(Vec<Option<Vec<Segment>>>),
    /// The edit marker on its own line (a body ending in a pre block).
    Edited,
}

/// mrkdwn `text` as the blocks Slack lays out. With `edited`, the marker rides the last line
/// that renders text, or its own line after a closing code block.
#[cfg(test)]
pub(in crate::messages) fn mrkdwn_blocks(
    text: &str,
    fixtures: &Fixtures,
    opts: TextOpts,
    edited: bool,
) -> Vec<MrkdwnBlock> {
    mrkdwn_blocks_with_clock(text, fixtures, opts, false, edited)
}

/// mrkdwn `text` as the blocks Slack lays out, honoring `clock_24h` for `<!date^...>` tokens.
pub(in crate::messages) fn mrkdwn_blocks_with_clock(
    text: &str,
    fixtures: &Fixtures,
    opts: TextOpts,
    clock_24h: bool,
    edited: bool,
) -> Vec<MrkdwnBlock> {
    let pieces = mrkdwn_fences(text);
    let mut blocks = Vec::new();
    for (n, (fenced, piece)) in pieces.iter().enumerate() {
        if *fenced {
            blocks.push(MrkdwnBlock::Code(CodeModel::new(
                unescape_mrkdwn(piece).into_owned(),
                None,
            )));
        } else {
            mrkdwn_lines(
                &mut blocks,
                piece,
                fixtures,
                opts,
                clock_24h,
                edited && n + 1 == pieces.len(),
            );
        }
    }
    if edited && pieces.last().is_some_and(|(fenced, _)| *fenced) {
        blocks.push(MrkdwnBlock::Edited);
    }
    blocks
}

fn mrkdwn_lines(
    blocks: &mut Vec<MrkdwnBlock>,
    text: &str,
    fixtures: &Fixtures,
    opts: TextOpts,
    clock_24h: bool,
    edited: bool,
) {
    let lines: Vec<&str> = text.split('\n').collect();
    let last_text_line = lines
        .iter()
        .rposition(|line| match strip_quote_prefix(line) {
            Some(inner) => !inner.is_empty(),
            None => !line.is_empty(),
        });
    let line = |line: &str, edited: bool| {
        line_segments_with_clock(&parse_mrkdwn_spans(line), fixtures, opts, clock_24h, edited)
    };
    let mut blank = false;
    let mut placed_edited = false;
    let mut i = 0;
    while i < lines.len() {
        if lines[i].is_empty() {
            if !blank {
                blocks.push(MrkdwnBlock::Break);
            }
            blank = true;
            i += 1;
            continue;
        }
        blank = false;
        if strip_quote_prefix(lines[i]).is_some() {
            let mut quoted = Vec::new();
            while i < lines.len() {
                let line = match strip_quote_prefix(lines[i]) {
                    Some("") => None,
                    Some(inner) => {
                        let mark = edited && Some(i) == last_text_line;
                        if mark {
                            placed_edited = true;
                        }
                        Some(line(inner, mark))
                    }
                    None => break,
                };
                quoted.push(line);
                i += 1;
            }
            blocks.push(MrkdwnBlock::Quote(quoted));
            continue;
        }
        let mark = edited && Some(i) == last_text_line;
        if mark {
            placed_edited = true;
        }
        blocks.push(MrkdwnBlock::Line(line(lines[i], mark)));
        i += 1;
    }
    if edited && !placed_edited {
        blocks.push(MrkdwnBlock::Edited);
    }
}

/// One container of a Block Kit `rich_text` block, as paragraph segments.
pub(in crate::messages) enum Container {
    Paragraph(Vec<Segment>),
    /// `(marker, text)` per item that renders; `indent` is the nesting depth.
    List {
        indent: u32,
        ordered: bool,
        items: Vec<(SharedString, Vec<Segment>)>,
    },
    Quote(Vec<Segment>),
    Code(CodeModel),
    Header {
        level: u8,
        /// A rule of space above, unless the header is the block's first container.
        space_above: bool,
        segments: Vec<Segment>,
    },
    Divider,
}

/// The containers of a `rich_text` block. With `edited`, the final container's plain text (a
/// section, or a list's last item) carries the edit marker inline at its end; boxed text
/// (quotes) and code blocks leave it to the body's own trailing line.
#[cfg(test)]
pub(in crate::messages) fn containers(
    elements: &[RichTextContainer],
    fixtures: &Fixtures,
    opts: TextOpts,
    edited: bool,
) -> Vec<Container> {
    containers_with_clock(elements, fixtures, opts, false, edited)
}

/// The containers of a `rich_text` block, honoring `clock_24h` for `RichTextElement::Date`.
pub(in crate::messages) fn containers_with_clock(
    elements: &[RichTextContainer],
    fixtures: &Fixtures,
    opts: TextOpts,
    clock_24h: bool,
    edited: bool,
) -> Vec<Container> {
    elements
        .iter()
        .enumerate()
        .filter_map(|(n, container)| {
            let edited = edited && n + 1 == elements.len();
            match container {
                RichTextContainer::Section(section) => {
                    let segments = paragraph(&section.elements, fixtures, opts, clock_24h, edited)?;
                    Some(Container::Paragraph(segments))
                }
                RichTextContainer::List(list) => {
                    let items = list_items(list, fixtures, opts, clock_24h, edited);
                    (!items.is_empty()).then_some(Container::List {
                        indent: list.indent.unwrap_or(0),
                        ordered: matches!(list.style, ListStyle::Ordered),
                        items,
                    })
                }
                RichTextContainer::Quote(quote) => {
                    let segments = paragraph(&quote.elements, fixtures, opts, clock_24h, false)?;
                    Some(Container::Quote(segments))
                }
                RichTextContainer::Preformatted(preformatted) => {
                    Some(Container::Code(CodeModel::preformatted(preformatted)))
                }
                RichTextContainer::Header(header) => {
                    let segments = paragraph(&header.elements, fixtures, opts, clock_24h, false)?;
                    Some(Container::Header {
                        level: header.level.unwrap_or(2).clamp(1, 3),
                        space_above: n > 0,
                        segments,
                    })
                }
                RichTextContainer::Divider(_) => Some(Container::Divider),
                RichTextContainer::Unknown { .. } => None,
            }
        })
        .collect()
}

/// A paragraph of rich-text elements as segments, `None` when nothing renders.
fn paragraph(
    elements: &[RichTextElement],
    fixtures: &Fixtures,
    opts: TextOpts,
    clock_24h: bool,
    edited: bool,
) -> Option<Vec<Segment>> {
    let mut builder = ParagraphBuilder::new();
    for element in elements {
        push_element(&mut builder, element, fixtures, opts, clock_24h);
    }
    builder.trim_trailing_breaks();
    if edited {
        builder.push_edited();
    }
    let segments = builder.finish();
    (!segments.is_empty()).then_some(segments)
}

fn list_items(
    list: &RichTextList,
    fixtures: &Fixtures,
    opts: TextOpts,
    clock_24h: bool,
    edited: bool,
) -> Vec<(SharedString, Vec<Segment>)> {
    let ordered = matches!(list.style, ListStyle::Ordered);
    let offset = list.offset.unwrap_or(0) as usize;
    let last = list.elements.len();
    list.elements
        .iter()
        .enumerate()
        .filter_map(|(n, item)| {
            let RichTextContainer::Section(section) = item else {
                return None;
            };
            let paragraph = paragraph(
                &section.elements,
                fixtures,
                opts,
                clock_24h,
                edited && n + 1 == last,
            )?;
            let marker = if ordered {
                format!("{}.", offset.saturating_add(n).saturating_add(1))
            } else {
                "•".to_owned()
            };
            Some((marker.into(), paragraph))
        })
        .collect()
}

fn push_element(
    builder: &mut ParagraphBuilder,
    element: &RichTextElement,
    fixtures: &Fixtures,
    opts: TextOpts,
    clock_24h: bool,
) {
    let style = |style: Option<&slackless_core::types::TextStyle>| {
        RunStyle::plain().with_flags(flags(style))
    };
    let muted = RunStyle {
        tone: Tone::Muted,
        ..RunStyle::plain()
    };
    match element {
        // Inline code gets the same wash as mrkdwn's backticks.
        RichTextElement::Text(el) => builder.push_text(&el.text, style(el.style.as_ref())),
        RichTextElement::Link(el) => {
            let label = el.text.clone().unwrap_or_else(|| el.url.clone());
            let run = flags(el.style.as_ref());
            // Slack draws a link inside backticks as plain code, not a link.
            if run.code {
                builder.push_text(&label, RunStyle::plain().with_flags(run));
            } else {
                push_link(builder, el.url.clone(), label, run, fixtures, opts);
            }
        }
        RichTextElement::User(el) => {
            if fixtures.user(&el.user_id).is_none() && el.user_id != fixtures.self_user {
                builder.push_unresolved_mention();
            } else {
                let label = format!("@{}", fixtures.mention_name(&el.user_id));
                let style = if el.user_id == fixtures.self_user {
                    self_mention_style()
                } else {
                    mention_style(true)
                };
                builder.push_link(&label, LinkTarget::Profile(el.user_id.clone()), style);
            }
        }
        RichTextElement::Channel(el) => {
            let label = fixtures
                .conversation(&el.channel_id)
                .and_then(|conversation| conversation.name.as_deref())
                .map(|name| format!("#{name}"))
                .unwrap_or_else(|| format!("#{}", el.channel_id));
            builder.push_link(
                &label,
                LinkTarget::Channel(el.channel_id.clone()),
                mention_style(false),
            );
        }
        RichTextElement::Usergroup(el) => {
            let label = fixtures
                .usergroup_handle(&el.usergroup_id)
                .map(|handle| format!("@{handle}"))
                .unwrap_or_else(|| "@group".to_owned());
            builder.push_text(&label, usergroup_mention_style(&el.usergroup_id, fixtures));
        }
        RichTextElement::Team(_) => builder.push_text("@workspace", muted),
        RichTextElement::Broadcast(el) => {
            builder.push_text(&format!("@{}", el.range.as_str()), self_mention_style());
        }
        RichTextElement::Emoji(el) => {
            let run = style(el.style.as_ref());
            if opts.emoji_text {
                builder.push_text(&format!(":{}:", el.name), run);
            } else if let Some(glyph) = el.unicode.as_deref().and_then(unicode_glyph) {
                builder.push_text(&glyph, run);
            } else {
                let resolved = match el.skin_tone.filter(|t| (2..=6).contains(t)) {
                    Some(tone) => crate::emoji::resolve_with_tone(
                        crate::emoji::base_name(&el.name),
                        tone,
                        fixtures,
                    ),
                    None => crate::emoji::resolve(&el.name, fixtures),
                };
                match resolved {
                    crate::emoji::ResolvedEmoji::Glyph(glyph) => builder.push_text(glyph, run),
                    crate::emoji::ResolvedEmoji::Image(image) => builder.push_image(image.source()),
                    crate::emoji::ResolvedEmoji::Unknown => {
                        builder.push_text(&format!(":{}:", el.name), run);
                    }
                }
            }
        }
        RichTextElement::Date(el) => push_date(
            builder,
            el.timestamp,
            &el.format,
            el.url.as_deref(),
            el.fallback.as_deref(),
            fixtures,
            opts,
            clock_24h,
        ),
        RichTextElement::Color(el) => match hex_color(&el.value) {
            Some(color) => builder.push_color_swatch(el.value.clone(), color),
            None => builder.push_text(&el.value, RunStyle::plain()),
        },
        RichTextElement::MessageMention(el) => {
            // Slack's chip for a link to a message: a speech bubble and "Author in #channel",
            // opening the message (its thread, for a reply).
            let author = el
                .author_id
                .as_ref()
                .and_then(|user| fixtures.user(user))
                .map(|user| fixtures.name_of(user).to_owned());
            let place = fixtures
                .conversation(&el.channel_id)
                .and_then(|conversation| conversation.name.as_ref())
                .map(|name| format!("#{name}"));
            let label = match (author, place) {
                (Some(author), Some(place)) => format!("{author} in {place}"),
                (Some(label), None) | (None, Some(label)) => label,
                (None, None) => el.text.clone().unwrap_or_else(|| "a message".to_owned()),
            };
            match &el.url {
                Some(url) => {
                    builder.push_chip(url.clone().into(), label, IconName::MessageCircle, 15.)
                }
                None => builder.push_text(
                    &label,
                    RunStyle {
                        tone: Tone::Reference,
                        ..RunStyle::plain()
                    },
                ),
            }
        }
        RichTextElement::AttachmentMention(el) => {
            builder.push_attachment(el.url.clone(), el.text.as_deref().unwrap_or(&el.url));
        }
        RichTextElement::Canvas(_) => builder.push_text("[canvas]", muted),
        RichTextElement::Unknown { .. } => {}
    }
}

/// Whether `message` is a locally preserved deleted message.
pub(crate) fn is_deleted_ghost(message: &Message) -> bool {
    message
        .extra
        .get(crate::bridge::DELETED_EXTRA_KEY)
        .and_then(|v| v.as_bool())
        == Some(true)
}

/// Whether the body's final rendered paragraph is plain text: a rich-text section or list
/// at the end of the blocks, or the mrkdwn fallback when no block renders anything. Slack's
/// edit marker rides inline at that paragraph's end; any other body (Block Kit block,
/// attachment, image) puts the marker on its own line after the body.
pub(in crate::messages) fn body_ends_in_text(message: &Message) -> bool {
    if !message.attachments.is_empty() {
        return false;
    }
    let fallback_text = message
        .blocks
        .iter()
        .all(|block| matches!(block, Block::RichText(rich) if rich.elements.is_empty()))
        && !message.text.trim().is_empty();
    let ends_in_paragraph = matches!(
        message.blocks.last(),
        Some(Block::RichText(rich))
            if matches!(
                rich.elements.last(),
                // After a list Slack puts the edit marker on its own line.
                Some(RichTextContainer::Section(_))
            )
    );
    fallback_text || ends_in_paragraph
}

/// One `rich_text` block's containers, a pre-parsed Block Kit table, or a Block Kit block
/// (rendered live, from the message).
pub(in crate::messages) enum BodyPart {
    Rich(Vec<Container>),
    Table(Rc<crate::blockkit::ParsedTable>),
    DataTable(Rc<crate::blockkit::ParsedDataTable>),
    Kit,
}

/// A message's text modeled once: one part per block, the mrkdwn fallback (modeled when
/// first needed: only a body no block renders anything falls back to it) and whether the
/// edit marker rides the body's last paragraph.
pub(in crate::messages) struct BodyModel {
    pub(in crate::messages) parts: Vec<BodyPart>,
    pub(in crate::messages) edited_inline: bool,
    /// The message was edited (the marker rides inline or on its own line).
    pub(in crate::messages) edited: bool,
    clock_24h: bool,
    fallback: RefCell<Option<Rc<Vec<MrkdwnBlock>>>>,
    text: String,
}

impl BodyModel {
    #[cfg(test)]
    pub(in crate::messages) fn new(message: &Message, fixtures: &Fixtures, opts: TextOpts) -> Self {
        Self::new_with_clock(message, fixtures, opts, false)
    }

    pub(in crate::messages) fn new_with_clock(
        message: &Message,
        fixtures: &Fixtures,
        opts: TextOpts,
        clock_24h: bool,
    ) -> Self {
        let edited = message.edited.is_some();
        let edited_inline = edited && body_ends_in_text(message);
        let last_block = message.blocks.len().saturating_sub(1);
        Self {
            parts: message
                .blocks
                .iter()
                .enumerate()
                .map(|(ix, block)| match block {
                    Block::RichText(rich) => BodyPart::Rich(containers_with_clock(
                        &rich.elements,
                        fixtures,
                        opts,
                        clock_24h,
                        edited_inline && ix == last_block,
                    )),
                    Block::Unknown { r#type, raw } if r#type == "table" => {
                        BodyPart::Table(crate::blockkit::parse_cached_table_block(raw))
                    }
                    Block::Unknown { r#type, raw } if r#type == "data_table" => {
                        BodyPart::DataTable(crate::blockkit::parse_cached_data_table_block(raw))
                    }
                    Block::Unknown { .. } => BodyPart::Kit,
                })
                .collect(),
            edited_inline,
            clock_24h,
            fallback: RefCell::new(None),
            text: message.text.clone(),
            edited,
        }
    }

    /// The mrkdwn fallback, carrying the edit marker when the body does not put it on its
    /// own trailing line.
    pub(in crate::messages) fn fallback(
        &self,
        fixtures: &Fixtures,
        opts: TextOpts,
    ) -> Rc<Vec<MrkdwnBlock>> {
        self.fallback
            .borrow_mut()
            .get_or_insert_with(|| {
                Rc::new(mrkdwn_blocks_with_clock(
                    &self.text,
                    fixtures,
                    opts,
                    self.clock_24h,
                    self.edited_inline,
                ))
            })
            .clone()
    }
}

/// Evict the least-recently-used ~25% of entries when `map` reaches `max_entries`, avoiding
/// full-cache cliff stalls while keeping eviction amortized O(1).
pub(super) fn evict_lru<K, V>(
    map: &mut HashMap<K, V>,
    max_entries: usize,
    last_used: impl Fn(&V) -> u64,
) where
    K: Eq + Hash,
{
    if map.len() < max_entries {
        return;
    }
    let evict_count = (max_entries / 4).max(1);
    let mut ticks: Vec<u64> = map.values().map(&last_used).collect();
    if evict_count >= ticks.len() {
        map.clear();
        return;
    }
    let (_, cutoff, _) = ticks.select_nth_unstable(evict_count);
    let cutoff = *cutoff;
    map.retain(|_, v| last_used(v) >= cutoff);
    if map.len() >= max_entries {
        map.retain(|_, v| last_used(v) > cutoff);
    }
}

thread_local! {
    /// The Block Kit text modeled this session, by text and `verbatim`, against the
    /// workspace data and emoji preference the memo holds; least-recently-used entries evict
    /// incrementally when full.
    static MRKDWN: RefCell<Option<MrkdwnMemo>> = const { RefCell::new(None) };
    /// Modeled `rich_text` containers for attachments, tables, and nested Block Kit blocks.
    static RICH_TEXT_CONTAINERS: RefCell<Option<RichTextMemo>> = const { RefCell::new(None) };
}

struct CachedMrkdwn {
    blocks: Rc<Vec<MrkdwnBlock>>,
    last_used: u64,
}

struct MrkdwnMemo {
    fixtures: Arc<Fixtures>,
    emoji_text: bool,
    clock_24h: bool,
    tz_gen: u64,
    /// Modeled blocks by text, one table per `verbatim` value.
    blocks: [HashMap<String, CachedMrkdwn>; 2],
    tick: u64,
}

/// Texts kept per `verbatim` value before evicting least-recently-used entries.
const MRKDWN_MEMO_CAP: usize = 2048;

/// Block Kit text objects (sections, contexts, attachment text) re-render every frame: their
/// mrkdwn is modeled once per text (and `verbatim`) while the workspace data, emoji mode, clock
/// preference, and display timezone hold, the way [`BodyCache`] models a message body once.
pub(in crate::messages) fn memoized_mrkdwn(
    text: &str,
    verbatim: bool,
    fixtures: &Arc<Fixtures>,
    emoji_text: bool,
    clock_24h: bool,
) -> Rc<Vec<MrkdwnBlock>> {
    let tz_gen = super::super::time::timezone_generation();
    MRKDWN.with(|memo| {
        let mut memo = memo.borrow_mut();
        // Names, custom emoji, and date spans resolve through the workspace data, preferences,
        // and display timezone.
        let stale = memo.as_ref().is_some_and(|known| {
            !known.fixtures.shares_data(fixtures)
                || known.emoji_text != emoji_text
                || known.clock_24h != clock_24h
                || known.tz_gen != tz_gen
        });
        if stale {
            *memo = None;
        }
        let known = memo.get_or_insert_with(|| MrkdwnMemo {
            fixtures: fixtures.clone(),
            emoji_text,
            clock_24h,
            tz_gen,
            blocks: Default::default(),
            tick: 0,
        });
        known.tick += 1;
        let now = known.tick;
        let texts = &mut known.blocks[usize::from(verbatim)];
        if let Some(entry) = texts.get_mut(text) {
            entry.last_used = now;
            return entry.blocks.clone();
        }
        let blocks = Rc::new(mrkdwn_blocks_with_clock(
            text,
            fixtures,
            TextOpts {
                emoji_text,
                verbatim,
            },
            clock_24h,
            false,
        ));
        evict_lru(texts, MRKDWN_MEMO_CAP, |entry| entry.last_used);
        texts.insert(
            text.to_owned(),
            CachedMrkdwn {
                blocks: blocks.clone(),
                last_used: now,
            },
        );
        blocks
    })
}

const RICH_TEXT_MEMO_CAP: usize = 2048;

struct CachedRichContainers {
    elements: Vec<RichTextContainer>,
    containers: Rc<Vec<Container>>,
    last_used: u64,
}

struct RichTextMemo {
    fixtures: Arc<Fixtures>,
    emoji_text: bool,
    clock_24h: bool,
    tz_gen: u64,
    /// Modeled containers by structural hash of `elements`, one table per `edited` value.
    entries: [HashMap<u64, CachedRichContainers>; 2],
    tick: u64,
}

fn hash_text_style(style: Option<&slackless_core::types::TextStyle>, state: &mut impl Hasher) {
    if let Some(s) = style {
        1u8.hash(state);
        let bits = u8::from(s.bold)
            | (u8::from(s.italic) << 1)
            | (u8::from(s.strike) << 2)
            | (u8::from(s.code) << 3)
            | (u8::from(s.underline) << 4)
            | (u8::from(s.highlight) << 5)
            | (u8::from(s.client_highlight) << 6)
            | (u8::from(s.unlink) << 7);
        bits.hash(state);
    } else {
        0u8.hash(state);
    }
}

fn hash_rich_elements(elements: &[RichTextElement], state: &mut impl Hasher) {
    elements.len().hash(state);
    for element in elements {
        std::mem::discriminant(element).hash(state);
        match element {
            RichTextElement::Text(el) => {
                el.text.hash(state);
                hash_text_style(el.style.as_ref(), state);
            }
            RichTextElement::Link(el) => {
                el.url.hash(state);
                el.text.hash(state);
                hash_text_style(el.style.as_ref(), state);
            }
            RichTextElement::User(el) => {
                el.user_id.hash(state);
                hash_text_style(el.style.as_ref(), state);
            }
            RichTextElement::Channel(el) => {
                el.channel_id.hash(state);
                hash_text_style(el.style.as_ref(), state);
            }
            RichTextElement::Usergroup(el) => {
                el.usergroup_id.hash(state);
                hash_text_style(el.style.as_ref(), state);
            }
            RichTextElement::Team(el) => {
                el.team_id.hash(state);
                hash_text_style(el.style.as_ref(), state);
            }
            RichTextElement::Broadcast(el) => {
                el.range.hash(state);
                hash_text_style(el.style.as_ref(), state);
            }
            RichTextElement::Emoji(el) => {
                el.name.hash(state);
                el.unicode.hash(state);
                el.skin_tone.hash(state);
                hash_text_style(el.style.as_ref(), state);
            }
            RichTextElement::Date(el) => {
                el.timestamp.hash(state);
                el.format.hash(state);
                el.url.hash(state);
                el.fallback.hash(state);
            }
            RichTextElement::Color(el) => el.value.hash(state),
            RichTextElement::MessageMention(el) => {
                el.channel_id.hash(state);
                el.message_ts.hash(state);
                el.author_id.hash(state);
                el.text.hash(state);
                el.url.hash(state);
            }
            RichTextElement::Canvas(el) => el.file_id.hash(state),
            RichTextElement::AttachmentMention(el) => {
                el.url.hash(state);
                el.text.hash(state);
                hash_text_style(el.style.as_ref(), state);
                el.extra.len().hash(state);
                for (k, v) in &el.extra {
                    k.hash(state);
                    crate::blockkit::hash_json(v, state);
                }
            }
            RichTextElement::Unknown { r#type, raw } => {
                r#type.hash(state);
                crate::blockkit::hash_json(raw, state);
            }
        }
    }
}

fn hash_rich_containers(elements: &[RichTextContainer], state: &mut impl Hasher) {
    elements.len().hash(state);
    for container in elements {
        std::mem::discriminant(container).hash(state);
        match container {
            RichTextContainer::Section(section) => hash_rich_elements(&section.elements, state),
            RichTextContainer::List(list) => {
                list.style.as_str().hash(state);
                list.indent.hash(state);
                list.offset.hash(state);
                list.border.hash(state);
                hash_rich_containers(&list.elements, state);
            }
            RichTextContainer::Quote(quote) => {
                quote.border.hash(state);
                hash_rich_elements(&quote.elements, state);
            }
            RichTextContainer::Preformatted(pre) => {
                pre.border.hash(state);
                pre.language.hash(state);
                hash_rich_elements(&pre.elements, state);
            }
            RichTextContainer::Header(header) => {
                header.level.hash(state);
                hash_rich_elements(&header.elements, state);
            }
            RichTextContainer::Divider(_) => {}
            RichTextContainer::Unknown { r#type, raw } => {
                r#type.hash(state);
                crate::blockkit::hash_json(raw, state);
            }
        }
    }
}

fn rich_text_containers_hash(elements: &[RichTextContainer]) -> u64 {
    let mut hasher = std::hash::DefaultHasher::new();
    hash_rich_containers(elements, &mut hasher);
    hasher.finish()
}

/// Modeled [`containers_with_clock`] for a nested or attachment `rich_text` block, cached by
/// structural hash (verified by exact equality on hit) while workspace data, emoji mode, and
/// clock preference hold.
pub(in crate::messages) fn memoized_containers(
    elements: &[RichTextContainer],
    fixtures: &Arc<Fixtures>,
    emoji_text: bool,
    clock_24h: bool,
    edited: bool,
) -> Rc<Vec<Container>> {
    let key = rich_text_containers_hash(elements);
    let tz_gen = super::super::time::timezone_generation();
    RICH_TEXT_CONTAINERS.with(|memo| {
        let mut memo = memo.borrow_mut();
        let stale = memo.as_ref().is_some_and(|known| {
            !known.fixtures.shares_data(fixtures)
                || known.emoji_text != emoji_text
                || known.clock_24h != clock_24h
                || known.tz_gen != tz_gen
        });
        if stale {
            *memo = None;
        }
        let known = memo.get_or_insert_with(|| RichTextMemo {
            fixtures: fixtures.clone(),
            emoji_text,
            clock_24h,
            tz_gen,
            entries: Default::default(),
            tick: 0,
        });
        known.tick += 1;
        let now = known.tick;
        let table = &mut known.entries[usize::from(edited)];
        if let Some(entry) = table.get_mut(&key)
            && entry.elements == elements
        {
            entry.last_used = now;
            return entry.containers.clone();
        }
        let built = Rc::new(containers_with_clock(
            elements,
            fixtures,
            TextOpts {
                emoji_text,
                verbatim: false,
            },
            clock_24h,
            edited,
        ));
        if !table.contains_key(&key) {
            evict_lru(table, RICH_TEXT_MEMO_CAP, |entry| entry.last_used);
        }
        table.insert(
            key,
            CachedRichContainers {
                elements: elements.to_vec(),
                containers: built.clone(),
                last_used: now,
            },
        );
        built
    })
}

/// Bodies modeled so far, by message allocation: a hit is the same `Rc<Message>` with the
/// same edit, modeled against the same workspace data, emoji mode, and clock preference.
#[derive(Default)]
pub(crate) struct BodyCache {
    fixtures: Option<Arc<Fixtures>>,
    emoji_text: Option<bool>,
    clock_24h: Option<bool>,
    tz_gen: Option<u64>,
    entries: HashMap<usize, CachedBody>,
    tick: u64,
}

/// One cached body: the message it was modeled from (held, so its allocation cannot be
/// reused for another message while the entry lives), the edit it carried, and the model.
struct CachedBody {
    message: Rc<Message>,
    edited: Option<Edited>,
    model: Rc<BodyModel>,
    last_used: u64,
}

/// Entries kept before evicting least-recently-used bodies.
const MAX_BODIES: usize = 512;

#[cfg(test)]
thread_local! {
    static BODY_CACHE_HITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static BODY_CACHE_MISSES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn reset_body_cache_stats_for_test() {
    BODY_CACHE_HITS.with(|c| c.set(0));
    BODY_CACHE_MISSES.with(|c| c.set(0));
}

#[cfg(test)]
pub(crate) fn body_cache_stats_for_test() -> (usize, usize) {
    (
        BODY_CACHE_HITS.with(std::cell::Cell::get),
        BODY_CACHE_MISSES.with(std::cell::Cell::get),
    )
}

impl BodyCache {
    #[cfg(test)]
    pub(crate) fn reset_stats_for_test() {
        reset_body_cache_stats_for_test();
    }

    #[cfg(test)]
    pub(crate) fn stats_for_test() -> (usize, usize) {
        body_cache_stats_for_test()
    }
    /// Drop all cached body models (e.g. when switching threads or clearing a panel).
    pub(crate) fn clear(&mut self) {
        self.entries.clear();
        self.fixtures = None;
        self.emoji_text = None;
        self.clock_24h = None;
        self.tz_gen = None;
        self.tick = 0;
    }

    /// The message's body model, modeled on a miss. Every entry is dropped when the
    /// workspace data, emoji mode, clock preference, or display timezone changes, since names,
    /// emoji, and date spans resolve through them.
    pub(in crate::messages) fn get_or_insert(
        &mut self,
        message: &Rc<Message>,
        fixtures: &Arc<Fixtures>,
        emoji_text: bool,
        clock_24h: bool,
    ) -> Rc<BodyModel> {
        let tz_gen = super::super::time::timezone_generation();
        if !self
            .fixtures
            .as_ref()
            .is_some_and(|known| known.shares_data(fixtures))
            || self.emoji_text != Some(emoji_text)
            || self.clock_24h != Some(clock_24h)
            || self.tz_gen != Some(tz_gen)
        {
            self.fixtures = Some(fixtures.clone());
            self.emoji_text = Some(emoji_text);
            self.clock_24h = Some(clock_24h);
            self.tz_gen = Some(tz_gen);
            self.entries.clear();
            self.tick = 0;
        }
        self.tick += 1;
        let now = self.tick;
        let key = Rc::as_ptr(message) as usize;
        if let Some(cached) = self.entries.get_mut(&key)
            && Rc::ptr_eq(&cached.message, message)
            && cached.edited == message.edited
        {
            #[cfg(test)]
            BODY_CACHE_HITS.with(|c| c.set(c.get() + 1));
            cached.last_used = now;
            return cached.model.clone();
        }
        #[cfg(test)]
        BODY_CACHE_MISSES.with(|c| c.set(c.get() + 1));
        if !self.entries.contains_key(&key) {
            evict_lru(&mut self.entries, MAX_BODIES, |entry| entry.last_used);
        }
        let model = Rc::new(BodyModel::new_with_clock(
            message,
            fixtures,
            TextOpts {
                emoji_text,
                verbatim: false,
            },
            clock_24h,
        ));
        self.entries.insert(
            key,
            CachedBody {
                message: message.clone(),
                edited: message.edited.clone(),
                model: model.clone(),
                last_used: now,
            },
        );
        model
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use slackless_core::types::rich_text::{EmojiElement, RichTextSection, TextElement};

    #[test]
    fn rich_text_emoji_catalog_fallback_and_list_offset_numbering() {
        assert_eq!(unicode_glyph(""), None);
        assert_eq!(unicode_glyph("d800"), None);
        assert_eq!(unicode_glyph("110000"), None);
        assert_eq!(unicode_glyph("1f389").as_deref(), Some("🎉"));

        let fixtures = crate::fixtures::load();
        let elements = vec![
            RichTextContainer::Section(RichTextSection {
                elements: vec![RichTextElement::Emoji(EmojiElement {
                    name: "wave".into(),
                    unicode: None,
                    skin_tone: Some(3),
                    style: None,
                })],
            }),
            RichTextContainer::List(RichTextList {
                style: ListStyle::Ordered,
                indent: Some(1),
                offset: Some(4),
                border: None,
                elements: vec![
                    RichTextContainer::Section(RichTextSection {
                        elements: vec![RichTextElement::Text(TextElement {
                            text: "fifth".into(),
                            style: None,
                        })],
                    }),
                    RichTextContainer::Section(RichTextSection {
                        elements: vec![RichTextElement::Text(TextElement {
                            text: "sixth".into(),
                            style: None,
                        })],
                    }),
                ],
            }),
        ];

        let containers = containers(
            &elements,
            &fixtures,
            TextOpts {
                emoji_text: false,
                verbatim: false,
            },
            false,
        );
        assert_eq!(containers.len(), 2);
        match &containers[0] {
            Container::Paragraph(segments) => {
                let joined: String = segments
                    .iter()
                    .filter_map(|s| match s {
                        Segment::Text { pieces, .. } => {
                            Some(pieces.iter().map(|p| p.text.as_ref()).collect::<String>())
                        }
                        _ => None,
                    })
                    .collect();
                assert_eq!(joined, "👋🏼");
            }
            _ => panic!("expected Paragraph for emoji section"),
        }
        match &containers[1] {
            Container::List {
                indent,
                ordered,
                items,
            } => {
                assert_eq!(*indent, 1, "list offset must not inflate horizontal indent");
                assert!(*ordered);
                let markers: Vec<&str> = items.iter().map(|(m, _)| m.as_ref()).collect();
                assert_eq!(markers, vec!["5.", "6."]);
            }
            _ => panic!("expected List"),
        }
    }

    #[test]
    fn mention_tones_and_unresolved_placeholders_match_slack() {
        use slackless_core::domain::mrkdwn::parse_mrkdwn_spans;
        use slackless_core::types::rich_text::{
            BroadcastElement, BroadcastRange, UserElement, UsergroupElement,
        };
        use slackless_core::types::{UserId, Usergroup, UsergroupId};

        let mut fixtures = crate::fixtures::load();
        let me = fixtures.self_user.clone();
        let other = fixtures
            .users_mut()
            .iter()
            .find(|u| u.id != me)
            .expect("peer user in fixtures")
            .id
            .clone();
        let unknown = UserId::from("U0B6YBCJ5G");
        let my_group = UsergroupId::from("S0MYGRP");
        let other_group = UsergroupId::from("S0OTHGRP");
        let my_ug = Usergroup {
            id: my_group.clone(),
            handle: "checkout".into(),
            name: "Checkout".into(),
            ..Default::default()
        };
        fixtures.usergroups.push(my_ug);
        fixtures.self_usergroups.insert(my_group.clone());
        // Even if `extra["users"]` were present without `self_usergroups` membership, the O(1)
        // `self_usergroups` set is the source of truth.
        let mut other_ug = Usergroup {
            id: other_group.clone(),
            handle: "design".into(),
            name: "Design".into(),
            ..Default::default()
        };
        other_ug.extra.insert(
            "users".into(),
            crate::blockkit::serde_json::json!([me.as_str()]),
        );
        fixtures.usergroups.push(other_ug);

        let opts = TextOpts {
            emoji_text: false,
            verbatim: false,
        };
        let inspect_single_run = |segments: &[Segment]| -> Tone {
            assert_eq!(
                segments.len(),
                1,
                "every mention kind must stay inside one inline text segment"
            );
            let Segment::Text { pieces, .. } = &segments[0] else {
                panic!("expected Segment::Text");
            };
            assert_eq!(pieces.len(), 1);
            pieces[0].runs[0].1.tone
        };

        // (case, rich-text element, mrkdwn source, expected tone)
        let cases: [(&str, RichTextElement, String, Tone); 8] = [
            (
                "self mention",
                RichTextElement::User(UserElement {
                    user_id: me.clone(),
                    style: None,
                }),
                format!("<@{me}>"),
                Tone::SelfMention,
            ),
            (
                "other user mention",
                RichTextElement::User(UserElement {
                    user_id: other.clone(),
                    style: None,
                }),
                format!("<@{other}>"),
                Tone::Mention,
            ),
            (
                "unresolved user mention",
                RichTextElement::User(UserElement {
                    user_id: unknown.clone(),
                    style: None,
                }),
                format!("<@{unknown}>"),
                Tone::UnresolvedMention,
            ),
            (
                "broadcast @here",
                RichTextElement::Broadcast(BroadcastElement {
                    range: BroadcastRange::Here,
                    style: None,
                }),
                "<!here>".into(),
                Tone::SelfMention,
            ),
            (
                "broadcast @channel",
                RichTextElement::Broadcast(BroadcastElement {
                    range: BroadcastRange::Channel,
                    style: None,
                }),
                "<!channel>".into(),
                Tone::SelfMention,
            ),
            (
                "broadcast @everyone",
                RichTextElement::Broadcast(BroadcastElement {
                    range: BroadcastRange::Everyone,
                    style: None,
                }),
                "<!everyone>".into(),
                Tone::SelfMention,
            ),
            (
                "usergroup in self_usergroups",
                RichTextElement::Usergroup(UsergroupElement {
                    usergroup_id: my_group.clone(),
                    style: None,
                }),
                format!("<!subteam^{my_group}|@checkout>"),
                Tone::SelfMention,
            ),
            (
                "usergroup not in self_usergroups",
                RichTextElement::Usergroup(UsergroupElement {
                    usergroup_id: other_group.clone(),
                    style: None,
                }),
                format!("<!subteam^{other_group}|@design>"),
                Tone::Mention,
            ),
        ];

        for (case, element, mrkdwn, expected_tone) in cases {
            let rich = containers(
                &[RichTextContainer::Section(RichTextSection {
                    elements: vec![element],
                })],
                &fixtures,
                opts,
                false,
            );
            let Container::Paragraph(rich_segs) = &rich[0] else {
                panic!("{case}: expected Paragraph from rich text");
            };
            assert_eq!(
                inspect_single_run(rich_segs),
                expected_tone,
                "{case}: rich-text path"
            );

            let spans = parse_mrkdwn_spans(&mrkdwn);
            let mrkdwn_segs = line_segments(&spans, &fixtures, opts, false);
            assert_eq!(
                inspect_single_run(&mrkdwn_segs),
                expected_tone,
                "{case}: mrkdwn path"
            );
        }

        // Unresolved mention surrounded by prose must stay in ONE inline TextPiece so following
        // text does not wrap to a sibling line and copying preserves the full inline sequence.
        let inline_rich = containers(
            &[RichTextContainer::Section(RichTextSection {
                elements: vec![
                    RichTextElement::Text(TextElement {
                        text: "hi ".into(),
                        style: None,
                    }),
                    RichTextElement::User(UserElement {
                        user_id: unknown.clone(),
                        style: None,
                    }),
                    RichTextElement::Text(TextElement {
                        text: " there".into(),
                        style: None,
                    }),
                ],
            })],
            &fixtures,
            opts,
            false,
        );
        let Container::Paragraph(rich_inline_segs) = &inline_rich[0] else {
            panic!("expected Paragraph");
        };
        let mrkdwn_inline_segs = line_segments(
            &parse_mrkdwn_spans(&format!("hi <@{unknown}> there")),
            &fixtures,
            opts,
            false,
        );
        for (label, segs) in [
            ("rich-text", rich_inline_segs),
            ("mrkdwn", &mrkdwn_inline_segs),
        ] {
            assert_eq!(
                segs.len(),
                1,
                "{label}: unresolved mention must not split paragraph into flex-wrap siblings"
            );
            let Segment::Text { pieces, .. } = &segs[0] else {
                panic!("{label}: expected Segment::Text");
            };
            assert_eq!(pieces.len(), 1);
            assert_eq!(
                pieces[0].text.as_ref(),
                format!(
                    "hi {} there",
                    super::super::model::UNRESOLVED_MENTION_PLACEHOLDER
                ),
                "{label}: text stays contiguous with inline figure-space placeholder"
            );
            let tones: Vec<Tone> = pieces[0].runs.iter().map(|(_, s)| s.tone).collect();
            assert_eq!(
                tones,
                vec![Tone::Text, Tone::UnresolvedMention, Tone::Text],
                "{label}: runs keep surrounding prose and unresolved placeholder inline"
            );
        }
    }

    #[test]
    fn body_cache_evicts_lru_without_wiping_recent_entries() {
        let fixtures = Arc::new(crate::fixtures::load());
        let mut cache = BodyCache::default();
        let messages: Vec<Rc<Message>> = (0..=MAX_BODIES)
            .map(|ix| {
                Rc::new(Message {
                    ts: slackless_core::types::Ts::from(format!("1700000000.{ix:06}")),
                    text: format!("message {ix}"),
                    ..Default::default()
                })
            })
            .collect();

        // Populate to exact capacity.
        let mut models = Vec::with_capacity(MAX_BODIES);
        for msg in &messages[..MAX_BODIES] {
            models.push(cache.get_or_insert(msg, &fixtures, false, false));
        }
        assert_eq!(cache.entries.len(), MAX_BODIES);

        // Touch the very first message so it becomes most-recently-used.
        let refreshed_first = cache.get_or_insert(&messages[0], &fixtures, false, false);
        assert!(Rc::ptr_eq(&models[0], &refreshed_first));

        // Insert one more message past MAX_BODIES to trigger incremental LRU eviction.
        let extra = cache.get_or_insert(&messages[MAX_BODIES], &fixtures, false, false);
        assert!(
            cache.entries.len() > MAX_BODIES / 2 && cache.entries.len() < MAX_BODIES,
            "LRU eviction should keep ~75% of recent entries, got {}",
            cache.entries.len()
        );

        // Recently touched entry 0, newest prior entry, and extra entry must all remain hits.
        assert!(Rc::ptr_eq(
            &models[0],
            &cache.get_or_insert(&messages[0], &fixtures, false, false)
        ));
        assert!(Rc::ptr_eq(
            &models[MAX_BODIES - 1],
            &cache.get_or_insert(&messages[MAX_BODIES - 1], &fixtures, false, false)
        ));
        assert!(Rc::ptr_eq(
            &extra,
            &cache.get_or_insert(&messages[MAX_BODIES], &fixtures, false, false)
        ));

        // Oldest untouched entry (index 1) was evicted and rebuilds a fresh Rc<BodyModel>.
        let rebuilt_old = cache.get_or_insert(&messages[1], &fixtures, false, false);
        assert!(!Rc::ptr_eq(&models[1], &rebuilt_old));

        // Toggling clock_24h invalidates cached bodies.
        let clock_24h_model = cache.get_or_insert(&messages[0], &fixtures, false, true);
        assert!(!Rc::ptr_eq(&models[0], &clock_24h_model));

        // Explicit clear() empties the cache cleanly.
        cache.clear();
        assert!(cache.entries.is_empty());
    }

    #[test]
    fn memoized_containers_reuses_rc_for_equal_rich_text() {
        let fixtures = Arc::new(crate::fixtures::load());
        let elems = vec![RichTextContainer::Section(RichTextSection {
            elements: vec![RichTextElement::Text(TextElement {
                text: "cached rich text".into(),
                style: None,
            })],
        })];
        let first = memoized_containers(&elems, &fixtures, false, false, false);
        let second = memoized_containers(&elems, &fixtures, false, false, false);
        assert!(Rc::ptr_eq(&first, &second));
    }

    #[test]
    fn mrkdwn_quote_ending_in_empty_prefix_preserves_edited_marker() {
        let fixtures = crate::fixtures::load();
        let opts = TextOpts {
            emoji_text: false,
            verbatim: false,
        };

        for input in ["> foo\n>", "> foo\n&gt; "] {
            let blocks = mrkdwn_blocks(input, &fixtures, opts, true);
            assert_eq!(
                blocks.len(),
                1,
                "input {input:?} should stay one quote block"
            );
            let MrkdwnBlock::Quote(lines) = &blocks[0] else {
                panic!("expected Quote block for {input:?}");
            };
            assert_eq!(lines.len(), 2);
            let Some(first_segs) = &lines[0] else {
                panic!("expected first quoted line for {input:?}");
            };
            assert!(
                lines[1].is_none(),
                "trailing empty quote prefix renders as gap"
            );
            let Segment::Text { pieces, .. } = &first_segs[0] else {
                panic!("expected text segment on first quoted line");
            };
            assert_eq!(pieces[0].text.as_ref(), "foo (edited)");
            assert!(
                pieces[0]
                    .links
                    .iter()
                    .any(|(_, target)| matches!(target, LinkTarget::EditHistory { .. })),
                "inline (edited) link must ride on last non-empty quoted line for {input:?}"
            );
        }

        // A quote containing only empty `>` lines falls back to a standalone Edited block.
        let bare_quote = mrkdwn_blocks(">\n>", &fixtures, opts, true);
        assert!(
            matches!(bare_quote.last(), Some(MrkdwnBlock::Edited)),
            "all-empty quote with edited=true must emit fallback Edited block"
        );
    }

    #[test]
    fn evict_lru_handles_below_cap_small_cap_and_tied_timestamps() {
        // Below cap: no-op.
        let mut below: HashMap<usize, u64> = HashMap::from([(1, 10), (2, 20)]);
        evict_lru(&mut below, 4, |&t| t);
        assert_eq!(below.len(), 2);

        // Small-cap fallback: evict_count >= len clears the map.
        let mut tiny: HashMap<usize, u64> = HashMap::from([(1, 10)]);
        evict_lru(&mut tiny, 1, |&t| t);
        assert!(tiny.is_empty());

        // Tie-breaker branch: cutoff equals the tied minimum so >= cutoff keeps all entries,
        // triggering the strict > cutoff pass that preserves only the strictly newer entry.
        let mut tied: HashMap<usize, u64> = HashMap::from([(1, 10), (2, 10), (3, 10), (4, 20)]);
        evict_lru(&mut tied, 4, |&t| t);
        assert_eq!(tied.len(), 1);
        assert_eq!(tied.get(&4), Some(&20));

        // All entries tied at the same tick: strict > cutoff clears the map to make room.
        let mut all_tied: HashMap<usize, u64> = HashMap::from([(1, 5), (2, 5), (3, 5), (4, 5)]);
        evict_lru(&mut all_tied, 4, |&t| t);
        assert!(all_tied.is_empty());
    }

    #[test]
    fn memoized_containers_evicts_lru_and_invalidates_on_edited_emoji_and_workspace() {
        let fixtures = Arc::new(crate::fixtures::load());
        let make_section = |label: String| {
            vec![RichTextContainer::Section(RichTextSection {
                elements: vec![RichTextElement::Text(TextElement {
                    text: label,
                    style: None,
                })],
            })]
        };

        let sample = make_section("invalidation-probe".to_owned());
        let unedited = memoized_containers(&sample, &fixtures, false, false, false);
        let edited = memoized_containers(&sample, &fixtures, false, false, true);
        assert!(
            !Rc::ptr_eq(&unedited, &edited),
            "edited=false and edited=true must occupy separate cache tables"
        );
        assert!(Rc::ptr_eq(
            &unedited,
            &memoized_containers(&sample, &fixtures, false, false, false)
        ));
        assert!(Rc::ptr_eq(
            &edited,
            &memoized_containers(&sample, &fixtures, false, false, true)
        ));

        // Toggling emoji_text invalidates the memoized containers.
        let emoji_mode = memoized_containers(&sample, &fixtures, true, false, false);
        assert!(!Rc::ptr_eq(&unedited, &emoji_mode));

        // Toggling clock_24h invalidates the memoized containers.
        let clock_24h_mode = memoized_containers(&sample, &fixtures, true, true, false);
        assert!(!Rc::ptr_eq(&emoji_mode, &clock_24h_mode));

        // Switching to a fresh workspace snapshot invalidates the memoized containers.
        let other_fixtures = Arc::new(crate::fixtures::load());
        let rebuilt = memoized_containers(&sample, &other_fixtures, true, true, false);
        assert!(!Rc::ptr_eq(&clock_24h_mode, &rebuilt));

        // Fill past RICH_TEXT_MEMO_CAP and verify incremental LRU eviction keeps recent entries.
        let fresh_fixtures = Arc::new(crate::fixtures::load());
        let items: Vec<Vec<RichTextContainer>> = (0..=RICH_TEXT_MEMO_CAP)
            .map(|ix| make_section(format!("rt-evict-{ix}")))
            .collect();
        let mut cached = Vec::with_capacity(RICH_TEXT_MEMO_CAP);
        for item in &items[..RICH_TEXT_MEMO_CAP] {
            cached.push(memoized_containers(
                item,
                &fresh_fixtures,
                false,
                false,
                false,
            ));
        }
        // Touch item 0 so it becomes MRU; item 1 is now the oldest untouched entry.
        assert!(Rc::ptr_eq(
            &cached[0],
            &memoized_containers(&items[0], &fresh_fixtures, false, false, false)
        ));
        // Insert one more entry past RICH_TEXT_MEMO_CAP to trigger LRU eviction.
        let extra = memoized_containers(
            &items[RICH_TEXT_MEMO_CAP],
            &fresh_fixtures,
            false,
            false,
            false,
        );
        assert!(Rc::ptr_eq(
            &cached[0],
            &memoized_containers(&items[0], &fresh_fixtures, false, false, false)
        ));
        assert!(Rc::ptr_eq(
            &cached[RICH_TEXT_MEMO_CAP - 1],
            &memoized_containers(
                &items[RICH_TEXT_MEMO_CAP - 1],
                &fresh_fixtures,
                false,
                false,
                false,
            )
        ));
        assert!(Rc::ptr_eq(
            &extra,
            &memoized_containers(
                &items[RICH_TEXT_MEMO_CAP],
                &fresh_fixtures,
                false,
                false,
                false,
            )
        ));
        assert!(
            !Rc::ptr_eq(
                &cached[1],
                &memoized_containers(&items[1], &fresh_fixtures, false, false, false)
            ),
            "oldest untouched entry must be evicted past RICH_TEXT_MEMO_CAP"
        );
    }

    #[test]
    fn rich_text_date_element_formats_tokens_wraps_url_and_falls_back() {
        use slackless_core::types::rich_text::DateElement;

        crate::messages::set_timezone_override(Some("UTC"));
        let fixtures = crate::fixtures::load();
        let opts = TextOpts {
            emoji_text: false,
            verbatim: false,
        };
        let section = |date: DateElement| {
            vec![RichTextContainer::Section(RichTextSection {
                elements: vec![RichTextElement::Date(date)],
            })]
        };

        let linked = section(DateElement {
            timestamp: 1_700_000_000,
            format: "{date_num} at {time}".into(),
            url: Some("https://example.com/cal/42".into()),
            fallback: Some("Nov 14".into()),
        });
        let built_12h = containers_with_clock(&linked, &fixtures, opts, false, false);
        let Container::Paragraph(segs_12h) = &built_12h[0] else {
            panic!("expected Paragraph");
        };
        let Segment::Text { pieces, .. } = &segs_12h[0] else {
            panic!("expected Segment::Text");
        };
        assert_eq!(pieces[0].text.as_ref(), "2023-11-14 at 10:13 PM");
        assert_eq!(
            pieces[0].links,
            vec![(
                0..pieces[0].text.len(),
                LinkTarget::Url("https://example.com/cal/42".into())
            )]
        );

        let built_24h = containers_with_clock(&linked, &fixtures, opts, true, false);
        let Container::Paragraph(segs_24h) = &built_24h[0] else {
            panic!("expected Paragraph");
        };
        let Segment::Text { pieces, .. } = &segs_24h[0] else {
            panic!("expected Segment::Text");
        };
        assert_eq!(pieces[0].text.as_ref(), "2023-11-14 at 22:13");

        // Invalid timestamp (0) falls back to `fallback` text and leaves no link when url is None.
        let invalid = section(DateElement {
            timestamp: 0,
            format: "{date_short}".into(),
            url: None,
            fallback: Some("TBD".into()),
        });
        let built_fb = containers_with_clock(&invalid, &fixtures, opts, false, false);
        let Container::Paragraph(segs_fb) = &built_fb[0] else {
            panic!("expected Paragraph");
        };
        let Segment::Text { pieces, .. } = &segs_fb[0] else {
            panic!("expected Segment::Text");
        };
        assert_eq!(pieces[0].text.as_ref(), "TBD");
        assert!(pieces[0].links.is_empty());

        crate::messages::set_timezone_override(None);
    }

    #[test]
    fn timezone_override_invalidates_mrkdwn_rich_text_and_body_caches() {
        use slackless_core::types::RichTextBlock;
        use slackless_core::types::rich_text::DateElement;

        let fixtures = Arc::new(crate::fixtures::load());
        let date_mrkdwn = "Deploy at <!date^1700000000^{time}|fallback>";
        let date_containers = vec![RichTextContainer::Section(RichTextSection {
            elements: vec![RichTextElement::Date(DateElement {
                timestamp: 1_700_000_000,
                format: "{time}".into(),
                url: None,
                fallback: Some("fallback".into()),
            })],
        })];
        let msg = Rc::new(Message {
            text: date_mrkdwn.to_owned(),
            blocks: vec![Block::RichText(RichTextBlock {
                block_id: None,
                elements: date_containers.clone(),
            })],
            ..Default::default()
        });

        let mrkdwn_text = |blocks: &[MrkdwnBlock]| -> String {
            let MrkdwnBlock::Line(segs) = &blocks[0] else {
                panic!("expected MrkdwnBlock::Line");
            };
            let Segment::Text { pieces, .. } = &segs[0] else {
                panic!("expected Segment::Text");
            };
            pieces[0].text.to_string()
        };
        let container_text = |containers: &[Container]| -> String {
            let Container::Paragraph(segs) = &containers[0] else {
                panic!("expected Container::Paragraph");
            };
            let Segment::Text { pieces, .. } = &segs[0] else {
                panic!("expected Segment::Text");
            };
            pieces[0].text.to_string()
        };

        let mut body_cache = BodyCache::default();

        crate::messages::set_timezone_override(Some("UTC"));
        let utc_mrkdwn = memoized_mrkdwn(date_mrkdwn, false, &fixtures, false, true);
        let utc_rt = memoized_containers(&date_containers, &fixtures, false, true, false);
        let utc_body = body_cache.get_or_insert(&msg, &fixtures, false, true);

        assert_eq!(mrkdwn_text(&utc_mrkdwn), "Deploy at 22:13");
        assert_eq!(container_text(&utc_rt), "22:13");
        let BodyPart::Rich(utc_body_rt) = &utc_body.parts[0] else {
            panic!("expected BodyPart::Rich");
        };
        assert_eq!(container_text(utc_body_rt), "22:13");

        // Repeat calls in the same timezone hit each cache.
        assert!(Rc::ptr_eq(
            &utc_mrkdwn,
            &memoized_mrkdwn(date_mrkdwn, false, &fixtures, false, true)
        ));
        assert!(Rc::ptr_eq(
            &utc_rt,
            &memoized_containers(&date_containers, &fixtures, false, true, false)
        ));
        assert!(Rc::ptr_eq(
            &utc_body,
            &body_cache.get_or_insert(&msg, &fixtures, false, true)
        ));

        // Switching timezone must invalidate all three caches and reformat for the new zone.
        crate::messages::set_timezone_override(Some("America/New_York"));
        let ny_mrkdwn = memoized_mrkdwn(date_mrkdwn, false, &fixtures, false, true);
        let ny_rt = memoized_containers(&date_containers, &fixtures, false, true, false);
        let ny_body = body_cache.get_or_insert(&msg, &fixtures, false, true);

        assert!(!Rc::ptr_eq(&utc_mrkdwn, &ny_mrkdwn));
        assert!(!Rc::ptr_eq(&utc_rt, &ny_rt));
        assert!(!Rc::ptr_eq(&utc_body, &ny_body));
        assert_eq!(mrkdwn_text(&ny_mrkdwn), "Deploy at 17:13");
        assert_eq!(container_text(&ny_rt), "17:13");
        let BodyPart::Rich(ny_body_rt) = &ny_body.parts[0] else {
            panic!("expected BodyPart::Rich");
        };
        assert_eq!(container_text(ny_body_rt), "17:13");

        crate::messages::set_timezone_override(None);
    }

    #[test]
    fn rich_text_and_mrkdwn_memos_hold_over_350_distinct_entries_without_eviction() {
        const { assert!(RICH_TEXT_MEMO_CAP >= 2048) };
        const { assert!(MRKDWN_MEMO_CAP >= 2048) };

        let fixtures = Arc::new(crate::fixtures::load());
        let count = 400usize;

        let rich_items: Vec<Vec<RichTextContainer>> = (0..count)
            .map(|ix| {
                vec![RichTextContainer::Section(RichTextSection {
                    elements: vec![RichTextElement::Text(TextElement {
                        text: format!("devin-table-cell-{ix}"),
                        style: None,
                    })],
                })]
            })
            .collect();
        let rich_first: Vec<Rc<Vec<Container>>> = rich_items
            .iter()
            .map(|item| memoized_containers(item, &fixtures, false, false, false))
            .collect();
        for (ix, item) in rich_items.iter().enumerate() {
            let hit = memoized_containers(item, &fixtures, false, false, false);
            assert!(
                Rc::ptr_eq(&rich_first[ix], &hit),
                "rich_text memo must retain entry {ix} of {count} without evicting active cells"
            );
        }

        let mrkdwn_items: Vec<String> = (0..count)
            .map(|ix| format!("*cell-{ix}* value `{ix}`"))
            .collect();
        let mrkdwn_first: Vec<Rc<Vec<MrkdwnBlock>>> = mrkdwn_items
            .iter()
            .map(|text| memoized_mrkdwn(text, false, &fixtures, false, false))
            .collect();
        for (ix, text) in mrkdwn_items.iter().enumerate() {
            let hit = memoized_mrkdwn(text, false, &fixtures, false, false);
            assert!(
                Rc::ptr_eq(&mrkdwn_first[ix], &hit),
                "mrkdwn memo must retain entry {ix} of {count} without evicting active entries"
            );
        }
    }

    #[test]
    fn body_model_caches_table_and_data_table_without_falling_back_to_kit() {
        let fixtures = Arc::new(crate::fixtures::load());
        let table_raw = crate::blockkit::serde_json::json!({
            "type": "table",
            "rows": [
                [{ "type": "raw_text", "text": "Header" }],
                [{ "type": "raw_text", "text": "Value" }]
            ]
        });
        let data_table_raw = crate::blockkit::serde_json::json!({
            "type": "data_table",
            "columns": [{ "key": "svc", "label": "Service" }],
            "rows": [{ "svc": "api" }]
        });
        let section_raw = crate::blockkit::serde_json::json!({
            "type": "section",
            "text": { "type": "mrkdwn", "text": "hello" }
        });
        let message = Rc::new(Message {
            ts: slackless_core::types::Ts::from("1700000123.000777"),
            blocks: vec![
                Block::Unknown {
                    r#type: "table".to_owned(),
                    raw: table_raw,
                },
                Block::Unknown {
                    r#type: "data_table".to_owned(),
                    raw: data_table_raw,
                },
                Block::Unknown {
                    r#type: "section".to_owned(),
                    raw: section_raw,
                },
            ],
            ..Default::default()
        });

        let mut cache = BodyCache::default();
        let model1 = cache.get_or_insert(&message, &fixtures, false, false);
        let model2 = cache.get_or_insert(&message, &fixtures, false, false);
        assert!(Rc::ptr_eq(&model1, &model2));
        assert_eq!(model1.parts.len(), 3);

        let BodyPart::Table(ref t1) = model1.parts[0] else {
            panic!("table block must parse directly into BodyPart::Table");
        };
        let BodyPart::Table(ref t2) = model2.parts[0] else {
            panic!("cached table block must remain BodyPart::Table");
        };
        assert!(Rc::ptr_eq(t1, t2));

        let BodyPart::DataTable(ref dt1) = model1.parts[1] else {
            panic!("data_table block must parse directly into BodyPart::DataTable");
        };
        let BodyPart::DataTable(ref dt2) = model2.parts[1] else {
            panic!("cached data_table block must remain BodyPart::DataTable");
        };
        assert!(Rc::ptr_eq(dt1, dt2));

        assert!(
            matches!(model1.parts[2], BodyPart::Kit),
            "non-table Block Kit blocks must continue using BodyPart::Kit"
        );
    }
}
