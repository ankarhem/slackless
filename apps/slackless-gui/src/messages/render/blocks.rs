//! Block-level layout of a message body: rich-text containers, lists, the body itself (its
//! model cached per message in the transcript), and the `mrkdwn` entry point Block Kit text
//! objects render through.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use gpui_kit::component::{ActiveTheme as _, h_flex, v_flex};
use gpui_kit::gpui::prelude::FluentBuilder as _;
use gpui_kit::gpui::{
    AnyElement, App, Div, FontWeight, Hsla, InteractiveElement as _, IntoElement,
    ParentElement as _, SharedString, StatefulInteractiveElement as _, Styled as _, Window, div,
    px,
};
use slackless_core::types::{Block, ChannelId, Message, Ts};

use super::super::code_block::code_block;
use super::super::{LinkHandler, LinkTarget, route_link};
use super::body::{
    BodyCache, BodyModel, BodyPart, Container, MrkdwnBlock, memoized_containers, memoized_mrkdwn,
};
use super::cards::render_huddle_thread_card;
use super::inline::{RunTheme, jumbomoji_elements, render_segments};
use super::model::TextOpts;
use crate::blockkit::{self, KitCx};
use crate::fixtures::Fixtures;
use crate::preferences::display_prefs;

/// The containers of one `rich_text` block: paragraphs, lists, quotes, headers and rules laid
/// out as Slack's `.p-rich_text_*` blocks.
pub(in crate::messages) fn render_containers(
    containers: &[Container],
    theme: &RunTheme,
) -> Vec<AnyElement> {
    containers
        .iter()
        .map(|container| match container {
            Container::Paragraph(segments) => render_segments(segments, theme).into_any_element(),
            Container::List {
                indent,
                ordered,
                items,
            } => render_list(*indent, *ordered, items, theme).into_any_element(),
            Container::Quote(segments) => div()
                .border_l_2()
                .border_color(theme.border)
                .pl_3()
                .child(render_segments(segments, theme))
                .into_any_element(),
            Container::Code(code) => code_block(code, theme).into_any_element(),
            Container::Header {
                level,
                segments,
                space_above,
            } => {
                // Slack's `.p-rich_text_header`: 18px Black for Big, 15px Black for
                // Medium and 15px Bold for Small, each on a 22.5px line, with 1em
                // above (none as the first container) and 4px below.
                let (size, weight) = match level {
                    1 => (18., FontWeight::BLACK),
                    2 => (15., FontWeight::BLACK),
                    _ => (15., FontWeight::BOLD),
                };
                div()
                    .when(*space_above, |header| header.mt(px(15.)))
                    .mb(px(4.))
                    .text_size(px(size))
                    .line_height(px(22.5))
                    .font_weight(weight)
                    .child(render_segments(segments, theme))
                    .into_any_element()
            }
            // Slack's `.p-rich_text_divider`: a full-width rule, 8px clear above and below.
            Container::Divider => div()
                .w_full()
                .my_2()
                .h(px(1.))
                .bg(theme.border)
                .into_any_element(),
        })
        .collect()
}

/// A rich-text list: Slack's disc sits 10px in, its text 28px in, nesting 22px a level.
fn render_list(
    indent: u32,
    ordered: bool,
    items: &[(gpui_kit::gpui::SharedString, Vec<super::model::Segment>)],
    theme: &RunTheme,
) -> Div {
    let indent = px(10. + 22. * indent as f32);
    let mut column = v_flex().gap_1();
    for (marker, segments) in items {
        column = column.child(
            h_flex()
                .items_start()
                .pl(indent)
                .child(
                    div()
                        .flex_none()
                        .w(px(18.))
                        .when(!ordered, |marker| {
                            marker.text_size(px(20.)).line_height(px(22.))
                        })
                        .text_color(theme.foreground)
                        .child(marker.clone()),
                )
                .child(render_segments(segments, theme)),
        );
    }
    column
}

/// A mrkdwn body's blocks laid out: paragraphs, blank-line breaks, quote bars and code
/// blocks, the edit marker on its own line after a closing code block.
pub(in crate::messages) fn render_mrkdwn(blocks: &[MrkdwnBlock], theme: &RunTheme) -> Div {
    let mut column = v_flex().min_w_0();
    for block in blocks {
        column = match block {
            MrkdwnBlock::Code(code) => column.child(div().my_1().child(code_block(code, theme))),
            MrkdwnBlock::Break => column.child(div().h(px(8.))),
            MrkdwnBlock::Line(segments) if !segments.is_empty() => {
                column.child(render_segments(segments, theme))
            }
            MrkdwnBlock::Quote(lines) => {
                let mut quote_col = v_flex().flex_1().min_w_0();
                for line in lines {
                    quote_col = match line {
                        None => quote_col.child(div().h(px(6.))),
                        Some(segments) if !segments.is_empty() => {
                            quote_col.child(render_segments(segments, theme))
                        }
                        Some(_) => quote_col,
                    };
                }
                column.child(
                    h_flex()
                        .my_0p5()
                        .gap_2p5()
                        .items_stretch()
                        .min_w_0()
                        .child(div().flex_none().w(px(4.)).rounded_full().bg(theme.border))
                        .child(quote_col),
                )
            }
            MrkdwnBlock::Line(_) => column,
            MrkdwnBlock::Edited => column.child(edited_badge(
                format!("{}-edited", theme.key),
                theme.muted,
                theme.links.clone(),
            )),
        };
    }
    column
}

/// Clickable `(edited)` badge for non-inline endings (code blocks, blockquotes, jumbomoji):
/// underlines on hover and opens the message's edit-history diff viewer on click.
fn edited_badge(
    id: impl Into<SharedString>,
    muted: Hsla,
    links: Option<LinkHandler>,
) -> AnyElement {
    let id = id.into();
    let badge = div()
        .id(id.clone())
        .debug_selector(|| id.to_string())
        .self_start()
        .text_xs()
        .text_color(muted)
        .child("(edited)");
    if let Some(links) = links {
        badge
            .cursor_pointer()
            .hover(|el| el.underline())
            .on_click(move |_, window, cx| {
                cx.stop_propagation();
                route_link(
                    Some(&links),
                    LinkTarget::EditHistory {
                        channel: ChannelId::from(""),
                        ts: Ts::from(""),
                    },
                    window,
                    cx,
                );
            })
            .into_any_element()
    } else {
        badge.into_any_element()
    }
}

/// Wrap `links` so placeholder `LinkTarget::EditHistory` activations from cached `BodyModel`
/// paragraphs or standalone `(edited)` badges are stamped with this message's `(channel, ts)`.
/// Falls back to `fallback_channel` whenever `message.channel` is absent or empty.
fn message_links(
    kcx: &KitCx,
    message: &Message,
    fallback_channel: Option<&ChannelId>,
) -> Option<LinkHandler> {
    let inner = kcx.links.as_ref()?.clone();
    let ch = message
        .channel
        .as_ref()
        .filter(|c| !c.as_str().is_empty())
        .or_else(|| fallback_channel.filter(|c| !c.as_str().is_empty()))
        .cloned()
        .unwrap_or_else(|| ChannelId::from(""));
    let ts = message.ts.clone();
    Some(Rc::new(
        move |target: LinkTarget, window: &mut Window, cx: &mut App| {
            let target = match target {
                LinkTarget::EditHistory {
                    channel,
                    ts: target_ts,
                } if target_ts.as_str().is_empty() => LinkTarget::EditHistory {
                    channel: if channel.as_str().is_empty() {
                        ch.clone()
                    } else {
                        channel
                    },
                    ts: ts.clone(),
                },
                other => other,
            };
            inner(target, window, cx);
        },
    ))
}
/// The body of `message` in the transcript: its [`BodyModel`] from the list's `cache`, so a
/// frame renders without parsing the message again.
pub(in crate::messages) fn message_body_cached(
    message: &Rc<Message>,
    channel: Option<&ChannelId>,
    cache: &RefCell<BodyCache>,
    fixtures: &Arc<Fixtures>,
    kcx: &KitCx,
    cx: &App,
) -> Div {
    let prefs = display_prefs(cx);
    let model =
        cache
            .borrow_mut()
            .get_or_insert(message, fixtures, prefs.emoji_text_mode, prefs.clock_24h);
    render_body(message, channel, &model, kcx, cx)
}

/// The body of `message` outside the transcript (cards, pop-outs): modeled for this render.
pub(in crate::messages) fn message_body(
    message: &Message,
    channel: Option<&ChannelId>,
    kcx: &KitCx,
    cx: &App,
) -> Div {
    let prefs = display_prefs(cx);
    let model = BodyModel::new_with_clock(
        message,
        kcx.fixtures,
        TextOpts {
            emoji_text: prefs.emoji_text_mode,
            verbatim: false,
        },
        prefs.clock_24h,
    );
    render_body(message, channel, &model, kcx, cx)
}

fn render_body(
    message: &Message,
    channel: Option<&ChannelId>,
    model: &BodyModel,
    kcx: &KitCx,
    cx: &App,
) -> Div {
    let has_kit = message
        .blocks
        .iter()
        .any(|block| matches!(block, Block::Unknown { .. }));
    let mut column = v_flex()
        .min_w_0()
        .gap_1()
        .text_sm()
        .when(has_kit || !message.attachments.is_empty(), |column| {
            column.gap_2()
        });
    if message.subtype == Some(slackless_core::types::MessageSubtype::HuddleThread)
        && let Some(card) = render_huddle_thread_card(message, kcx, cx)
    {
        return column.child(card);
    }
    let body_links = message_links(kcx, message, channel);
    // Jumbomoji: when enabled (and not in plain-text emoji mode) and the message is 1..=5 emoji only, render them large (32px).
    let display = display_prefs(cx);
    if display.jumbomoji
        && !display.emoji_text_mode
        && !has_kit
        && message.attachments.is_empty()
        && message.files.is_empty()
        && let Some(jumbos) = jumbomoji_elements(&message.text, kcx.fixtures)
    {
        column = column.child(h_flex().items_center().gap_1p5().children(jumbos));
        if model.edited {
            let muted = cx.theme().muted_foreground;
            column = column.child(edited_badge(
                format!("msg-{}-edited-jumbo", message.ts),
                muted,
                body_links,
            ));
        }
        return column;
    }
    let opts = TextOpts {
        emoji_text: display.emoji_text_mode,
        verbatim: false,
    };
    let mut rendered = 0;
    for (ix, (block, part)) in message.blocks.iter().zip(&model.parts).enumerate() {
        match part {
            BodyPart::Rich(containers) => {
                let (key, order) = kcx.text_theme();
                let elements = render_containers(
                    containers,
                    &RunTheme::body(cx, key.into(), order, body_links.clone()),
                );
                rendered += elements.len();
                column = column.children(elements);
            }
            BodyPart::Table(parsed) => {
                rendered += 1;
                column = column.child(blockkit::render_parsed_table_block(parsed, ix, kcx, cx));
            }
            BodyPart::DataTable(parsed) => {
                rendered += 1;
                column = column.child(blockkit::render_parsed_data_table_block(
                    parsed, ix, kcx, cx,
                ));
            }
            BodyPart::Kit => {
                if let Block::Unknown { r#type, raw } = block
                    && let Some(el) = blockkit::block(r#type, raw, ix, kcx, cx)
                {
                    rendered += 1;
                    column = column.child(el);
                }
            }
        }
    }
    if rendered == 0 && !message.text.is_empty() {
        let (key, order) = kcx.text_theme();
        let theme = RunTheme::body(cx, key.into(), order, body_links.clone());
        column = column.child(render_mrkdwn(&model.fallback(kcx.fixtures, opts), &theme));
    }
    if model.edited && !model.edited_inline {
        let muted = cx.theme().muted_foreground;
        column = column.child(edited_badge(
            format!("msg-{}-edited", message.ts),
            muted,
            body_links,
        ));
    }
    let attachments = blockkit::attachments(message, kcx, cx);
    column.children(attachments)
}

/// One block of a message (or attachment): `rich_text` here, everything else through
/// [`blockkit::block`]. `rich_text` containers are memoized across frames so attachments,
/// tables, and nested cards render without re-parsing on every scroll frame.
pub(crate) fn render_block(
    block: &Block,
    ix: usize,
    kcx: &KitCx,
    edited: bool,
    cx: &App,
) -> Vec<AnyElement> {
    match block {
        Block::RichText(rich) => {
            let (key, order) = kcx.text_theme();
            let prefs = display_prefs(cx);
            let modeled = memoized_containers(
                &rich.elements,
                kcx.fixtures,
                prefs.emoji_text_mode,
                prefs.clock_24h,
                edited,
            );
            render_containers(
                &modeled,
                &RunTheme::body(cx, key.into(), order, kcx.links.clone()),
            )
        }
        Block::Unknown { r#type, raw } => blockkit::block(r#type, raw, ix, kcx, cx)
            .into_iter()
            .collect(),
    }
}

/// Renders Slack mrkdwn (Block Kit text objects, attachment text), one line per paragraph:
/// `*bold*`, `_italic_`, `~strike~`, `` `code` ``, `<@user>` / `<#channel>` / `<!here>` chips,
/// `<url|label>` links and `:emoji:` (custom emoji as images). `muted` renders plain runs in
/// the muted color (Block Kit context blocks). Unknown markup stays literal. With a link
/// handler (see [`KitCx`]) the text is selectable and its links route through it. The text is
/// modeled once per text (see [`memoized_mrkdwn`]), so a frame re-renders without parsing.
pub(crate) fn mrkdwn(text: &str, kcx: &KitCx, muted: bool, cx: &App) -> Div {
    mrkdwn_with_verbatim(text, kcx, muted, false, cx)
}

/// Render Slack `mrkdwn`, honoring Block Kit's `verbatim` flag (`F-COLLAB-758`): when `verbatim`
/// is `true`, raw un-bracketed URLs stay literal instead of being auto-linked.
pub(crate) fn mrkdwn_with_verbatim(
    text: &str,
    kcx: &KitCx,
    muted: bool,
    verbatim: bool,
    cx: &App,
) -> Div {
    let (key, order) = kcx.text_theme();
    let mut theme = RunTheme::body(cx, key.into(), order, kcx.links.clone());
    if muted {
        theme.foreground = theme.muted;
    }
    let prefs = display_prefs(cx);
    let blocks = memoized_mrkdwn(
        text,
        verbatim,
        kcx.fixtures,
        prefs.emoji_text_mode,
        prefs.clock_24h,
    );
    render_mrkdwn(&blocks, &theme)
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::gpui;
    use slackless_core::types::Attachment;
    use slackless_core::types::rich_text::{
        RichTextBlock, RichTextContainer, RichTextElement, RichTextSection, TextElement,
    };

    fn rt_block(text: &str) -> Block {
        Block::RichText(RichTextBlock {
            block_id: None,
            elements: vec![RichTextContainer::Section(RichTextSection {
                elements: vec![RichTextElement::Text(TextElement {
                    text: text.to_owned(),
                    style: None,
                })],
            })],
        })
    }

    #[gpui::test]
    fn render_body_assigns_strictly_increasing_document_order_across_body_tables_and_attachments(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });

        let fixtures = Arc::new(crate::fixtures::load());
        let ts = Ts::from("1700000123.000456");
        let table_raw = crate::blockkit::serde_json::json!({
            "type": "table",
            "rows": [
                [
                    {
                        "type": "rich_text",
                        "elements": [{
                            "type": "rich_text_section",
                            "elements": [{ "type": "text", "text": "Cell A" }]
                        }]
                    },
                    {
                        "type": "rich_text",
                        "elements": [{
                            "type": "rich_text_section",
                            "elements": [{ "type": "text", "text": "Cell B" }]
                        }]
                    }
                ]
            ]
        });

        let message = Message {
            ts: ts.clone(),
            blocks: vec![
                rt_block("Body intro"),
                Block::Unknown {
                    r#type: "table".to_owned(),
                    raw: table_raw,
                },
                rt_block("Body outro"),
            ],
            attachments: vec![
                Attachment {
                    color: Some("good".into()),
                    pretext: Some("Att pretext".into()),
                    blocks: vec![rt_block("Att block 1"), rt_block("Att block 2")],
                    ..Default::default()
                },
                Attachment {
                    color: Some("warning".into()),
                    text: Some("Att 2 text".into()),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };

        let recorded = cx.update(|cx| {
            let kcx = KitCx::new(&fixtures, None, &ts);
            let (_, orders) = super::super::inline::record_paragraph_orders(|| {
                message_body(&message, None, &kcx, cx)
            });
            orders
        });

        let texts: Vec<&str> = recorded.iter().map(|(t, _)| t.as_ref()).collect();
        assert_eq!(
            texts,
            vec![
                "Body intro",
                "Cell A",
                "Cell B",
                "Body outro",
                "Att pretext",
                "Att block 1",
                "Att block 2",
                "Att 2 text",
            ]
        );
        for pair in recorded.windows(2) {
            assert!(
                pair[0].1 < pair[1].1,
                "document_order must strictly increase: {:?} ({}) vs {:?} ({})",
                pair[0].0,
                pair[0].1,
                pair[1].0,
                pair[1].1,
            );
        }
    }

    #[gpui_kit::gpui::test]
    fn message_links_uses_fallback_channel_when_message_channel_missing(
        cx: &mut gpui::TestAppContext,
    ) {
        use gpui_kit::AppContext as _;
        cx.update(gpui_kit::init);
        let fixtures = Arc::new(crate::fixtures::load());
        let ts = Ts::from("1700000123.000400");
        let fallback_ch = ChannelId::from("C0FALLBACK");
        let own_ch = ChannelId::from("C0OWN");

        let captured: Rc<RefCell<Vec<LinkTarget>>> = Rc::new(RefCell::new(Vec::new()));
        let cap_in = Rc::clone(&captured);
        let handler: LinkHandler = Rc::new(move |target, _, _| {
            cap_in.borrow_mut().push(target);
        });

        struct Dummy;
        impl gpui::Render for Dummy {
            fn render(
                &mut self,
                _: &mut Window,
                _: &mut gpui::Context<Self>,
            ) -> impl gpui::IntoElement {
                div()
            }
        }

        let (_root, vcx) = cx.add_window_view(|window, cx| {
            let view = cx.new(|_| Dummy);
            gpui_kit::base::Root::new(view, window, cx)
        });
        vcx.update(|window, cx| {
            let kcx = KitCx::new(&fixtures, None, &ts).with_links(handler);
            let placeholder = LinkTarget::EditHistory {
                channel: ChannelId::from(""),
                ts: Ts::from(""),
            };

            // 1. `message.channel == None` falls back to `fallback_channel`.
            let msg_none = Message {
                ts: ts.clone(),
                channel: None,
                ..Default::default()
            };
            let wrapped = message_links(&kcx, &msg_none, Some(&fallback_ch))
                .expect("message_links returns handler");
            wrapped(placeholder.clone(), window, cx);

            // 2. `message.channel == Some("")` also falls back to `fallback_channel`.
            let msg_empty = Message {
                ts: ts.clone(),
                channel: Some(ChannelId::from("")),
                ..Default::default()
            };
            let wrapped_empty = message_links(&kcx, &msg_empty, Some(&fallback_ch))
                .expect("message_links returns handler");
            wrapped_empty(placeholder.clone(), window, cx);

            // 3. Non-empty `message.channel` takes precedence over `fallback_channel`.
            let msg_own = Message {
                ts: ts.clone(),
                channel: Some(own_ch.clone()),
                ..Default::default()
            };
            let wrapped_own = message_links(&kcx, &msg_own, Some(&fallback_ch))
                .expect("message_links returns handler");
            wrapped_own(placeholder, window, cx);
        });

        assert_eq!(
            captured.borrow().as_slice(),
            &[
                LinkTarget::EditHistory {
                    channel: fallback_ch.clone(),
                    ts: ts.clone(),
                },
                LinkTarget::EditHistory {
                    channel: fallback_ch,
                    ts: ts.clone(),
                },
                LinkTarget::EditHistory {
                    channel: own_ch,
                    ts,
                },
            ]
        );
    }
}
