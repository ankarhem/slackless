//! Converting between [`Doc`] / Slack `mrkdwn` and Slack's `rich_text` Block Kit wire format.

use std::ops::Range;
use std::sync::Arc;

use crate::types::rich_text::{
    BroadcastElement, ChannelElement, EmojiElement, LinkElement, ListStyle, RichTextDivider,
    RichTextHeader, RichTextList, RichTextPreformatted, RichTextQuote, RichTextSection,
    TextElement, UserElement, UsergroupElement,
};
use crate::types::{Block, RichTextBlock, RichTextContainer, RichTextElement, TextStyle};

use super::doc::{Atom, Doc, LineKind, Style};
use super::parse::{ParsedDoc, ParsedLine, Piece};
use super::spans::{Directory, PlainDirectory, SOFT_INDENT, fence_language};

const LIST_INDENT_STEP: usize = 2;
const MAX_LIST_INDENT: u32 = 16;

/// Convert Slack `mrkdwn` directly into a Slack [`RichTextBlock`] (tests only).
#[cfg(any(test, feature = "test-support"))]
pub fn mrkdwn_to_rich_text(text: &str, names: &dyn Directory) -> RichTextBlock {
    super::spans::from_mrkdwn(text, names).to_rich_text()
}

/// Build a [`crate::api::MessageContent`] from Slack `mrkdwn`: structured `rich_text` blocks
/// matching the web client's wire format, paired with the serialized `mrkdwn` fallback `text`.
pub fn message_content_from_mrkdwn(
    text: &str,
    names: &dyn Directory,
) -> crate::api::MessageContent {
    let doc = super::spans::from_mrkdwn(text, names);
    crate::api::MessageContent {
        text: doc.to_mrkdwn(),
        blocks: vec![doc.to_rich_text().into()],
        attachments: Vec::new(),
    }
}

/// Convert Block Kit `rich_text` blocks on a scheduled message or block list to display Slack
/// `mrkdwn` (strips composer-only `<u>` underline tags).
/// Returns `None` when `blocks` yields no non-empty document so callers keep the API fallback text.
pub fn mrkdwn_from_blocks(blocks: &[Block]) -> Option<String> {
    let doc = from_rich_text(blocks, &PlainDirectory)?;
    if doc.is_empty() {
        return None;
    }
    let mrkdwn = doc.to_mrkdwn();
    (!mrkdwn.is_empty()).then_some(mrkdwn)
}

/// Convert Block Kit `rich_text` blocks on a cloud draft to composer draft format (`mrkdwn` with
/// `<u>...</u>` underline preserved for [`Doc::to_draft`] / composer reload).
/// Returns `None` when `blocks` yields no non-empty document so callers keep the API fallback text.
pub fn draft_from_blocks(blocks: &[Block]) -> Option<String> {
    let doc = from_rich_text(blocks, &PlainDirectory)?;
    if doc.is_empty() {
        return None;
    }
    let draft = doc.to_draft();
    (!draft.is_empty()).then_some(draft)
}

/// Convert Slack [`Block`]s containing `rich_text` directly into Slack `mrkdwn` (tests only).
#[cfg(any(test, feature = "test-support"))]
pub fn rich_text_to_mrkdwn(blocks: &[Block], names: &dyn Directory) -> Option<String> {
    from_rich_text(blocks, names).map(|doc| doc.to_mrkdwn())
}

/// Read a [`Doc`] back from a message's `rich_text` Block Kit blocks.
pub fn from_rich_text(blocks: &[Block], names: &dyn Directory) -> Option<Doc> {
    let mut reader = RichTextReader {
        doc: Doc::default(),
        names,
        lines: 0,
    };
    let mut saw_container = false;
    for block in blocks {
        let Block::RichText(rich_text) = block else {
            continue;
        };
        for container in &rich_text.elements {
            if reader.container(container) {
                saw_container = true;
            }
        }
    }
    saw_container.then_some(reader.doc)
}

struct RichTextReader<'a> {
    doc: Doc,
    names: &'a dyn Directory,
    lines: usize,
}

impl RichTextReader<'_> {
    fn begin_line(&mut self, prefix: &str) {
        if self.lines > 0 {
            self.doc.append("\n");
        }
        self.lines += 1;
        self.doc.append(prefix);
    }

    fn container(&mut self, container: &RichTextContainer) -> bool {
        match container {
            RichTextContainer::Section(section) => {
                self.begin_line("");
                self.elements(&section.elements, "");
                true
            }
            RichTextContainer::Header(header) => {
                let level = header.level.unwrap_or(2).clamp(1, 3);
                let prefix = LineKind::Heading(level).markdown_prefix();
                self.begin_line(prefix);
                self.elements(&header.elements, prefix);
                true
            }
            RichTextContainer::Quote(quote) => {
                self.begin_line("> ");
                self.elements(&quote.elements, "> ");
                true
            }
            RichTextContainer::Preformatted(code) => {
                let lang = code.language.as_deref().map(str::trim).filter(|l| {
                    !l.is_empty() && !l.contains('`') && !l.contains(char::is_whitespace)
                });
                match lang {
                    Some(lang) => self.begin_line(&format!("```{lang}")),
                    None => self.begin_line("```"),
                }
                self.begin_line("");
                self.code_elements(&code.elements);
                self.begin_line("```");
                true
            }
            RichTextContainer::Divider(_) => {
                self.begin_line("---");
                true
            }
            RichTextContainer::List(list) => {
                let indent = list.indent.unwrap_or(0).min(MAX_LIST_INDENT) as usize;
                let lead = " ".repeat(indent * LIST_INDENT_STEP);
                let continuation = format!("{lead}{SOFT_INDENT}");
                let mut number = u64::from(list.offset.unwrap_or(0));
                let mut any = false;
                for item in &list.elements {
                    let elements = match item {
                        RichTextContainer::Section(sec) => &sec.elements,
                        RichTextContainer::Quote(q) => &q.elements,
                        RichTextContainer::Header(h) => &h.elements,
                        RichTextContainer::Preformatted(p) => &p.elements,
                        RichTextContainer::List(_)
                        | RichTextContainer::Divider(_)
                        | RichTextContainer::Unknown { .. } => continue,
                    };
                    match list.style {
                        ListStyle::Ordered => {
                            number = number.saturating_add(1);
                            self.begin_line(&format!("{lead}{number}. "));
                        }
                        ListStyle::Bullet | ListStyle::Other(_) => {
                            self.begin_line(&format!("{lead}- "));
                        }
                    }
                    self.elements(elements, &continuation);
                    any = true;
                }
                any
            }
            RichTextContainer::Unknown { .. } => false,
        }
    }

    fn code_elements(&mut self, elements: &[RichTextElement]) {
        for element in elements {
            let text = match element {
                RichTextElement::Text(t) => t.text.as_str(),
                RichTextElement::Link(l) => l.text.as_deref().unwrap_or(l.url.as_str()),
                _ => continue,
            };
            let mut chunks = text.split('\n');
            if let Some(first) = chunks.next() {
                self.doc.append(first);
            }
            for rest in chunks {
                self.begin_line("");
                self.doc.append(rest);
            }
        }
    }

    fn elements(&mut self, elements: &[RichTextElement], continuation: &str) {
        for (idx, element) in elements.iter().enumerate() {
            let next_char = elements
                .get(idx + 1)
                .and_then(|next| leading_char_of_element(next, self.names));
            match element {
                RichTextElement::Text(t) => {
                    let style = from_text_style(t.style);
                    self.append_styled_multiline(&t.text, style, None, continuation, next_char);
                }
                RichTextElement::Link(link) => {
                    let style = from_text_style(link.style);
                    let label = link.text.as_deref().filter(|s| !s.is_empty());
                    match label {
                        Some(label) => {
                            self.append_styled_multiline(
                                label,
                                style,
                                Some(link.url.as_str()),
                                continuation,
                                next_char,
                            );
                        }
                        None => {
                            self.append_styled_multiline(
                                &link.url,
                                style,
                                None,
                                continuation,
                                next_char,
                            );
                        }
                    }
                }
                RichTextElement::User(user) => {
                    let name = self.names.mention(&user.user_id);
                    let style = from_text_style(user.style);
                    self.append_styled_atom(
                        Atom::User(user.user_id.clone()),
                        &format!("@{name}"),
                        style,
                        next_char,
                    );
                }
                RichTextElement::Channel(channel) => {
                    let name = self.names.channel_name(&channel.channel_id);
                    let style = from_text_style(channel.style);
                    self.append_styled_atom(
                        Atom::Channel(channel.channel_id.clone()),
                        &format!("#{name}"),
                        style,
                        next_char,
                    );
                }
                RichTextElement::Broadcast(broadcast) => {
                    let style = from_text_style(broadcast.style);
                    self.append_styled_atom(
                        Atom::Broadcast(broadcast.range.clone()),
                        &format!("@{}", broadcast.range.as_str()),
                        style,
                        next_char,
                    );
                }
                RichTextElement::Emoji(emoji) => {
                    let shortcode = match emoji.skin_tone {
                        Some(tone) => format!("{}::skin-tone-{tone}", emoji.name),
                        None => emoji.name.clone(),
                    };
                    let shown = self
                        .names
                        .emoji_text(&shortcode)
                        .unwrap_or_else(|| format!(":{shortcode}:"));
                    let style = from_text_style(emoji.style);
                    self.append_styled_atom(
                        Atom::Emoji(Arc::from(shortcode)),
                        &shown,
                        style,
                        next_char,
                    );
                }
                RichTextElement::Date(date) => {
                    let text = date.fallback.as_deref().unwrap_or(date.format.as_str());
                    self.append_styled_multiline(text, Style::NONE, None, continuation, next_char);
                }
                RichTextElement::Color(color) => {
                    self.doc.append(&color.value);
                }
                RichTextElement::AttachmentMention(mention) => {
                    let style = from_text_style(mention.style);
                    let label = mention
                        .text
                        .as_deref()
                        .filter(|s| !s.is_empty())
                        .unwrap_or(mention.url.as_str());
                    let url = (!mention.url.is_empty()).then_some(mention.url.as_str());
                    self.append_styled_multiline(label, style, url, continuation, next_char);
                }
                RichTextElement::MessageMention(mention) => {
                    let url = mention.url.as_deref().filter(|s| !s.is_empty());
                    let label = mention
                        .text
                        .as_deref()
                        .filter(|s| !s.is_empty())
                        .or(url)
                        .unwrap_or_default();
                    let link_url = url.filter(|u| *u != label);
                    self.append_styled_multiline(
                        label,
                        Style::NONE,
                        link_url,
                        continuation,
                        next_char,
                    );
                }
                RichTextElement::Usergroup(group) => {
                    let handle = self.names.usergroup_handle(&group.usergroup_id);
                    let style = from_text_style(group.style);
                    self.append_styled_atom(
                        Atom::Usergroup(group.usergroup_id.clone()),
                        &format!("@{handle}"),
                        style,
                        next_char,
                    );
                }
                RichTextElement::Team(team) => {
                    let style = from_text_style(team.style);
                    self.append_styled_multiline(
                        team.team_id.as_str(),
                        style,
                        None,
                        continuation,
                        next_char,
                    );
                }
                RichTextElement::Canvas(_) | RichTextElement::Unknown { .. } => {}
            }
        }
    }

    fn append_styled_atom(
        &mut self,
        atom: Atom,
        shown: &str,
        style: Style,
        next_char: Option<char>,
    ) {
        let prev_char = self.doc.text().chars().next_back();
        let abuts_word = prev_char.is_some_and(char::is_alphanumeric)
            || next_char.is_some_and(char::is_alphanumeric);
        let (open, close) = style_wrappers_for(style, abuts_word, prev_char, next_char);
        self.doc.append(&open);
        self.doc.append_atom(atom, shown);
        self.doc.append(&close);
    }

    fn append_styled_multiline(
        &mut self,
        text: &str,
        style: Style,
        link: Option<&str>,
        continuation: &str,
        next_char: Option<char>,
    ) {
        let mut chunks = text.split('\n').peekable();
        if let Some(first) = chunks.next() {
            let after = if chunks.peek().is_none() {
                next_char
            } else {
                None
            };
            self.append_styled_chunk(first, style, link, after);
        }
        while let Some(rest) = chunks.next() {
            self.begin_line(continuation);
            let after = if chunks.peek().is_none() {
                next_char
            } else {
                None
            };
            self.append_styled_chunk(rest, style, link, after);
        }
    }

    fn append_styled_chunk(
        &mut self,
        chunk: &str,
        style: Style,
        link: Option<&str>,
        next_char: Option<char>,
    ) {
        if chunk.is_empty() {
            return;
        }
        if style.is_plain() && link.is_none() {
            self.doc.append(chunk);
            return;
        }
        let trimmed = chunk.trim();
        if trimmed.is_empty() {
            self.doc.append(chunk);
            return;
        }
        let lead_len = chunk.len() - chunk.trim_start().len();
        let trail_start = lead_len + trimmed.len();
        let (lead, body, trail) = (
            &chunk[..lead_len],
            &chunk[lead_len..trail_start],
            &chunk[trail_start..],
        );
        self.doc.append(lead);
        let prev_char = self.doc.text().chars().next_back();
        let effective_next = if trail.is_empty() { next_char } else { None };
        let abuts_word = prev_char.is_some_and(char::is_alphanumeric)
            || effective_next.is_some_and(char::is_alphanumeric);
        let has_code = style.contains(Style::CODE);
        let outer_style = if link.is_some() && has_code {
            Style::NONE
                .with(if style.contains(Style::BOLD) {
                    Style::BOLD
                } else {
                    Style::NONE
                })
                .with(if style.contains(Style::ITALIC) {
                    Style::ITALIC
                } else {
                    Style::NONE
                })
                .with(if style.contains(Style::STRIKE) {
                    Style::STRIKE
                } else {
                    Style::NONE
                })
                .with(if style.contains(Style::UNDERLINE) {
                    Style::UNDERLINE
                } else {
                    Style::NONE
                })
        } else {
            style
        };
        let (open, close) = style_wrappers_for(outer_style, abuts_word, prev_char, effective_next);
        self.doc.append(&open);
        match link {
            Some(url) => {
                self.doc.append("[");
                if has_code {
                    self.doc.append("`");
                }
                self.doc.append(body);
                if has_code {
                    self.doc.append("`");
                }
                self.doc.append("](");
                self.doc.append(url);
                self.doc.append(")");
            }
            None => self.doc.append(body),
        }
        self.doc.append(&close);
        self.doc.append(trail);
    }
}

fn leading_char_of_element(el: &RichTextElement, names: &dyn Directory) -> Option<char> {
    match el {
        RichTextElement::Text(t) => t.text.chars().next(),
        RichTextElement::Link(l) => l
            .text
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or(l.url.as_str())
            .chars()
            .next(),
        RichTextElement::Date(d) => d
            .fallback
            .as_deref()
            .unwrap_or(d.format.as_str())
            .chars()
            .next(),
        RichTextElement::Color(c) => c.value.chars().next(),
        RichTextElement::AttachmentMention(m) => m
            .text
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or(m.url.as_str())
            .chars()
            .next(),
        RichTextElement::MessageMention(m) => m
            .url
            .as_deref()
            .or(m.text.as_deref())
            .and_then(|s| s.chars().next()),
        RichTextElement::Team(t) => t.team_id.as_str().chars().next(),
        RichTextElement::Emoji(e) => {
            let shortcode = match e.skin_tone {
                Some(tone) => format!("{}::skin-tone-{tone}", e.name),
                None => e.name.clone(),
            };
            names
                .emoji_text(&shortcode)
                .and_then(|s| s.chars().next())
                .or(Some(':'))
        }
        RichTextElement::User(_)
        | RichTextElement::Broadcast(_)
        | RichTextElement::Usergroup(_) => Some('@'),
        RichTextElement::Channel(_) => Some('#'),
        RichTextElement::Canvas(_) | RichTextElement::Unknown { .. } => None,
    }
}

fn style_wrappers_for(
    style: Style,
    abuts_word: bool,
    prev: Option<char>,
    next: Option<char>,
) -> (String, String) {
    let mut open = String::new();
    let mut close = String::new();
    let bold_delim = if abuts_word || prev == Some('*') || next == Some('*') {
        "**"
    } else {
        "*"
    };
    let strike_delim = if abuts_word || prev == Some('~') || next == Some('~') {
        "~~"
    } else {
        "~"
    };
    for (flag, o, c) in [
        (Style::BOLD, bold_delim, bold_delim),
        (Style::ITALIC, "_", "_"),
        (Style::STRIKE, strike_delim, strike_delim),
        (Style::UNDERLINE, "<u>", "</u>"),
        (Style::CODE, "`", "`"),
    ] {
        if style.contains(flag) {
            open.push_str(o);
            close.insert_str(0, c);
        }
    }
    (open, close)
}

fn from_text_style(style: Option<TextStyle>) -> Style {
    let Some(style) = style else {
        return Style::NONE;
    };
    let mut out = Style::NONE;
    if style.bold {
        out = out.with(Style::BOLD);
    }
    if style.italic {
        out = out.with(Style::ITALIC);
    }
    if style.strike {
        out = out.with(Style::STRIKE);
    }
    if style.underline {
        out = out.with(Style::UNDERLINE);
    }
    if style.code {
        out = out.with(Style::CODE);
    }
    out
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Above {
    Plain,
    Quote,
    Code,
    Fence,
    Heading(u8),
    Divider,
    List,
}

fn overlaps_atom(doc: &Doc, range: Range<usize>) -> bool {
    let atoms = doc.atoms();
    let ix = atoms.partition_point(|a| a.range.end <= range.start);
    atoms.get(ix).is_some_and(|a| a.range.start < range.end)
}

/// Detect a list line at any nesting level (including indented list items left as `None` or
/// `LineKind::Soft` by [`Doc::parse`]), returning `(style, indent, content_range, ordered_number)`.
fn detect_list_line(
    doc: &Doc,
    line: &ParsedLine,
    ordered_open: &[bool],
) -> Option<(ListStyle, u32, Range<usize>, Option<u32>)> {
    match line.kind {
        Some(LineKind::Bullet) => {
            return Some((ListStyle::Bullet, 0, line.content.clone(), None));
        }
        Some(LineKind::Ordered) => {
            let prefix = &doc.text()[line.prefix.clone()];
            let num = prefix
                .strip_suffix(". ")
                .and_then(|d| d.parse::<u32>().ok());
            return Some((ListStyle::Ordered, 0, line.content.clone(), num));
        }
        None | Some(LineKind::Soft) => {}
        _ => return None,
    }

    let raw = &doc.text()[line.start..line.end];
    let spaces = raw.bytes().take_while(|&b| b == b' ').count();
    let after = &raw[spaces..];
    let indent = ((spaces / LIST_INDENT_STEP) as u32).min(MAX_LIST_INDENT);
    let is_ordered_open = ordered_open.get(indent as usize).copied().unwrap_or(false);

    if spaces >= LIST_INDENT_STEP {
        for marker in ["- ", "\u{2022} "] {
            if after.starts_with(marker) {
                let prefix_len = spaces + marker.len();
                if !overlaps_atom(doc, line.start..line.start + prefix_len) {
                    return Some((
                        ListStyle::Bullet,
                        indent,
                        line.start + prefix_len..line.end,
                        None,
                    ));
                }
            }
        }
    }

    if spaces >= LIST_INDENT_STEP || (spaces == 0 && is_ordered_open) {
        let digits = after.bytes().take_while(u8::is_ascii_digit).count();
        if digits > 0
            && after[digits..].starts_with(". ")
            && let Ok(num) = after[..digits].parse::<u32>()
            && (num == 1 || (num > 1 && is_ordered_open))
        {
            let prefix_len = spaces + digits + 2;
            if !overlaps_atom(doc, line.start..line.start + prefix_len) {
                return Some((
                    ListStyle::Ordered,
                    indent,
                    line.start + prefix_len..line.end,
                    Some(num),
                ));
            }
        }
    }

    None
}

impl Doc {
    /// Convert this document into Slack's `rich_text` Block Kit representation.
    pub fn to_rich_text(&self) -> RichTextBlock {
        let parsed = self.parse();
        let mut containers: Vec<RichTextContainer> = Vec::new();
        let mut above: Option<Above> = None;
        let mut in_fence = false;
        let mut pending_fence_language: Option<String> = None;
        let mut ordered_open: Vec<bool> = Vec::new();
        for line in &parsed.lines {
            if line.kind == Some(LineKind::Fence) {
                in_fence = !in_fence;
                pending_fence_language = if in_fence {
                    fence_language(&self.text()[line.start..line.end]).map(str::to_owned)
                } else {
                    None
                };
                ordered_open.clear();
                above = Some(Above::Fence);
                continue;
            }
            if let Some((style, indent, content, num)) = detect_list_line(self, line, &ordered_open)
            {
                let idx = indent as usize;
                if ordered_open.len() <= idx {
                    ordered_open.resize(idx + 1, false);
                }
                ordered_open.truncate(idx + 1);
                ordered_open[idx] = style == ListStyle::Ordered;

                let elements = line_elements(self, &parsed, Some(LineKind::Bullet), content);
                if above == Some(Above::List)
                    && let Some(RichTextContainer::List(list)) = containers.last_mut()
                    && list.style == style
                    && list.indent.unwrap_or(0) == indent
                {
                    list.elements.push(section(elements));
                } else {
                    let offset = if style == ListStyle::Ordered {
                        num.filter(|&n| n > 1).map(|n| n - 1)
                    } else {
                        None
                    };
                    containers.push(RichTextContainer::List(RichTextList {
                        style,
                        elements: vec![section(elements)],
                        indent: Some(indent),
                        offset,
                        border: Some(0),
                    }));
                }
                above = Some(Above::List);
                continue;
            }
            if above == Some(Above::List)
                && matches!(line.kind, None | Some(LineKind::Soft))
                && let Some(RichTextContainer::List(list)) = containers.last_mut()
            {
                let cur_indent = list.indent.unwrap_or(0) as usize;
                let soft_spaces = cur_indent * LIST_INDENT_STEP + SOFT_INDENT.len();
                let raw = &self.text()[line.start..line.end];
                let spaces = raw.bytes().take_while(|&b| b == b' ').count();
                if spaces >= soft_spaces
                    && !overlaps_atom(self, line.start..line.start + soft_spaces)
                {
                    let content = line.start + soft_spaces..line.end;
                    let elements = line_elements(self, &parsed, Some(LineKind::Soft), content);
                    if let Some(RichTextContainer::Section(item)) = list.elements.last_mut() {
                        extend_line(&mut item.elements, elements);
                    }
                    continue;
                }
            }

            ordered_open.clear();
            let elements = line_elements(self, &parsed, line.kind, line.content.clone());
            let last = containers.last_mut();
            match (line.kind, last) {
                (None, Some(RichTextContainer::Section(section)))
                    if above == Some(Above::Plain) =>
                {
                    extend_line(&mut section.elements, elements);
                }
                (Some(LineKind::Quote), Some(RichTextContainer::Quote(quote)))
                    if above == Some(Above::Quote) =>
                {
                    extend_line(&mut quote.elements, elements);
                }
                (Some(LineKind::Code), Some(RichTextContainer::Preformatted(code)))
                    if above == Some(Above::Code) =>
                {
                    extend_line(&mut code.elements, elements);
                }
                (Some(LineKind::Heading(level)), Some(RichTextContainer::Header(header)))
                    if above == Some(Above::Heading(level)) && header.level == Some(level) =>
                {
                    extend_line(&mut header.elements, elements);
                }
                (Some(LineKind::Quote), _) => {
                    containers.push(RichTextContainer::Quote(RichTextQuote {
                        elements,
                        border: None,
                    }));
                }
                (Some(LineKind::Code), _) => {
                    containers.push(RichTextContainer::Preformatted(RichTextPreformatted {
                        elements,
                        border: Some(0),
                        language: pending_fence_language.take(),
                    }));
                }
                (Some(LineKind::Heading(level)), _) => {
                    containers.push(RichTextContainer::Header(RichTextHeader {
                        level: Some(level),
                        elements,
                    }));
                }
                (Some(LineKind::Divider), _) => {
                    containers.push(RichTextContainer::Divider(RichTextDivider::default()));
                }
                (
                    None
                    | Some(LineKind::Soft | LineKind::Bullet | LineKind::Ordered | LineKind::Fence),
                    _,
                ) => {
                    containers.push(section(elements));
                }
            }
            above = Some(match line.kind {
                None | Some(LineKind::Soft | LineKind::Bullet | LineKind::Ordered) => Above::Plain,
                Some(LineKind::Quote) => Above::Quote,
                Some(LineKind::Code) => Above::Code,
                Some(LineKind::Fence) => Above::Fence,
                Some(LineKind::Heading(level)) => Above::Heading(level),
                Some(LineKind::Divider) => Above::Divider,
            });
        }
        prune(&mut containers);
        RichTextBlock {
            block_id: None,
            elements: containers,
        }
    }
}

fn line_elements(
    doc: &Doc,
    parsed: &ParsedDoc,
    kind: Option<LineKind>,
    range: Range<usize>,
) -> Vec<RichTextElement> {
    let mut elements = Vec::new();
    if kind == Some(LineKind::Code) {
        push(&mut elements, text(&doc.text()[range], None));
        return elements;
    }
    for piece in parsed.pieces(doc, range) {
        let element = match piece {
            Piece::Text { text: run, attrs } => match &attrs.link {
                Some(url) => RichTextElement::Link(LinkElement {
                    url: url.to_string(),
                    text: (url.as_ref() != run).then(|| run.to_owned()),
                    style: text_style(attrs.style),
                }),
                None if attrs.style.contains(Style::CODE) => text(run, text_style(attrs.style)),
                None => {
                    for element in linkified(run, text_style(attrs.style)) {
                        push(&mut elements, element);
                    }
                    continue;
                }
            },
            Piece::Atom { atom, text, attrs } => {
                let style = text_style(attrs.style);
                if let Some(url) = &attrs.link {
                    RichTextElement::Link(LinkElement {
                        url: url.to_string(),
                        text: (url.as_ref() != text).then(|| text.to_owned()),
                        style,
                    })
                } else {
                    match atom {
                        Atom::User(id) => RichTextElement::User(UserElement {
                            user_id: id.clone(),
                            style,
                        }),
                        Atom::Channel(id) => RichTextElement::Channel(ChannelElement {
                            channel_id: id.clone(),
                            style,
                        }),
                        Atom::Usergroup(id) => RichTextElement::Usergroup(UsergroupElement {
                            usergroup_id: id.clone(),
                            style,
                        }),
                        Atom::Broadcast(range) => RichTextElement::Broadcast(BroadcastElement {
                            range: range.clone(),
                            style,
                        }),
                        Atom::Emoji(shortcode) => emoji(shortcode, style),
                    }
                }
            }
        };
        push(&mut elements, element);
    }
    elements
}

fn linkified(run: &str, style: Option<TextStyle>) -> Vec<RichTextElement> {
    let mut elements = Vec::new();
    let mut rest = run;
    while let Some(start) = url_start(rest) {
        let mut end = rest[start..]
            .find(char::is_whitespace)
            .map_or(rest.len(), |len| start + len);
        while let Some(last) = rest[start..end].chars().last() {
            let url = &rest[start..end];
            let unmatched = (last == ')' && url.matches('(').count() < url.matches(')').count())
                || (last == ']' && url.matches('[').count() < url.matches(']').count())
                || (last == '>' && url.matches('<').count() < url.matches('>').count());
            if !(".,;:!?'\"".contains(last) || unmatched) {
                break;
            }
            end -= last.len_utf8();
        }
        let url = &rest[start..end];
        let min_len = if url.starts_with("https://") {
            "https://".len()
        } else if url.starts_with("http://") {
            "http://".len()
        } else {
            "www.".len()
        };
        if url.len() <= min_len {
            push(&mut elements, text(&rest[..end], style));
            rest = &rest[end..];
            continue;
        }
        push(&mut elements, text(&rest[..start], style));
        elements.push(RichTextElement::Link(LinkElement {
            url: if url.starts_with("www.") {
                format!("http://{url}")
            } else {
                url.to_owned()
            },
            text: None,
            style,
        }));
        rest = &rest[end..];
    }
    push(&mut elements, text(rest, style));
    elements
}

fn url_start(text: &str) -> Option<usize> {
    ["https://", "http://", "www."]
        .into_iter()
        .flat_map(|prefix| text.match_indices(prefix).map(|(at, _)| at))
        .filter(|&at| {
            text[..at]
                .chars()
                .last()
                .is_none_or(|c| c.is_whitespace() || "(<[".contains(c))
        })
        .min()
}

fn section(elements: Vec<RichTextElement>) -> RichTextContainer {
    RichTextContainer::Section(RichTextSection { elements })
}

fn text(text: &str, style: Option<TextStyle>) -> RichTextElement {
    RichTextElement::Text(TextElement {
        text: text.to_owned(),
        style,
    })
}

fn text_style(style: Style) -> Option<TextStyle> {
    (!style.is_plain()).then(|| TextStyle {
        bold: style.contains(Style::BOLD),
        italic: style.contains(Style::ITALIC),
        strike: style.contains(Style::STRIKE),
        underline: style.contains(Style::UNDERLINE),
        code: style.contains(Style::CODE),
        ..TextStyle::default()
    })
}

fn emoji(shortcode: &str, style: Option<TextStyle>) -> RichTextElement {
    let (name, tone) = match shortcode.split_once("::skin-tone-") {
        Some((name, tone)) => (name, tone.parse().ok()),
        None => (shortcode, None),
    };
    RichTextElement::Emoji(EmojiElement {
        name: name.to_owned(),
        unicode: None,
        skin_tone: tone,
        style,
    })
}

fn prune(containers: &mut Vec<RichTextContainer>) {
    containers.retain_mut(|container| match container {
        RichTextContainer::Section(section) => !section.elements.is_empty(),
        RichTextContainer::Header(header) => !header.elements.is_empty(),
        RichTextContainer::Quote(quote) => !quote.elements.is_empty(),
        RichTextContainer::Preformatted(code) => !code.elements.is_empty(),
        RichTextContainer::Divider(_) => true,
        RichTextContainer::List(list) => {
            prune(&mut list.elements);
            !list.elements.is_empty()
        }
        RichTextContainer::Unknown { .. } => true,
    });
}

fn push(elements: &mut Vec<RichTextElement>, element: RichTextElement) {
    match (elements.last_mut(), &element) {
        (_, RichTextElement::Text(next)) if next.text.is_empty() => {}
        (Some(RichTextElement::Text(last)), RichTextElement::Text(next))
            if last.style == next.style =>
        {
            last.text.push_str(&next.text);
        }
        (Some(RichTextElement::Link(last)), RichTextElement::Link(next))
            if last.url == next.url
                && last.style == next.style
                && last.text.is_some()
                && next.text.is_some() =>
        {
            if let (Some(a), Some(b)) = (&mut last.text, &next.text) {
                a.push_str(b);
            }
        }
        _ => elements.push(element),
    }
}

fn extend_line(elements: &mut Vec<RichTextElement>, line: Vec<RichTextElement>) {
    push(elements, text("\n", None));
    for element in line {
        push(elements, element);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::UserId;

    #[test]
    fn linked_atoms_emit_link_elements_without_dropping_urls() {
        let mut doc = Doc::default();
        doc.append("[");
        doc.append_atom(Atom::Emoji(Arc::from("rocket")), "🚀");
        doc.append("](https://example.com) *[");
        doc.append_atom(Atom::User(UserId::from("U1")), "@Alice");
        doc.append("](https://example.com)* [check ");
        doc.append_atom(Atom::Emoji(Arc::from("rocket")), "🚀");
        doc.append(" out](https://example.com)");

        let rt = doc.to_rich_text();
        let [RichTextContainer::Section(sec)] = rt.elements.as_slice() else {
            panic!("expected single section, got {:?}", rt.elements);
        };
        assert_eq!(
            sec.elements,
            vec![
                RichTextElement::Link(LinkElement {
                    url: "https://example.com".to_owned(),
                    text: Some("🚀".to_owned()),
                    style: None,
                }),
                text(" ", None),
                RichTextElement::Link(LinkElement {
                    url: "https://example.com".to_owned(),
                    text: Some("@Alice".to_owned()),
                    style: Some(TextStyle {
                        bold: true,
                        ..TextStyle::default()
                    }),
                }),
                text(" ", None),
                RichTextElement::Link(LinkElement {
                    url: "https://example.com".to_owned(),
                    text: Some("check 🚀 out".to_owned()),
                    style: None,
                }),
            ]
        );
    }

    #[test]
    fn push_coalesces_matching_links_and_keeps_mismatched_links_separate() {
        let bold = Some(TextStyle {
            bold: true,
            ..TextStyle::default()
        });
        let link = |url: &str, text: Option<&str>, style: Option<TextStyle>| {
            RichTextElement::Link(LinkElement {
                url: url.to_owned(),
                text: text.map(str::to_owned),
                style,
            })
        };

        // Matching URL, style, and both Some(text) coalesce.
        let mut elems = Vec::new();
        push(&mut elems, link("https://a.example", Some("foo "), None));
        push(&mut elems, link("https://a.example", Some("bar"), None));
        assert_eq!(
            elems,
            vec![link("https://a.example", Some("foo bar"), None)]
        );

        // Different URLs stay separate.
        let mut diff_url = Vec::new();
        push(&mut diff_url, link("https://a.example", Some("a"), None));
        push(&mut diff_url, link("https://b.example", Some("b"), None));
        assert_eq!(diff_url.len(), 2);

        // Same URL, different style stay separate.
        let mut diff_style = Vec::new();
        push(&mut diff_style, link("https://a.example", Some("a"), None));
        push(&mut diff_style, link("https://a.example", Some("b"), bold));
        assert_eq!(diff_style.len(), 2);

        // Same URL & style, but last.text is None stays separate (and is not dropped).
        let mut last_none = Vec::new();
        push(&mut last_none, link("https://a.example", None, None));
        push(&mut last_none, link("https://a.example", Some("b"), None));
        assert_eq!(last_none.len(), 2);

        // Same URL & style, but next.text is None stays separate (and is not dropped).
        let mut next_none = Vec::new();
        push(&mut next_none, link("https://a.example", Some("a"), None));
        push(&mut next_none, link("https://a.example", None, None));
        assert_eq!(next_none.len(), 2);
    }

    #[test]
    fn fenced_code_block_language_round_trips_across_mrkdwn_draft_and_rich_text() {
        let input = "```rust\nfn main() {}\n```";
        let doc = super::super::spans::from_mrkdwn(input, &PlainDirectory);
        let rt = doc.to_rich_text();
        assert_eq!(
            rt.elements,
            vec![RichTextContainer::Preformatted(RichTextPreformatted {
                elements: vec![text("fn main() {}", None)],
                border: Some(0),
                language: Some("rust".to_owned()),
            })]
        );

        let rebuilt =
            from_rich_text(&[Block::RichText(rt.clone())], &PlainDirectory).expect("rich_text doc");
        assert_eq!(rebuilt.text(), input);
        assert_eq!(rebuilt.to_mrkdwn(), input);
        assert_eq!(rebuilt.to_draft(), input);
        assert_eq!(rebuilt.to_rich_text(), rt);

        // An empty language-tagged fence followed by a plain fence must not leak the language.
        let leaky = Doc::from("```rust\n```\n```\nplain\n```");
        assert_eq!(
            leaky.to_rich_text().elements,
            vec![RichTextContainer::Preformatted(RichTextPreformatted {
                elements: vec![text("plain", None)],
                border: Some(0),
                language: None,
            })]
        );
    }

    #[test]
    fn nested_rich_text_lists_preserve_indent_for_bullet_and_ordered_lists() {
        let bullet_block = RichTextBlock {
            block_id: None,
            elements: vec![
                RichTextContainer::List(RichTextList {
                    style: ListStyle::Bullet,
                    elements: vec![section(vec![text("top", None)])],
                    indent: Some(0),
                    offset: None,
                    border: Some(0),
                }),
                RichTextContainer::List(RichTextList {
                    style: ListStyle::Bullet,
                    elements: vec![
                        section(vec![text("level one a", None)]),
                        section(vec![
                            text("level one ", None),
                            text(
                                "bold",
                                Some(TextStyle {
                                    bold: true,
                                    ..TextStyle::default()
                                }),
                            ),
                        ]),
                    ],
                    indent: Some(1),
                    offset: None,
                    border: Some(0),
                }),
                RichTextContainer::List(RichTextList {
                    style: ListStyle::Bullet,
                    elements: vec![section(vec![text("level two", None)])],
                    indent: Some(2),
                    offset: None,
                    border: Some(0),
                }),
                RichTextContainer::List(RichTextList {
                    style: ListStyle::Bullet,
                    elements: vec![section(vec![text("back to top", None)])],
                    indent: Some(0),
                    offset: None,
                    border: Some(0),
                }),
            ],
        };
        let bullet_doc = from_rich_text(&[Block::RichText(bullet_block.clone())], &PlainDirectory)
            .expect("bullet rich_text");
        assert_eq!(
            bullet_doc.text(),
            "- top\n  - level one a\n  - level one *bold*\n    - level two\n- back to top"
        );
        assert_eq!(bullet_doc.to_rich_text(), bullet_block);

        let ordered_block = RichTextBlock {
            block_id: None,
            elements: vec![
                RichTextContainer::List(RichTextList {
                    style: ListStyle::Ordered,
                    elements: vec![section(vec![text("first", None)])],
                    indent: Some(0),
                    offset: None,
                    border: Some(0),
                }),
                RichTextContainer::List(RichTextList {
                    style: ListStyle::Ordered,
                    elements: vec![
                        section(vec![text("sub one", None)]),
                        section(vec![text("sub two", None)]),
                    ],
                    indent: Some(1),
                    offset: None,
                    border: Some(0),
                }),
                RichTextContainer::List(RichTextList {
                    style: ListStyle::Ordered,
                    elements: vec![section(vec![text("deep", None)])],
                    indent: Some(2),
                    offset: None,
                    border: Some(0),
                }),
                RichTextContainer::List(RichTextList {
                    style: ListStyle::Ordered,
                    elements: vec![section(vec![text("second", None)])],
                    indent: Some(0),
                    offset: Some(1),
                    border: Some(0),
                }),
            ],
        };
        let ordered_doc =
            from_rich_text(&[Block::RichText(ordered_block.clone())], &PlainDirectory)
                .expect("ordered rich_text");
        assert_eq!(
            ordered_doc.text(),
            "1. first\n  1. sub one\n  2. sub two\n    1. deep\n2. second"
        );
        assert_eq!(ordered_doc.to_rich_text(), ordered_block);

        // Soft line break inside an indented list item stays attached to that item.
        let multiline_nested = RichTextBlock {
            block_id: None,
            elements: vec![
                RichTextContainer::List(RichTextList {
                    style: ListStyle::Bullet,
                    elements: vec![section(vec![text("outer", None)])],
                    indent: Some(0),
                    offset: None,
                    border: Some(0),
                }),
                RichTextContainer::List(RichTextList {
                    style: ListStyle::Bullet,
                    elements: vec![section(vec![text("line 1\nline 2", None)])],
                    indent: Some(1),
                    offset: None,
                    border: Some(0),
                }),
            ],
        };
        let multi_doc = from_rich_text(
            &[Block::RichText(multiline_nested.clone())],
            &PlainDirectory,
        )
        .expect("multiline nested rich_text");
        assert_eq!(multi_doc.to_rich_text(), multiline_nested);
    }
}
