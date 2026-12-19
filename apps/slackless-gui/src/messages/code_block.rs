//! Syntax-highlighted code blocks (their model cached with the message) and the hover Copy
//! button; code blocks and snippet lines highlight through a bounded O(1) cache.

use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::time::Duration;

use gpui_kit::assets::IconName;
use gpui_kit::component::{ActiveTheme as _, Icon, v_flex};
use gpui_kit::gpui::prelude::FluentBuilder as _;
use gpui_kit::gpui::{
    AnyElement, App, Div, ElementId, FontWeight, InteractiveElement as _, IntoElement,
    ParentElement as _, RenderOnce, SharedString, StatefulInteractiveElement as _, Styled as _,
    StyledText, TextRun, Window, deferred, div, px,
};
use slackless_core::types::rich_text::{RichTextElement, RichTextPreformatted};

use super::render::{
    DEFAULT_FLAGS, RunFlags, RunTheme, format_slack_date, paragraph_id, text_hash, unicode_glyph,
};
use super::selectable::SelectableParagraph;
use crate::syntax::{Lang, TokenKind};

/// A code block modeled once with its message: the text the copy button and the selection
/// read, its language label, and its highlighted tokens (any size: the model lives as long
/// as the message is shown).
pub(in crate::messages) struct CodeModel {
    pub(in crate::messages) code: SharedString,
    pub(in crate::messages) language: Option<SharedString>,
    pub(in crate::messages) tokens: Vec<(usize, TokenKind)>,
    hash: u64,
}

impl CodeModel {
    /// A fenced mrkdwn block: its language detected from the `language` hint and the code.
    pub(super) fn new(code: String, language: Option<String>) -> Self {
        let lang = Lang::detect(language.as_deref(), None, &code);
        Self::highlighted(code, lang, language)
    }

    /// A Block Kit `rich_text_preformatted` block: all inline elements mapped to their literal
    /// or display text, trailing line breaks dropped, with its language.
    pub(super) fn preformatted(block: &RichTextPreformatted) -> Self {
        let mut code = String::new();
        for element in &block.elements {
            match element {
                RichTextElement::Text(text) => code.push_str(&text.text),
                RichTextElement::Link(link) => {
                    code.push_str(
                        link.text
                            .as_deref()
                            .filter(|s| !s.is_empty())
                            .unwrap_or(&link.url),
                    );
                }
                RichTextElement::User(user) => {
                    code.push('@');
                    code.push_str(user.user_id.as_str());
                }
                RichTextElement::Usergroup(group) => {
                    code.push('@');
                    code.push_str(group.usergroup_id.as_str());
                }
                RichTextElement::Channel(channel) => {
                    code.push('#');
                    code.push_str(channel.channel_id.as_str());
                }
                RichTextElement::Team(team) => {
                    code.push('@');
                    code.push_str(team.team_id.as_str());
                }
                RichTextElement::Broadcast(broadcast) => {
                    code.push('@');
                    code.push_str(broadcast.range.as_str());
                }
                RichTextElement::Emoji(emoji) => {
                    if let Some(glyph) = emoji.unicode.as_deref().and_then(unicode_glyph) {
                        code.push_str(&glyph);
                    } else if !emoji.name.is_empty() {
                        code.push(':');
                        code.push_str(&emoji.name);
                        code.push(':');
                    }
                }
                RichTextElement::Date(date) => {
                    if let Some(fb) = date.fallback.as_deref().filter(|s| !s.is_empty()) {
                        code.push_str(fb);
                    } else if let Some(formatted) =
                        format_slack_date(date.timestamp, &date.format, false)
                    {
                        code.push_str(&formatted);
                    } else {
                        code.push_str(&date.format);
                    }
                }
                RichTextElement::Color(color) => code.push_str(&color.value),
                RichTextElement::MessageMention(mention) => {
                    if let Some(text) = mention
                        .text
                        .as_deref()
                        .filter(|s| !s.is_empty())
                        .or(mention.url.as_deref())
                    {
                        code.push_str(text);
                    }
                }
                RichTextElement::AttachmentMention(mention) => {
                    code.push_str(
                        mention
                            .text
                            .as_deref()
                            .filter(|s| !s.is_empty())
                            .unwrap_or(&mention.url),
                    );
                }
                RichTextElement::Canvas(_) | RichTextElement::Unknown { .. } => {}
            }
        }
        Self::new(
            code.trim_end_matches('\n').to_owned(),
            block
                .language
                .clone()
                .filter(|language| !language.is_empty()),
        )
    }

    fn highlighted(code: String, lang: Lang, language: Option<String>) -> Self {
        let tokens = cached_highlight(&code, lang);
        let hash = text_hash(&code);
        Self {
            code: code.into(),
            language: language.map(SharedString::from),
            tokens,
            hash,
        }
    }

    fn runs(&self, theme: &RunTheme) -> Vec<TextRun> {
        code_runs(&self.tokens, theme)
    }
}

/// A highlighted block's tokens as mono runs in the theme's token colors.
fn code_runs(tokens: &[(usize, TokenKind)], theme: &RunTheme) -> Vec<TextRun> {
    tokens
        .iter()
        .map(|&(len, kind)| {
            let color = crate::syntax::token_color(kind, theme.dark, theme.foreground);
            let mut run = theme.run(
                RunFlags {
                    code: true,
                    ..DEFAULT_FLAGS
                },
                Some(color),
                None,
                len,
            );
            run.font = theme.mono_font.clone();
            run
        })
        .collect()
}

fn highlight_hash(code: &str, lang: Lang) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325 ^ (lang as u64);
    for &b in code.as_bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

const MAX_HIGHLIGHT_CACHE: usize = 2048;
const MAX_CACHED_CODE_BYTES: usize = 32 * 1024;

struct HighlightEntry {
    lang: Lang,
    code: String,
    tokens: Vec<(usize, TokenKind)>,
}

struct HighlightCache {
    entries: HashMap<u64, HighlightEntry>,
    order: VecDeque<u64>,
    #[cfg(test)]
    hits: usize,
    #[cfg(test)]
    misses: usize,
}

impl HighlightCache {
    fn new() -> Self {
        Self {
            entries: HashMap::new(),
            order: VecDeque::new(),
            #[cfg(test)]
            hits: 0,
            #[cfg(test)]
            misses: 0,
        }
    }

    fn get_or_highlight<R>(
        &mut self,
        code: &str,
        lang: Lang,
        f: impl FnOnce(&[(usize, TokenKind)]) -> R,
    ) -> R {
        if code.is_empty() {
            return f(&[]);
        }
        let hash = highlight_hash(code, lang);
        if let Some(entry) = self
            .entries
            .get(&hash)
            .filter(|e| e.lang == lang && e.code == code)
        {
            let out = f(&entry.tokens);
            #[cfg(test)]
            {
                self.hits += 1;
            }
            return out;
        }
        #[cfg(test)]
        {
            self.misses += 1;
        }
        let tokens = crate::syntax::highlight(lang, code);
        let out = f(&tokens);
        if code.len() <= MAX_CACHED_CODE_BYTES {
            let entry = HighlightEntry {
                lang,
                code: code.to_owned(),
                tokens,
            };
            if let Some(slot) = self.entries.get_mut(&hash) {
                *slot = entry;
            } else {
                while self.entries.len() >= MAX_HIGHLIGHT_CACHE {
                    let Some(oldest) = self.order.pop_front() else {
                        break;
                    };
                    self.entries.remove(&oldest);
                }
                self.order.push_back(hash);
                self.entries.insert(hash, entry);
            }
        }
        out
    }
}

thread_local! {
    static HIGHLIGHT_CACHE: RefCell<HighlightCache> = RefCell::new(HighlightCache::new());
}

fn with_cached_highlight<R>(
    code: &str,
    lang: Lang,
    f: impl FnOnce(&[(usize, TokenKind)]) -> R,
) -> R {
    HIGHLIGHT_CACHE.with(|cache| cache.borrow_mut().get_or_highlight(code, lang, f))
}

/// The highlighted tokens of a code block or snippet line, bounded to [`MAX_HIGHLIGHT_CACHE`]
/// entries with O(1) hash lookup and FIFO ring eviction.
fn cached_highlight(code: &str, lang: Lang) -> Vec<(usize, TokenKind)> {
    with_cached_highlight(code, lang, |tokens| tokens.to_vec())
}

fn highlighted_code_runs(code: &str, lang: Lang, theme: &RunTheme) -> Vec<TextRun> {
    if code.is_empty() {
        return Vec::new();
    }
    with_cached_highlight(code, lang, |tokens| code_runs(tokens, theme))
}

/// One selectable monospaced code line/block (used by [`crate::files::SnippetCard`]) that
/// participates in the window's [`TextSelectionLayer`] with bounded double/triple-click and `Cmd+C`.
pub(crate) fn selectable_code(
    key: &str,
    line_ix: usize,
    text: String,
    lang: crate::syntax::Lang,
    document_order: u64,
    cx: &App,
) -> AnyElement {
    let theme = RunTheme::body(cx, SharedString::from(key.to_owned()), document_order, None);
    let runs = highlighted_code_runs(&text, lang, &theme);
    SelectableParagraph::new(
        paragraph_id(&theme.key, line_ix, 0, text_hash(&text)),
        text.into(),
        runs,
        Vec::new(),
        document_order,
        &theme,
    )
    .with_line_triple_click()
    .into_any_element()
}

/// Plain selectable prose paragraph (used by clip/video transcripts in chat cards and the
/// image viewer) participating in the window's `TextSelectionLayer` with drag, double/triple-click,
/// and `Cmd+C`.
pub(crate) fn selectable_text(
    key: &str,
    paragraph_ix: usize,
    text: String,
    color: Option<gpui_kit::gpui::Hsla>,
    document_order: u64,
    cx: &App,
) -> AnyElement {
    let theme = RunTheme::body(cx, SharedString::from(key.to_owned()), document_order, None);
    let runs = if text.is_empty() {
        Vec::new()
    } else {
        vec![theme.run(DEFAULT_FLAGS, color, None, text.len())]
    };
    SelectableParagraph::new(
        paragraph_id(&theme.key, paragraph_ix, 0, text_hash(&text)),
        text.into(),
        runs,
        Vec::new(),
        document_order,
        &theme,
    )
    .into_any_element()
}

/// Slack's pre block: 12px code on an 18px line, 8px in from a 13% foreground ring with 4px
/// corners, 32px kept clear at the right for the copy button a hover shows there. Reads the
/// block's [`CodeModel`]: no concatenating, detecting or highlighting at paint.
pub(super) fn code_block(model: &CodeModel, theme: &RunTheme) -> Div {
    // Code blocks select like the paragraphs around them: one participant, its own order.
    let paragraph = theme.paragraphs.get();
    theme.paragraphs.set(paragraph + 1);
    let order = theme.order.map(|base| base + paragraph as u64);
    let runs = model.runs(theme);
    let group = SharedString::from(format!("code-{}-{paragraph}", theme.key));
    let copy = CopyCode {
        id: ElementId::Name(format!("copy-{}-{paragraph}", theme.key).into()),
        group: group.clone(),
        code: model.code.clone(),
    };
    let text = match order {
        Some(order) => SelectableParagraph::new(
            paragraph_id(&theme.key, paragraph, 0, model.hash),
            model.code.clone(),
            runs,
            Vec::new(),
            order,
            theme,
        )
        .with_code_block()
        .into_any_element(),
        None => StyledText::new(model.code.clone())
            .with_runs(runs)
            .into_any_element(),
    };
    v_flex()
        .min_w_0()
        .gap_1()
        .when_some(model.language.clone(), |column, language| {
            column.child(div().text_xs().text_color(theme.muted).child(language))
        })
        .child(
            div()
                .group(group)
                .relative()
                .w_full()
                .min_w_0()
                .rounded(px(4.))
                .border_1()
                .border_color(theme.foreground.opacity(0.13))
                .bg(theme.code_bg)
                .p_2()
                .pr(px(32.))
                .text_size(px(12.))
                .line_height(px(18.))
                .child(text)
                .child(copy),
        )
}

/// Slack's copy button on a pre block: the block's hover reveals it with a "Copy" tooltip;
/// a click copies the code and shows a check in a focus ring under "Copied!" until the
/// pointer leaves.
#[derive(IntoElement)]
pub(super) struct CopyCode {
    pub(super) id: ElementId,
    /// The pre block's hover group, which reveals the button.
    pub(super) group: SharedString,
    pub(super) code: SharedString,
}

#[derive(Clone, Copy, Default)]
pub(super) struct CopyCodeState {
    pub(super) hovered: bool,
    pub(super) copied: bool,
    /// Clicks so far: a click's timer clears `copied` only if no later click restarted it.
    pub(super) copies: u32,
}

/// How long "Copied!" stays up after a click, the pointer gone or not.
pub(super) const COPIED_FOR: Duration = Duration::from_secs(2);

impl RenderOnce for CopyCode {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let owner_view = window.current_view();
        let state = window.use_keyed_state(self.id.clone(), cx, |_, _| CopyCodeState::default());
        let CopyCodeState {
            hovered, copied, ..
        } = *state.read(cx);
        let theme = cx.theme();
        let (fg, muted, ring) = (theme.foreground, theme.muted_foreground, theme.ring);
        // The pre block's own fill (`RunTheme::code_bg`).
        let block_bg = theme.secondary;
        let hover_bg = if copied { block_bg } else { fg.opacity(0.08) };
        let tip = (hovered || copied).then(|| {
            deferred(code_tooltip(if copied { "Copied!" } else { "Copy" }, cx)).with_priority(1)
        });
        div()
            .id(self.id)
            .debug_selector(|| format!("copy-{}", self.group))
            .absolute()
            .top(px(3.))
            .right(px(3.))
            .size(px(28.))
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(6.))
            .cursor_pointer()
            .opacity(0.)
            .group_hover(self.group, |button| button.opacity(1.))
            .when(hovered || copied, |button| button.opacity(1.))
            .hover(move |button| button.bg(hover_bg))
            .when(copied, |button| {
                // Slack's focus ring: a 1px line in a translucent 4px halo. GPUI paints a
                // shadow under the whole box, so an opaque fill keeps the halo outside it.
                button
                    .bg(block_bg)
                    .border_1()
                    .border_color(ring)
                    .shadow(vec![gpui_kit::gpui::BoxShadow {
                        color: ring.opacity(0.3),
                        offset: gpui_kit::gpui::point(px(0.), px(0.)),
                        blur_radius: px(0.),
                        spread_radius: px(4.),
                        inset: false,
                    }])
            })
            .on_hover({
                let state = state.clone();
                move |hovered, _window, cx| {
                    if *hovered && crate::perf::is_actively_scrolling() {
                        return;
                    }
                    let changed = state.update(cx, |state, _| {
                        let was = state.hovered;
                        state.hovered = *hovered;
                        was != *hovered
                    });
                    if changed {
                        cx.notify(owner_view);
                    }
                }
            })
            .on_click(move |_, window, cx| {
                cx.write_to_clipboard(gpui_kit::gpui::ClipboardItem::new_string(
                    self.code.to_string(),
                ));
                let copy = state.update(cx, |state, _| {
                    state.copied = true;
                    state.copies += 1;
                    state.copies
                });
                cx.notify(owner_view);
                let (state, window) = (state.clone(), window.window_handle());
                cx.spawn(async move |cx| {
                    cx.background_executor().timer(COPIED_FOR).await;
                    state.update(cx, |state, _| state.copied &= state.copies != copy);
                    // A closed window has no button left to update.
                    let _ = window.update(cx, |_, _, cx| cx.notify(owner_view));
                })
                .detach();
            })
            .child(
                Icon::new(if copied {
                    IconName::Check
                } else {
                    IconName::Copy
                })
                .size(px(14.))
                .text_color(if hovered || copied { fg } else { muted }),
            )
            .children(tip)
    }
}

/// The tooltip over a pre block's copy button: Slack's bubble, 13px bold in a 1px ring, its
/// arrow pointing down at the button 2px below.
pub(super) fn code_tooltip(text: &'static str, cx: &App) -> Div {
    let theme = cx.theme();
    let (fill, ink, edge) = (
        theme.popover,
        theme.popover_foreground,
        theme.foreground.opacity(0.2),
    );
    div()
        .debug_selector(move || format!("code-tooltip-{text}"))
        .absolute()
        .bottom(px(30.))
        .left(px(-46.))
        .w(px(120.))
        .flex()
        .justify_center()
        .child(
            v_flex()
                .items_center()
                .child(
                    div()
                        .px_3()
                        .py_2()
                        .rounded(px(8.))
                        .border_1()
                        .border_color(edge)
                        .bg(fill)
                        .text_color(ink)
                        .text_size(px(13.))
                        .line_height(px(16.25))
                        .font_weight(FontWeight::BOLD)
                        .whitespace_nowrap()
                        .child(text),
                )
                .child(
                    // The arrow keeps the ring: a fill triangle 1.5px above a ring-colored
                    // one leaves a 1px edge and covers the bubble's ring where they meet.
                    div()
                        .relative()
                        .mt(px(-1.))
                        .child(crate::sidebar::tooltip_arrow(edge, false))
                        .child(
                            div()
                                .absolute()
                                .top(px(-1.5))
                                .left_0()
                                .child(crate::sidebar::tooltip_arrow(fill, false)),
                        ),
                ),
        )
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use gpui_kit::gpui::{Font, Hsla, SharedString};

    use super::{
        CodeModel, HIGHLIGHT_CACHE, MAX_HIGHLIGHT_CACHE, cached_highlight, highlighted_code_runs,
    };
    use crate::messages::render::RunTheme;
    use crate::syntax::Lang;

    fn dummy_theme() -> RunTheme {
        let fg = Hsla::default();
        RunTheme {
            base_font: Font::default(),
            mono_font: Font::default(),
            code_font: Font::default(),
            foreground: fg,
            muted: fg,
            border: fg,
            link: fg,
            mention: (fg, fg),
            self_mention: (fg, fg),
            unresolved_mention_wash: fg,
            link_wash: fg,
            code_bg: fg,
            code_fg: fg,
            selection: fg,
            order: None,
            links: None,
            underline_links: false,
            dark: true,
            paragraphs: Cell::new(0),
            key: SharedString::from("test"),
        }
    }

    #[test]
    fn highlighted_code_runs_byte_sum_equals_code_len_across_languages_and_utf8() {
        let theme = dummy_theme();
        assert!(highlighted_code_runs("", Lang::Rust, &theme).is_empty());

        let samples = [
            (
                Lang::Rust,
                "fn main() {\n    let s = \"héllo 🚀 世界\";\n    // comment 日本語\n    println!(\"{s}\");\n}",
            ),
            (
                Lang::Json,
                "{\n  \"key\": \"value — café\",\n  \"nums\": [1, 2.5, true, null]\n}",
            ),
            (
                Lang::Python,
                "def greet(name: str) -> str:\n    # Ångström\n    return f\"Hi {name} 👋\"\n",
            ),
            (
                Lang::Sql,
                "SELECT id, name FROM users WHERE bio LIKE '%über%' ORDER BY id DESC;",
            ),
            (
                Lang::Plain,
                "unknown language\nwith multi-byte UTF-8: åäö € 🦀\nline 3",
            ),
        ];

        for (lang, code) in samples {
            let runs = highlighted_code_runs(code, lang, &theme);
            let total: usize = runs.iter().map(|r| r.len).sum();
            assert_eq!(
                total,
                code.len(),
                "run byte lengths must sum exactly to code.len() for {lang:?}"
            );
            // Every run boundary must lie on a UTF-8 char boundary.
            let mut offset = 0;
            for run in &runs {
                offset += run.len;
                assert!(
                    code.is_char_boundary(offset),
                    "run ended mid-UTF-8 char at {offset} for {lang:?}"
                );
            }
        }
    }

    #[test]
    fn cached_highlight_hits_evicts_and_skips_oversized_inputs() {
        let snippet = "let answer = 42; // cached";
        let first = cached_highlight(snippet, Lang::Rust);
        let second = cached_highlight(snippet, Lang::Rust);
        assert_eq!(first, second);

        // Exceed MAX_ENTRIES (64) to exercise LRU eviction cleanly.
        for i in 0..70 {
            let code = format!("let x_{i} = {i};");
            let tokens = cached_highlight(&code, Lang::Rust);
            assert_eq!(tokens.iter().map(|(l, _)| *l).sum::<usize>(), code.len());
        }

        // Oversized input (> 32 KiB) still highlights accurately without entering cache.
        let huge = "let x = 1;\n".repeat(4_000);
        assert!(huge.len() > 32 * 1024);
        let tokens = cached_highlight(&huge, Lang::Rust);
        assert_eq!(tokens.iter().map(|(l, _)| *l).sum::<usize>(), huge.len());
    }

    #[test]
    fn highlight_cache_hits_on_repeat_and_does_not_thrash_past_64_distinct_lines() {
        HIGHLIGHT_CACHE.with(|cache| {
            let mut cache = cache.borrow_mut();
            cache.entries.clear();
            cache.order.clear();
            cache.hits = 0;
            cache.misses = 0;
        });

        let stats = || {
            HIGHLIGHT_CACHE.with(|cache| {
                let c = cache.borrow();
                (c.entries.len(), c.order.len(), c.hits, c.misses)
            })
        };

        // Repeated calls through both `cached_highlight` and `CodeModel::new` hit the cache.
        let block = "fn fib(n: u64) -> u64 { if n < 2 { n } else { fib(n - 1) + fib(n - 2) } }";
        let first = cached_highlight(block, Lang::Rust);
        let (_, _, hits, misses) = stats();
        assert_eq!((hits, misses), (0, 1));

        let second = cached_highlight(block, Lang::Rust);
        assert_eq!(first, second);
        let model = CodeModel::new(block.to_owned(), Some("rust".to_owned()));
        assert_eq!(model.tokens, first);
        let (_, _, hits, misses) = stats();
        assert_eq!(
            (hits, misses),
            (2, 1),
            "repeated highlight and CodeModel::new must hit the cache without re-highlighting"
        );

        // 200 distinct lines (> old 64-entry cap) must stay resident without thrashing.
        let lines: Vec<String> = (0..200)
            .map(|i| format!("let line_{i}: usize = {i} * 2;"))
            .collect();
        for line in &lines {
            let tokens = cached_highlight(line, Lang::Rust);
            assert_eq!(tokens.iter().map(|(l, _)| *l).sum::<usize>(), line.len());
        }
        let (entries_after_fill, _, hits_before, misses_before) = stats();
        assert_eq!(entries_after_fill, 201);

        for line in &lines {
            let _ = cached_highlight(line, Lang::Rust);
        }
        let (_, _, hits_after, misses_after) = stats();
        assert_eq!(
            misses_after, misses_before,
            "re-reading 200 distinct lines must produce zero cache misses"
        );
        assert_eq!(hits_after - hits_before, 200);

        // Exceeding MAX_HIGHLIGHT_CACHE evicts cleanly and keeps entries & ring bounded.
        for i in 0..(MAX_HIGHLIGHT_CACHE + 64) {
            let code = format!("const EVICT_{i}: u32 = {i};");
            let _ = cached_highlight(&code, Lang::Rust);
        }
        let (entries_len, order_len, _, _) = stats();
        assert_eq!(entries_len, MAX_HIGHLIGHT_CACHE);
        assert_eq!(order_len, MAX_HIGHLIGHT_CACHE);
    }

    #[test]
    fn preformatted_preserves_links_mentions_channels_emoji_dates_and_colors() {
        use slackless_core::types::rich_text::{
            BroadcastElement, BroadcastRange, ChannelElement, ColorElement, DateElement,
            EmojiElement, LinkElement, RichTextElement, RichTextPreformatted, TextElement,
            UserElement, UsergroupElement,
        };
        use slackless_core::types::{ChannelId, UserId, UsergroupId};

        let curl_block = RichTextPreformatted {
            elements: vec![
                RichTextElement::Text(TextElement {
                    text: "curl ".into(),
                    style: None,
                }),
                RichTextElement::Link(LinkElement {
                    url: "https://api.example.com/v1".into(),
                    text: None,
                    style: None,
                }),
                RichTextElement::Text(TextElement {
                    text: " # ".into(),
                    style: None,
                }),
                RichTextElement::Link(LinkElement {
                    url: "https://docs.example.com".into(),
                    text: Some("docs".into()),
                    style: None,
                }),
                RichTextElement::Text(TextElement {
                    text: "\n".into(),
                    style: None,
                }),
            ],
            border: None,
            language: Some("bash".into()),
        };
        let curl_model = CodeModel::preformatted(&curl_block);
        assert_eq!(
            curl_model.code.as_ref(),
            "curl https://api.example.com/v1 # docs"
        );
        let theme = dummy_theme();
        let runs = curl_model.runs(&theme);
        assert_eq!(
            runs.iter().map(|r| r.len).sum::<usize>(),
            curl_model.code.len()
        );

        let mixed_block = RichTextPreformatted {
            elements: vec![
                RichTextElement::Text(TextElement {
                    text: "owner=".into(),
                    style: None,
                }),
                RichTextElement::User(UserElement {
                    user_id: UserId::from("U123"),
                    style: None,
                }),
                RichTextElement::Text(TextElement {
                    text: " group=".into(),
                    style: None,
                }),
                RichTextElement::Usergroup(UsergroupElement {
                    usergroup_id: UsergroupId::from("S456"),
                    style: None,
                }),
                RichTextElement::Text(TextElement {
                    text: " chan=".into(),
                    style: None,
                }),
                RichTextElement::Channel(ChannelElement {
                    channel_id: ChannelId::from("C789"),
                    style: None,
                }),
                RichTextElement::Text(TextElement {
                    text: " ".into(),
                    style: None,
                }),
                RichTextElement::Broadcast(BroadcastElement {
                    range: BroadcastRange::Here,
                    style: None,
                }),
                RichTextElement::Text(TextElement {
                    text: " ".into(),
                    style: None,
                }),
                RichTextElement::Emoji(EmojiElement {
                    name: "rocket".into(),
                    unicode: Some("1f680".into()),
                    skin_tone: None,
                    style: None,
                }),
                RichTextElement::Text(TextElement {
                    text: " ".into(),
                    style: None,
                }),
                RichTextElement::Emoji(EmojiElement {
                    name: "party_parrot".into(),
                    unicode: None,
                    skin_tone: None,
                    style: None,
                }),
                RichTextElement::Text(TextElement {
                    text: " ".into(),
                    style: None,
                }),
                RichTextElement::Date(DateElement {
                    timestamp: 1_700_000_000,
                    format: "{date_short}".into(),
                    url: None,
                    fallback: Some("Nov 14".into()),
                }),
                RichTextElement::Text(TextElement {
                    text: " ".into(),
                    style: None,
                }),
                RichTextElement::Color(ColorElement {
                    value: "#FF00AA".into(),
                }),
                RichTextElement::Unknown {
                    r#type: "future_widget".into(),
                    raw: serde_json::json!({}),
                },
            ],
            border: None,
            language: None,
        };
        let mixed_model = CodeModel::preformatted(&mixed_block);
        assert_eq!(
            mixed_model.code.as_ref(),
            "owner=@U123 group=@S456 chan=#C789 @here 🚀 :party_parrot: Nov 14 #FF00AA"
        );
        let mixed_runs = mixed_model.runs(&theme);
        assert_eq!(
            mixed_runs.iter().map(|r| r.len).sum::<usize>(),
            mixed_model.code.len()
        );
    }

    #[gpui_kit::gpui::test]
    fn preformatted_code_block_copy_button_copies_link_tokens(cx: &mut gpui_kit::TestAppContext) {
        use ::gpui::{AppContext as _, Context, IntoElement, Modifiers, Render, Window};
        use gpui_kit::base::Root;
        use slackless_core::types::rich_text::{
            LinkElement, RichTextElement, RichTextPreformatted, TextElement,
        };

        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });

        struct Host {
            model: CodeModel,
        }
        impl Render for Host {
            fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                let theme = RunTheme::body(cx, SharedString::from("pre-copy"), 0, None);
                super::code_block(&self.model, &theme)
            }
        }

        let block = RichTextPreformatted {
            elements: vec![
                RichTextElement::Text(TextElement {
                    text: "curl ".into(),
                    style: None,
                }),
                RichTextElement::Link(LinkElement {
                    url: "https://api.example.com/v1".into(),
                    text: None,
                    style: None,
                }),
            ],
            border: None,
            language: Some("bash".into()),
        };
        let model = CodeModel::preformatted(&block);

        let (_, vcx) = cx.add_window_view(move |window, cx| {
            let host = cx.new(|_| Host { model });
            Root::new(host, window, cx)
        });
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        let copy_pt = vcx
            .debug_bounds("copy-code-pre-copy-0")
            .expect("copy button must render")
            .center();
        vcx.simulate_click(copy_pt, Modifiers::default());
        vcx.run_until_parked();
        let copied = vcx.read(|cx| {
            cx.read_from_clipboard()
                .and_then(|item| item.text())
                .unwrap_or_default()
        });
        assert_eq!(copied, "curl https://api.example.com/v1");
    }

    #[gpui_kit::gpui::test]
    fn copy_button_suppresses_hover_enter_during_scroll_but_allows_leave(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use ::gpui::{
            AppContext as _, Context, IntoElement, Modifiers, MouseMoveEvent, Render, Window,
            point, px,
        };
        use gpui_kit::base::Root;

        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });

        struct HoverHost {
            model: CodeModel,
        }
        impl Render for HoverHost {
            fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                let theme = RunTheme::body(cx, SharedString::from("hover-scroll"), 0, None);
                super::code_block(&self.model, &theme)
            }
        }

        let model = CodeModel::new("let x = 1;".to_owned(), Some("rust".to_owned()));
        let (_, vcx) = cx.add_window_view(move |window, cx| {
            let host = cx.new(|_| HoverHost { model });
            Root::new(host, window, cx)
        });
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        let copy_bounds = vcx
            .debug_bounds("copy-code-hover-scroll-0")
            .expect("copy button must render");
        let copy_pt = copy_bounds.center();
        let outside_pt = point(px(2.), copy_pt.y);
        assert!(
            !copy_bounds.contains(&outside_pt),
            "outside point must lie clear of the top-right copy button"
        );
        assert!(
            vcx.debug_bounds("code-tooltip-Copy").is_none(),
            "copy tooltip must start hidden"
        );

        // 1. Hover-enter while actively scrolling must be suppressed (tooltip stays hidden).
        crate::perf::reset_for_test();
        crate::perf::record_scroll_activity();
        vcx.simulate_event(MouseMoveEvent {
            position: copy_pt,
            pressed_button: None,
            modifiers: Modifiers::default(),
        });
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        assert!(
            vcx.debug_bounds("code-tooltip-Copy").is_none(),
            "hover-enter during active scroll must not reveal the copy tooltip"
        );

        // 2. Once scroll settles, moving off and back onto the copy button reveals the tooltip.
        crate::perf::reset_for_test();
        vcx.simulate_event(MouseMoveEvent {
            position: outside_pt,
            pressed_button: None,
            modifiers: Modifiers::default(),
        });
        vcx.simulate_event(MouseMoveEvent {
            position: copy_pt,
            pressed_button: None,
            modifiers: Modifiers::default(),
        });
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        assert!(
            vcx.debug_bounds("code-tooltip-Copy").is_some(),
            "idle hover-enter must reveal the copy tooltip"
        );

        // 3. Hover-leave during active scroll MUST still clear the shown tooltip cleanly.
        crate::perf::record_scroll_activity();
        vcx.simulate_event(MouseMoveEvent {
            position: outside_pt,
            pressed_button: None,
            modifiers: Modifiers::default(),
        });
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        assert!(
            vcx.debug_bounds("code-tooltip-Copy").is_none(),
            "hover-leave during active scroll must still clear the copy tooltip"
        );

        crate::perf::reset_for_test();
    }
}
