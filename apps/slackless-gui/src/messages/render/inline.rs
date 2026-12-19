//! Inline text themes and the elements built from a paragraph's segments
//! ([`super::model`]); shortcode and color helpers.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::rc::Rc;
use std::sync::Arc;

use gpui_kit::component::{ActiveTheme as _, Icon, h_flex};
use gpui_kit::gpui::{
    AnyElement, App, Div, ElementId, Font, FontStyle, FontWeight, Hsla, InteractiveElement as _,
    InteractiveText, IntoElement, ParentElement as _, SharedString,
    StatefulInteractiveElement as _, StrikethroughStyle, Styled as _, StyledText, TextRun,
    UnderlineStyle, div, px, relative, rgb,
};
use slackless_core::domain::mrkdwn::{
    Directory, mrkdwn_to_plain_with, parse_mrkdwn_spans, replace_shortcodes_with,
};
use slackless_core::types::TextStyle;

use super::super::{INLINE_EMOJI, LinkHandler, LinkTarget, route_link};
use super::SelectableParagraph;
use super::model::{RunStyle, Segment, TextOpts, TextPiece, Tone, line_segments_with_clock};
use crate::emoji;
use crate::fixtures::Fixtures;

pub(in crate::messages) const DEFAULT_FLAGS: RunFlags = RunFlags {
    bold: false,
    semibold: false,
    italic: false,
    strike: false,
    underline: false,
    code: false,
};

/// Mention chip style: semibold link color on an accent wash (guide section 10).
pub(in crate::messages) fn mention_flags() -> RunFlags {
    RunFlags {
        semibold: true,
        ..DEFAULT_FLAGS
    }
}

/// Inline style flags one text run carries.
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub(in crate::messages) struct RunFlags {
    pub(in crate::messages) bold: bool,
    pub(in crate::messages) semibold: bool,
    pub(in crate::messages) italic: bool,
    pub(in crate::messages) strike: bool,
    pub(in crate::messages) underline: bool,
    pub(in crate::messages) code: bool,
}

/// Theme-resolved fonts and colors shared by every run of one message render.
pub(in crate::messages) struct RunTheme {
    pub(in crate::messages) base_font: Font,
    /// Code blocks' face, sized by the block.
    pub(in crate::messages) mono_font: Font,
    /// Inline code's face: smaller glyphs at the body size (see
    /// [`crate::theme::INLINE_CODE_FAMILY`]).
    pub(in crate::messages) code_font: Font,
    pub(in crate::messages) foreground: Hsla,
    pub(in crate::messages) muted: Hsla,
    pub(in crate::messages) border: Hsla,
    pub(in crate::messages) link: Hsla,
    /// Another person's `@mention` or a usergroup mention: Slack's blue text and pill wash
    /// ([`crate::theme::mention`]).
    pub(in crate::messages) mention: (Hsla, Hsla),
    /// A mention addressed to you: Slack's yellow text and wash ([`crate::theme::self_mention`]).
    pub(in crate::messages) self_mention: (Hsla, Hsla),
    /// Neutral grey wash for an inline unresolved-mention placeholder pill.
    pub(in crate::messages) unresolved_mention_wash: Hsla,
    /// Slack's tint behind chip links: address-labelled links and app chips.
    pub(in crate::messages) link_wash: Hsla,
    pub(in crate::messages) code_bg: Hsla,
    /// Inline `code` text (Slack's orange / red, see [`crate::theme::code_foreground`]).
    pub(in crate::messages) code_fg: Hsla,
    /// The window-selection highlight of selectable paragraphs.
    pub(in crate::messages) selection: Hsla,
    /// Selection document order of this theme's first paragraph; `None` renders plain,
    /// unselectable text (previews).
    pub(in crate::messages) order: Option<u64>,
    /// Routing for this text's links; `None` falls back to [`open_link_default`].
    pub(in crate::messages) links: Option<LinkHandler>,
    /// Always underline website links (Preferences > Accessibility > Underline links).
    pub(in crate::messages) underline_links: bool,
    /// Active dark/light appearance mode (used for syntax-highlighted code runs).
    pub(in crate::messages) dark: bool,
    /// Paragraphs rendered with this theme so far: keeps each paragraph's element id unique
    /// within its message (GPUI keys interaction and accessibility state by the id path)
    /// and counts its selection document order.
    pub(in crate::messages) paragraphs: Cell<usize>,
    /// The message this render belongs to; text ids are also unique across messages.
    pub(in crate::messages) key: SharedString,
}

impl RunTheme {
    fn from_app(
        cx: &App,
        key: SharedString,
        order: Option<u64>,
        links: Option<LinkHandler>,
    ) -> Self {
        let theme = cx.theme();
        let base_font = Font {
            family: theme.font_family.clone(),
            ..Default::default()
        };
        Self {
            mono_font: Font {
                family: theme.mono_font_family.clone(),
                ..base_font.clone()
            },
            code_font: Font {
                family: crate::theme::inline_code_family(cx),
                ..base_font.clone()
            },
            foreground: theme.foreground,
            muted: theme.muted_foreground,
            border: theme.border,
            link: theme.link,
            mention: crate::theme::mention(cx),
            self_mention: crate::theme::self_mention(cx),
            unresolved_mention_wash: theme.foreground.opacity(0.14),
            link_wash: theme.link.opacity(0.1),
            code_bg: theme.secondary,
            code_fg: crate::theme::code_foreground(cx),
            selection: gpui_kit::base::Theme::global(cx).tokens.colors.selection,
            order,
            links,
            underline_links: crate::preferences::display_prefs(cx).underline_links,
            dark: theme.mode.is_dark(),
            base_font,
            paragraphs: Cell::new(0),
            key,
        }
    }

    /// The theme of selectable message-body text: paragraphs participate in the window
    /// selection from document order `order` on, links route through `links`.
    pub(in crate::messages) fn body(
        cx: &App,
        key: SharedString,
        order: u64,
        links: Option<LinkHandler>,
    ) -> Self {
        Self::from_app(cx, key, Some(order), links)
    }

    /// The theme of preview text: not selectable, links open as URLs.
    fn plain(cx: &App, key: SharedString) -> Self {
        Self::from_app(cx, key, None, None)
    }

    pub(in crate::messages) fn run(
        &self,
        run_flags: RunFlags,
        color: Option<Hsla>,
        bg: Option<Hsla>,
        len: usize,
    ) -> TextRun {
        let mut font = if run_flags.code {
            self.code_font.clone()
        } else {
            self.base_font.clone()
        };
        if run_flags.bold {
            font.weight = FontWeight::BOLD;
        } else if run_flags.semibold {
            font.weight = FontWeight::SEMIBOLD;
        }
        if run_flags.italic {
            font.style = FontStyle::Italic;
        }
        TextRun {
            len,
            font,
            color: color.unwrap_or(if run_flags.code {
                self.code_fg
            } else {
                self.foreground
            }),
            background_color: bg,
            underline: run_flags.underline.then(|| UnderlineStyle {
                thickness: px(1.),
                color: None,
                wavy: false,
            }),
            strikethrough: run_flags.strike.then(|| StrikethroughStyle {
                thickness: px(1.),
                color: None,
            }),
        }
    }

    /// A model run in this theme: its tone picks the colors (inline code its wash, links the
    /// link color and the underline preference), its flags the font.
    pub(super) fn styled(&self, style: RunStyle, len: usize) -> TextRun {
        let mut flags = style.flags;
        let (color, bg) = match style.tone {
            Tone::Text => (
                flags.code.then_some(self.code_fg),
                flags.code.then_some(self.code_bg),
            ),
            Tone::Link => {
                flags.underline |= self.underline_links;
                (Some(self.link), None)
            }
            Tone::Reference => (Some(self.link), None),
            Tone::Mention => (Some(self.mention.0), Some(self.mention.1)),
            Tone::SelfMention => (Some(self.self_mention.0), Some(self.self_mention.1)),
            Tone::UnresolvedMention => (Some(self.muted), Some(self.unresolved_mention_wash)),
            Tone::App => (Some(self.link), Some(self.link_wash)),
            Tone::Muted => (Some(self.muted), None),
        };
        self.run(flags, color, bg, len)
    }
}

pub(in crate::messages) fn flags(style: Option<&TextStyle>) -> RunFlags {
    let Some(style) = style else {
        return RunFlags::default();
    };
    RunFlags {
        bold: style.bold,
        semibold: false,
        italic: style.italic,
        strike: style.strike,
        underline: style.underline,
        code: style.code,
    }
}

#[cfg(test)]
thread_local! {
    static RECORDED_ORDERS: RefCell<Option<Vec<(SharedString, u64)>>> = const { RefCell::new(None) };
}

#[cfg(test)]
pub(super) fn record_paragraph_orders<R>(f: impl FnOnce() -> R) -> (R, Vec<(SharedString, u64)>) {
    RECORDED_ORDERS.with(|slot| *slot.borrow_mut() = Some(Vec::new()));
    let result = f();
    let recorded = RECORDED_ORDERS.with(|slot| slot.borrow_mut().take().unwrap_or_default());
    (result, recorded)
}

/// One text piece of a paragraph: selectable in the transcript when the theme has an order,
/// plain (links still clickable) otherwise.
pub(in crate::messages) fn text_element(
    piece: &TextPiece,
    n: usize,
    theme: &RunTheme,
    routed: &Option<LinkHandler>,
) -> AnyElement {
    let paragraph = theme.paragraphs.get();
    theme.paragraphs.set(paragraph + 1);
    let runs = piece
        .runs
        .iter()
        .map(|&(len, style)| theme.styled(style, len))
        .collect();
    let id = paragraph_id(&theme.key, paragraph, n, piece.hash);
    if let Some(base) = theme.order {
        let document_order = base + paragraph as u64;
        #[cfg(test)]
        RECORDED_ORDERS.with(|slot| {
            if let Some(log) = slot.borrow_mut().as_mut() {
                log.push((piece.text.clone(), document_order));
            }
        });
        return SelectableParagraph::new(
            id,
            piece.text.clone(),
            runs,
            piece.links.clone(),
            document_order,
            theme,
        )
        .into_any_element();
    }
    if piece.links.is_empty() {
        return StyledText::new(piece.text.clone())
            .with_runs(runs)
            .into_any_element();
    }
    let (ranges, targets): (Vec<_>, Vec<_>) = piece.links.iter().cloned().unzip();
    let tooltip_links = piece.links.clone();
    let styled = StyledText::new(piece.text.clone()).with_runs(runs);
    let routed = routed.clone();
    InteractiveText::new(id, styled)
        .on_click(ranges, move |ix, window, cx| {
            cx.stop_propagation();
            route_link(routed.as_ref(), targets[ix].clone(), window, cx)
        })
        .tooltip(move |ix, window, cx| {
            tooltip_links
                .iter()
                .find(|(range, _)| range.contains(&ix))
                .and_then(|(_, target)| match target {
                    LinkTarget::Url(url) => {
                        Some(crate::actions::link_url_tooltip(url.clone(), window, cx))
                    }
                    _ => None,
                })
        })
        .into_any_element()
}

/// A paragraph: its segments in a wrap row. Message text participates in the window selection
/// (one participant per paragraph, ordered with the transcript's reading order); preview text
/// stays plain. Text wraps only inside a width-constrained block: a lone text piece (most
/// paragraphs) renders in a full-width block; pieces mixed with inline images or chips shrink
/// to wrap in the row, the pieces of one text separated by Slack's 8px `c-mrkdwn__br` block.
pub(in crate::messages) fn render_segments(segments: &[Segment], theme: &RunTheme) -> Div {
    let routed = theme.links.clone();
    let single = segments.len() == 1;
    let mut row = h_flex().min_w_0().flex_wrap();
    for (n, segment) in segments.iter().enumerate() {
        match segment {
            Segment::Text {
                pieces,
                lead,
                trail,
            } => {
                if let [piece] = pieces.as_slice()
                    && single
                {
                    let key = theme.key.clone();
                    let p = theme.paragraphs.get();
                    return div()
                        .w_full()
                        .min_w_0()
                        .debug_selector(move || format!("msg-para-{key}-{p}"))
                        .child(text_element(piece, n, theme, &routed));
                }
                if *lead {
                    row = row.child(div().w_full().h_0());
                }
                for (b, piece) in pieces.iter().enumerate() {
                    if b > 0 {
                        row = row.child(div().w_full().h(px(8.)));
                    }
                    if !piece.text.is_empty() {
                        row = row.child(
                            div()
                                .min_w_0()
                                .child(text_element(piece, n, theme, &routed)),
                        );
                    }
                }
                if *trail {
                    row = row.child(div().w_full().h_0());
                }
            }
            Segment::Image(image) => {
                // A Picture: animated custom emoji play, as in Slack.
                row = row.child(
                    div()
                        .flex_none()
                        .size(px(INLINE_EMOJI))
                        .child(crate::media::Picture::new(image.clone()).radius(px(2.))),
                );
            }
            Segment::Chip {
                url,
                label,
                icon,
                icon_size,
            } => {
                let chip_ix = theme.paragraphs.get();
                theme.paragraphs.set(chip_ix + 1);
                let id = SharedString::from(format!("chip-{}-{chip_ix}-{n}", theme.key));
                let target = LinkTarget::Url(url.clone());
                let hover_key = id.clone();
                let hover_url = url.clone();
                let hover_routed = routed.clone();
                let ctx_url = url.clone();
                let ctx_routed = routed.clone();
                let routed = routed.clone();
                row = row.child(
                    // Slack's pill is 1.3em tall, inside the line.
                    h_flex()
                        .id(id.clone())
                        .debug_selector(|| id.to_string())
                        .min_w_0()
                        .items_center()
                        .line_height(relative(1.3))
                        .gap_0p5()
                        .px_0p5()
                        .rounded_sm()
                        .bg(theme.link_wash)
                        .text_color(theme.link)
                        .cursor_pointer()
                        .on_hover(move |inside: &bool, window, cx| {
                            if *inside {
                                let at = window.mouse_position();
                                crate::hover_card::link_entered(
                                    crate::hover_card::LinkTrigger {
                                        key: hover_key.clone(),
                                        url: hover_url.clone(),
                                        anchor: gpui_kit::gpui::Bounds::new(
                                            gpui_kit::gpui::point(at.x - px(12.), at.y - px(10.)),
                                            gpui_kit::gpui::size(px(40.), px(22.)),
                                        ),
                                        handler: hover_routed.clone(),
                                    },
                                    window,
                                    cx,
                                );
                            } else {
                                crate::hover_card::link_left(&hover_key, window, cx);
                            }
                        })
                        .on_mouse_down(gpui_kit::gpui::MouseButton::Right, move |_, window, cx| {
                            crate::hover_card::link_dismiss(window, cx);
                            crate::actions::set_context_link(
                                ctx_url.clone(),
                                ctx_routed.clone(),
                                window,
                                cx,
                            );
                        })
                        .on_click(move |_, window, cx| {
                            cx.stop_propagation();
                            crate::hover_card::link_dismiss(window, cx);
                            route_link(routed.as_ref(), target.clone(), window, cx)
                        })
                        .child(
                            Icon::new(*icon)
                                .flex_none()
                                .size(px(*icon_size))
                                .text_color(theme.link),
                        )
                        .child(label.clone()),
                );
            }
            Segment::ColorSwatch { hex, color } => {
                // Slack renders `#RRGGBB` inline with a crisp rounded color square beside it.
                row = row.child(
                    h_flex()
                        .flex_none()
                        .items_center()
                        .gap_1()
                        .px_1()
                        .rounded_sm()
                        .bg(theme.code_bg)
                        .child(div().text_color(theme.foreground).child(hex.clone()))
                        .child(
                            div()
                                .flex_none()
                                .size(px(11.))
                                .rounded(px(2.))
                                .bg(*color)
                                .border_1()
                                .border_color(theme.foreground.opacity(0.22)),
                        ),
                );
            }
        }
    }
    row
}

/// The stable element id of one rendered paragraph: its position in the message plus a hash
/// of its text, unique within the message and across messages.
pub(in crate::messages) fn paragraph_id(
    key: &SharedString,
    paragraph: usize,
    n: usize,
    hash: u64,
) -> ElementId {
    ElementId::Name(SharedString::from(format!(
        "text-{key}-{paragraph}-{n}-{hash:x}"
    )))
}

/// The hash a paragraph's element id carries.
pub(in crate::messages) fn text_hash(text: &str) -> u64 {
    let mut hasher = std::hash::DefaultHasher::new();
    text.hash(&mut hasher);
    hasher.finish()
}

/// `text` as the plain text the clipboard, notifications and list previews show: `@mentions`,
/// `#channels`, links and `<!date>` tokens resolved through `names` as the transcript shows
/// them, formatting markers dropped, and known `:shortcode:` emoji as their glyphs (custom
/// emoji stay `:name:`); line breaks kept.
pub(crate) fn plain_text(text: &str, names: &dyn Directory) -> String {
    replace_shortcodes_with(&mrkdwn_to_plain_with(text, names), &|code| {
        emoji::display_glyph(code).or_else(|| names.emoji_text(code))
    })
}

/// A [`mrkdwn_preview`]'s model: one paragraph with its line breaks flattened. A list that
/// keeps it (the DM previews, the Activity feed, the header topic) renders it each frame
/// without parsing again.
pub(crate) struct Preview(Vec<Segment>);

thread_local! {
    /// The previews built this session, by text, against the workspace data and emoji
    /// preference the memo holds; least-recently-used entries evict incrementally when full.
    static PREVIEWS: RefCell<Option<PreviewMemo>> = const { RefCell::new(None) };
}

struct CachedPreview {
    preview: Rc<Preview>,
    last_used: u64,
}

struct PreviewMemo {
    fixtures: Arc<Fixtures>,
    emoji_text: bool,
    clock_24h: bool,
    tz_gen: u64,
    previews: HashMap<String, CachedPreview>,
    tick: u64,
}

const PREVIEW_MEMO_CAP: usize = 1024;

/// [`preview_model`] of `text`, built once per text while the workspace data, emoji mode, clock
/// preference, and display timezone hold; for text a view re-renders every frame.
pub(crate) fn memoized_preview(text: &str, fixtures: &Arc<Fixtures>, cx: &App) -> Rc<Preview> {
    let prefs = crate::preferences::display_prefs(cx);
    let emoji_text = prefs.emoji_text_mode;
    let clock_24h = prefs.clock_24h;
    let tz_gen = super::super::time::timezone_generation();
    PREVIEWS.with(|memo| {
        let mut memo = memo.borrow_mut();
        let stale = memo.as_ref().is_none_or(|known| {
            !known.fixtures.shares_data(fixtures)
                || known.emoji_text != emoji_text
                || known.clock_24h != clock_24h
                || known.tz_gen != tz_gen
        });
        if stale {
            *memo = Some(PreviewMemo {
                fixtures: fixtures.clone(),
                emoji_text,
                clock_24h,
                tz_gen,
                previews: HashMap::new(),
                tick: 0,
            });
        }
        let Some(known) = memo.as_mut() else {
            unreachable!("set above");
        };
        known.tick += 1;
        let now = known.tick;
        if let Some(entry) = known.previews.get_mut(text) {
            entry.last_used = now;
            return entry.preview.clone();
        }
        let preview = Rc::new(preview_model(text, fixtures, emoji_text, clock_24h));
        super::body::evict_lru(&mut known.previews, PREVIEW_MEMO_CAP, |entry| {
            entry.last_used
        });
        known.previews.insert(
            text.to_owned(),
            CachedPreview {
                preview: preview.clone(),
                last_used: now,
            },
        );
        preview
    })
}

pub(crate) fn preview_model(
    text: &str,
    fixtures: &Fixtures,
    emoji_text: bool,
    clock_24h: bool,
) -> Preview {
    Preview(line_segments_with_clock(
        &parse_mrkdwn_spans(&text.replace('\n', " ")),
        fixtures,
        TextOpts {
            emoji_text,
            verbatim: false,
        },
        clock_24h,
        false,
    ))
}

/// A preview's elements: plain runs in `color`, not selectable, links opening as URLs.
pub(crate) fn render_preview(preview: &Preview, color: Hsla, key: String, cx: &App) -> Div {
    let mut theme = RunTheme::plain(cx, key.into());
    theme.foreground = color;
    render_segments(&preview.0, &theme)
}

/// Slack packs emoji code points as hex joined by `-` (`1f389`, skin tones appended).
/// Returns `None` if any code point is invalid or the input is empty so callers fall back
/// cleanly to the emoji catalog or shortcode.
pub(in crate::messages) fn unicode_glyph(hex: &str) -> Option<String> {
    let glyph: String = hex
        .split('-')
        .map(|point| u32::from_str_radix(point, 16).ok().and_then(char::from_u32))
        .collect::<Option<_>>()?;
    (!glyph.is_empty()).then_some(glyph)
}

pub(crate) fn hex_color(value: &str) -> Option<Hsla> {
    let hex = value.trim_start_matches('#');
    if hex.len() == 6 {
        u32::from_str_radix(hex, 16)
            .ok()
            .map(|color| Hsla::from(rgb(color)))
    } else {
        None
    }
}

/// If `text` consists exclusively of 1..=5 Slack `:emoji:` shortcodes (whitespace ignored),
/// return large 32px jumbomoji elements.
pub(in crate::messages) fn jumbomoji_elements(
    text: &str,
    fixtures: &Fixtures,
) -> Option<Vec<AnyElement>> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut out = Vec::new();
    let mut rest = trimmed;
    while !rest.is_empty() {
        rest = rest.trim_start();
        if rest.is_empty() {
            break;
        }
        // One shortcode, skin tone suffix included (`:+1::skin-tone-2:` is one emoji).
        let (len, code) = emoji::parse_shortcode(rest)?;
        let art = emoji::EmojiArt::of(&code, fixtures);
        if matches!(art, emoji::EmojiArt::Text(_)) {
            return None;
        }
        out.push(art.element(px(32.)).into_any_element());
        rest = &rest[len..];
        if out.len() > 5 {
            return None;
        }
    }
    (!out.is_empty()).then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::assets::IconName;
    use gpui_kit::component::v_flex;
    use gpui_kit::gpui::{self, Context, Render, Window};

    #[gpui::test]
    fn consecutive_textless_chip_paragraphs_have_distinct_element_ids(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });

        struct ChipHost;
        impl Render for ChipHost {
            fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                let theme = RunTheme::body(cx, "msg-chips".into(), 100, None);
                let first = vec![Segment::Chip {
                    url: "https://github.com/acme/one".into(),
                    label: "github.com/acme/one".into(),
                    icon: IconName::Link,
                    icon_size: 12.,
                }];
                let second = vec![Segment::Chip {
                    url: "https://github.com/acme/two".into(),
                    label: "github.com/acme/two".into(),
                    icon: IconName::Link,
                    icon_size: 12.,
                }];
                v_flex()
                    .size_full()
                    .gap_2()
                    .p_2()
                    .child(render_segments(&first, &theme))
                    .child(render_segments(&second, &theme))
            }
        }

        let (_view, vcx) = cx.add_window_view(|_, _| ChipHost);
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            let _ = window.draw(cx);
        });

        let first_bounds = vcx
            .debug_bounds("chip-msg-chips-0-0")
            .expect("first textless chip must render with counter 0");
        let second_bounds = vcx
            .debug_bounds("chip-msg-chips-1-0")
            .expect("second textless chip must render with distinct counter 1");
        assert!(
            second_bounds.origin.y > first_bounds.origin.y,
            "distinct chip paragraphs must lay out separately without colliding IDs"
        );
    }

    #[gpui::test]
    fn memoized_preview_hits_invalidates_and_evicts_lru(cx: &mut gpui::TestAppContext) {
        let fixtures = Arc::new(crate::fixtures::load());
        let other_fixtures = Arc::new(crate::fixtures::load());

        cx.update(|cx| {
            let mut settings = crate::preferences::Settings {
                emoji_text_mode: false,
                ..Default::default()
            };
            crate::preferences::set_display_prefs(&settings, cx);

            let first = memoized_preview("hello :rocket:", &fixtures, cx);
            let second = memoized_preview("hello :rocket:", &fixtures, cx);
            assert!(Rc::ptr_eq(&first, &second), "repeat preview must hit cache");

            // Changing emoji_text_mode invalidates the cache.
            settings.emoji_text_mode = true;
            crate::preferences::set_display_prefs(&settings, cx);
            let emoji_text = memoized_preview("hello :rocket:", &fixtures, cx);
            assert!(
                !Rc::ptr_eq(&first, &emoji_text),
                "emoji_text_mode toggle must invalidate preview cache"
            );

            // Switching workspace data invalidates the cache.
            let other_ws = memoized_preview("hello :rocket:", &other_fixtures, cx);
            assert!(
                !Rc::ptr_eq(&emoji_text, &other_ws),
                "new workspace Arc<Fixtures> must invalidate preview cache"
            );

            // Populate to PREVIEW_MEMO_CAP and verify LRU eviction keeps recently used entries.
            let evict_fixtures = Arc::new(crate::fixtures::load());
            let mut entries = Vec::with_capacity(PREVIEW_MEMO_CAP);
            for ix in 0..PREVIEW_MEMO_CAP {
                entries.push(memoized_preview(&format!("prev-{ix}"), &evict_fixtures, cx));
            }
            // Refresh entry 0 so entry 1 becomes oldest untouched.
            assert!(Rc::ptr_eq(
                &entries[0],
                &memoized_preview("prev-0", &evict_fixtures, cx)
            ));
            // Trigger eviction past capacity.
            let extra = memoized_preview("prev-extra", &evict_fixtures, cx);
            assert!(Rc::ptr_eq(
                &entries[0],
                &memoized_preview("prev-0", &evict_fixtures, cx)
            ));
            assert!(Rc::ptr_eq(
                &entries[PREVIEW_MEMO_CAP - 1],
                &memoized_preview(
                    &format!("prev-{}", PREVIEW_MEMO_CAP - 1),
                    &evict_fixtures,
                    cx,
                )
            ));
            assert!(Rc::ptr_eq(
                &extra,
                &memoized_preview("prev-extra", &evict_fixtures, cx)
            ));
            assert!(
                !Rc::ptr_eq(
                    &entries[1],
                    &memoized_preview("prev-1", &evict_fixtures, cx)
                ),
                "oldest untouched preview must be evicted past PREVIEW_MEMO_CAP"
            );

            // Changing display timezone must invalidate cached `<!date^...>` previews.
            settings.clock_24h = true;
            crate::preferences::set_display_prefs(&settings, cx);
            crate::messages::set_timezone_override(Some("UTC"));
            let date_text = "Standup <!date^1700000000^{time}|fallback>";
            let utc_preview = memoized_preview(date_text, &fixtures, cx);
            let Segment::Text {
                pieces: utc_pieces, ..
            } = &utc_preview.0[0]
            else {
                panic!("expected Segment::Text");
            };
            assert_eq!(utc_pieces[0].text.as_ref(), "Standup 22:13");

            crate::messages::set_timezone_override(Some("America/New_York"));
            let ny_preview = memoized_preview(date_text, &fixtures, cx);
            assert!(
                !Rc::ptr_eq(&utc_preview, &ny_preview),
                "set_timezone_override must invalidate PreviewMemo"
            );
            let Segment::Text {
                pieces: ny_pieces, ..
            } = &ny_preview.0[0]
            else {
                panic!("expected Segment::Text");
            };
            assert_eq!(ny_pieces[0].text.as_ref(), "Standup 17:13");
            crate::messages::set_timezone_override(None);
        });
    }
}
