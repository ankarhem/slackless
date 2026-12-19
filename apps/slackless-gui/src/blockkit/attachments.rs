//! Legacy Slack attachment cards, link unfurls, and message unfurls.

use super::*;

/// Legacy attachments under the message body, if any.
pub fn attachments(message: &Message, kcx: &KitCx, cx: &App) -> Option<Div> {
    if message.attachments.is_empty() {
        return None;
    }
    let show_previews = crate::preferences::display_prefs(cx).link_previews;
    let cards: Vec<Div> = message
        .attachments
        .iter()
        .enumerate()
        .filter(|(n, attachment)| {
            if is_link_unfurl_attachment(attachment) {
                if !show_previews {
                    return false;
                }
                let key = format!("{}-unfurl-{n}", kcx.ts.as_str());
                if kcx
                    .kit
                    .is_some_and(|kit| kit.read(cx).dismissed_unfurls.contains(&key))
                {
                    return false;
                }
            }
            true
        })
        .map(|(n, attachment)| attachment_card(attachment, n, kcx, cx))
        .collect();
    if cards.is_empty() {
        return None;
    }
    // Slack's cards sit about 6px under the text above them: the body's gap alone.
    Some(v_flex().gap_2().children(cards))
}

fn is_app_unfurl(attachment: &Attachment) -> bool {
    attachment
        .extra
        .get("is_app_unfurl")
        .and_then(|value| value.as_bool())
        == Some(true)
}

fn is_video_attachment(attachment: &Attachment) -> bool {
    let has_html = attachment
        .extra
        .get("video_html")
        .is_some_and(|v| !v.is_null() && v.as_str().is_none_or(|s| !s.trim().is_empty()));
    let has_width = attachment
        .extra
        .get("video_html_width")
        .is_some_and(|v| v.as_i64().is_some_and(|w| w > 0));
    has_html || has_width
}

fn attachment_open_url(attachment: &Attachment) -> Option<String> {
    attachment
        .title_link
        .clone()
        .or_else(|| attachment.from_url.clone())
        .or_else(|| attachment.original_url.clone())
}

pub(super) fn is_page_preview_attachment(attachment: &Attachment) -> bool {
    !attachment.is_msg_unfurl
        && attachment.from_url.is_some()
        && attachment.service_name.is_some()
        && attachment.color.is_none()
        && attachment.actions.is_empty()
        && !is_app_unfurl(attachment)
}

/// True for any link or video unfurl preview — both uncolored page previews
/// ([`is_page_preview_attachment`]) and colored link/video unfurls (YouTube, Vimeo, Loom,
/// Spotify) that carry no structured bot fields, blocks, or interactive actions.
pub(super) fn is_link_unfurl_attachment(attachment: &Attachment) -> bool {
    if is_page_preview_attachment(attachment) {
        return true;
    }
    !attachment.is_msg_unfurl
        && !is_app_unfurl(attachment)
        && attachment.from_url.is_some()
        && (attachment.service_name.is_some() || is_video_attachment(attachment))
        && attachment.pretext.is_none()
        && attachment.actions.is_empty()
        && attachment.fields.is_empty()
        && attachment.blocks.is_empty()
}

/// The color bar's color: `good` / `warning` / `danger`, a hex value, or the border color.
fn bar_color(color: Option<&str>, cx: &App) -> Hsla {
    let theme = cx.theme();
    match color {
        Some("good") => theme.success,
        Some("warning") => theme.warning,
        Some("danger") => theme.danger,
        Some(hex) => messages::hex_color(hex).unwrap_or(theme.border),
        None => theme.border,
    }
}

/// The attachment's own timestamp (`ts`, a number or a numeric string), in Unix seconds.
pub(super) fn attachment_secs(attachment: &Attachment) -> Option<i64> {
    attachment.ts.as_ref().and_then(|ts| {
        ts.as_i64().or_else(|| {
            ts.as_str()
                .and_then(|s| s.parse::<f64>().ok())
                .map(|secs| secs as i64)
        })
    })
}

/// `text` with Slack's link markup reduced to what it displays: `<url|label>` to `label`,
/// `<url>` to `url` (footers show links as plain muted text).
pub(super) fn link_labels(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(open) = rest.find('<') {
        let Some(close) = rest[open..].find('>').map(|close| open + close) else {
            break;
        };
        out.push_str(&rest[..open]);
        let inner = &rest[open + 1..close];
        out.push_str(inner.split_once('|').map_or(inner, |(_, label)| label));
        rest = &rest[close + 1..];
    }
    out.push_str(rest);
    out
}

/// Slack's card for a shared message link (`is_msg_unfurl`): a bordered box with the author's
/// avatar, name and day, "Posted in #channel", then the message itself (its blocks when it
/// has them, else its mrkdwn text — never both, they carry the same words).
fn message_unfurl(attachment: &Attachment, n: usize, kcx: &KitCx, cx: &App) -> Div {
    let theme = cx.theme();
    let muted = theme.muted_foreground;
    let fixtures = kcx.fixtures;
    let extra = |key: &str| attachment.extra.get(key).and_then(|value| value.as_str());
    let name = extra("author_subname")
        .or(attachment.author_name.as_deref())
        .unwrap_or_default()
        .to_owned();
    // The author's photo; for someone the workspace snapshot lacks, the card's own icon.
    let author = extra("author_id").map(UserId::from);
    let avatar = match (
        &author,
        attachment
            .author_icon
            .as_deref()
            .and_then(valid_http_image_url),
    ) {
        (Some(user), Some(icon)) if fixtures.user(user).is_none() => Some(
            div()
                .size(px(36.))
                .flex_none()
                .rounded(px(7.))
                .overflow_hidden()
                .child(img(SharedString::from(icon.to_owned())).size_full()),
        ),
        (Some(user), _) => Some(avatars::user_chip(fixtures, user, 36.)),
        (None, _) => None,
    };
    let day = attachment_secs(attachment).map(messages::short_date);
    // Slack names where the shared message lives: "Thread in" for a thread's root, "From a
    // thread in" for a reply, else "Posted in", with the channel's icon and an "(archived)"
    // mark.
    let flag = |key: &str| attachment.extra.get(key).and_then(Json::as_bool) == Some(true);
    let place = if flag("is_thread_root_unfurl") {
        "Thread in"
    } else if flag("is_reply_unfurl") {
        "From a thread in"
    } else {
        "Posted in"
    };
    let posted_in = attachment
        .channel_id
        .as_ref()
        .and_then(|channel| Some((channel, fixtures.conversation(channel)?)))
        .filter(|(_, conversation)| conversation.name.is_some())
        .map(|(channel, conversation)| {
            let icon = if conversation.is_archived {
                IconName::Archive
            } else if conversation.kind() == ConversationKind::PrivateChannel {
                IconName::Lock
            } else {
                IconName::Hash
            };
            let name = conversation.name.clone().unwrap_or_default();
            // Like Slack, the channel the shared message lives in opens it.
            let channel = channel.clone();
            let links = kcx.links.clone();
            h_flex()
                .id(SharedString::from(format!(
                    "bk-{}-att-{n}-posted-in",
                    kcx.ts.as_str()
                )))
                .debug_selector(|| format!("bk-{}-att-{n}-posted-in", kcx.ts.as_str()))
                .gap_1()
                .items_center()
                .text_size(px(13.))
                .text_color(muted)
                .cursor_pointer()
                .hover(|el| el.underline())
                .on_click(move |_, window, cx| {
                    cx.stop_propagation();
                    messages::route_link(
                        links.as_ref(),
                        LinkTarget::Channel(channel.clone()),
                        window,
                        cx,
                    )
                })
                .child(place)
                .child(Icon::new(icon).text_color(muted).size(px(12.)))
                .child(if conversation.is_archived {
                    format!("{name} (archived)")
                } else {
                    name
                })
        });
    let block_ts = Ts::new(format!("{}-att{n}", kcx.ts.as_str()));
    let mut nested = kcx.nested(fixtures, kcx.kit, &block_ts);
    // A shared message's buttons belong to the original message, not this one.
    nested.on_action = None;
    let body: Vec<AnyElement> = if attachment.blocks.is_empty() {
        attachment
            .text
            .as_deref()
            .map(|text| messages::mrkdwn(text, &nested, false, cx))
            .map(IntoElement::into_any_element)
            .into_iter()
            .collect()
    } else {
        attachment
            .blocks
            .iter()
            .enumerate()
            .flat_map(|(ix, block)| messages::render_block(block, ix, &nested, false, cx))
            .collect()
    };
    v_flex()
        .debug_selector(move || format!("bk-msg-unfurl-{n}"))
        .max_w(px(640.))
        .min_w_0()
        .p_3()
        .gap_2()
        .rounded_lg()
        .border_1()
        .border_color(theme.border)
        // Slack's header: the avatar (badged for another organization's member) beside two
        // 18px lines, name and day over where the message lives, together its height.
        .child(
            h_flex()
                .gap_2()
                .items_start()
                .children(avatar.map(|avatar| {
                    // Slack's card badge is smaller than a message's: ~12px on the 36px
                    // avatar, the size the helper gives a 28px one.
                    avatars::with_external_badge(
                        fixtures,
                        author.as_ref(),
                        avatar,
                        28.,
                        theme.background,
                    )
                }))
                .child(
                    v_flex()
                        .min_w_0()
                        .line_height(px(18.))
                        .child(
                            h_flex()
                                .gap_2()
                                .items_baseline()
                                .child(div().font_weight(FontWeight::BOLD).child(name))
                                .children(
                                    day.map(|day| div().text_xs().text_color(muted).child(day)),
                                ),
                        )
                        .children(posted_in),
                ),
        )
        .children(body)
}

struct MediaPreview<'a> {
    url: &'a str,
    alt: &'a str,
    size: (f32, f32),
    selector_suffix: &'a str,
}

/// Renders an attachment preview image or thumbnail with a centered clickable play-button overlay
/// when the attachment carries `video_html` / `video_html_width`.
fn attachment_media_preview(
    attachment: &Attachment,
    media: MediaPreview<'_>,
    n: usize,
    kcx: &KitCx,
    cx: &App,
) -> Div {
    let (width, height) = media.size;
    let suffix = media.selector_suffix;
    let mut inner = div()
        .self_start()
        .relative()
        .debug_selector(|| format!("bk-{}-att-{n}-{suffix}", kcx.ts.as_str()))
        .child(picture(Some(media.url), media.alt, width, height, kcx, cx));
    if is_video_attachment(attachment) {
        let target = attachment_open_url(attachment);
        let links = kcx.links.clone();
        let (circle, icon) = if width >= 160. {
            (44., 18.)
        } else {
            (32., 14.)
        };
        inner = inner.child(
            div()
                .id(SharedString::from(format!(
                    "bk-{}-att-{n}-play",
                    kcx.ts.as_str()
                )))
                .debug_selector(|| format!("bk-{}-att-{n}-play", kcx.ts.as_str()))
                .absolute()
                .inset_0()
                .flex()
                .items_center()
                .justify_center()
                .child(
                    div()
                        .size(px(circle))
                        .rounded_full()
                        .bg(crate::theme::media_overlay_scrim())
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(
                            Icon::new(IconName::Play)
                                .size(px(icon))
                                .text_color(crate::theme::media_overlay_foreground()),
                        ),
                )
                .when_some(target, |el, url| {
                    el.cursor_pointer().on_click(move |_, window, cx| {
                        cx.stop_propagation();
                        messages::route_link(
                            links.as_ref(),
                            LinkTarget::Url(url.clone().into()),
                            window,
                            cx,
                        );
                    })
                }),
        );
    }
    inner
}

/// Top-right dismiss `×` button for link/video unfurl cards; stores the dismissal key in
/// [`BlockKitState::dismissed_unfurls`].
fn unfurl_dismiss_button(n: usize, kcx: &KitCx, cx: &App) -> Option<impl IntoElement> {
    let kit = kcx.kit.cloned()?;
    let theme = cx.theme();
    let (muted, hover, fg) = (theme.muted_foreground, theme.accent, theme.foreground);
    let key = format!("{}-unfurl-{n}", kcx.ts.as_str());
    Some(
        div()
            .id(SharedString::from(format!("bk-{key}-dismiss")))
            .debug_selector(|| format!("bk-{key}-dismiss"))
            .absolute()
            .top_1p5()
            .right_1p5()
            .size(px(20.))
            .rounded_sm()
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .text_color(muted)
            .hover(move |b| b.bg(hover).text_color(fg))
            .child(Icon::new(IconName::X).size(px(12.)))
            .on_click(move |_, _, cx| {
                cx.stop_propagation();
                kit.update(cx, |state, cx| {
                    state.dismissed_unfurls.insert(key.clone());
                    cx.notify();
                });
            }),
    )
}

/// Slack's card for a plain link preview (a page's title, description, site and image): a
/// bordered box with the text on the left and the image as a thumbnail on the right.
fn link_unfurl(attachment: &Attachment, n: usize, kcx: &KitCx, cx: &App) -> Div {
    let theme = cx.theme();
    let (border, muted) = (theme.border, theme.muted_foreground);
    let title = attachment.title.as_deref().map(|title| {
        let title = plain_label(title, cx);
        let url = attachment
            .title_link
            .clone()
            .or_else(|| attachment.from_url.clone());
        match url {
            Some(url) => routed_link(
                format!("bk-{}-att-{n}-link", kcx.ts.as_str()),
                title,
                url,
                kcx,
                FontWeight::BOLD,
                cx,
            ),
            None => div()
                .id(SharedString::from(format!(
                    "bk-{}-att-{n}-link",
                    kcx.ts.as_str()
                )))
                .font_weight(FontWeight::BOLD)
                .child(title),
        }
    });
    let description = attachment
        .text
        .as_deref()
        .map(|text| messages::mrkdwn(text, kcx, true, cx));
    let site = attachment.service_name.as_deref().map(|name| {
        h_flex()
            .gap_1()
            .items_center()
            .text_xs()
            .text_color(muted)
            .when_some(
                attachment
                    .service_icon
                    .as_deref()
                    .and_then(valid_http_image_url),
                |row, icon| {
                    row.child(
                        img(SharedString::from(icon.to_owned()))
                            .flex_none()
                            .size(px(14.))
                            .rounded_sm(),
                    )
                },
            )
            .child(plain_label(name, cx))
    });
    let open_url = attachment_open_url(attachment);
    let call_provider = open_url
        .as_deref()
        .and_then(slackless_core::domain::calling::call_provider_for_url);
    let call_action = call_provider.and_then(|provider| {
        let href = open_url.clone()?;
        let target = LinkTarget::Url(href.into());
        let links = kcx.links.clone();
        Some(
            h_flex().items_center().gap_2().pt_1().child(
                Button::new(SharedString::from(format!(
                    "bk-{}-att-{n}-call-join",
                    kcx.ts.as_str()
                )))
                .debug_selector(|| format!("bk-{}-att-{n}-call-join", kcx.ts.as_str()))
                .primary()
                .with_size(Size::XSmall)
                .icon(IconName::Video)
                .label(format!("Join {provider} call"))
                .on_click(move |_, window, cx| {
                    cx.stop_propagation();
                    messages::route_link(links.as_ref(), target.clone(), window, cx)
                }),
            ),
        )
    });
    let thumb = attachment
        .image_url
        .as_deref()
        .and_then(valid_http_image_url)
        .or_else(|| {
            attachment
                .thumb_url
                .as_deref()
                .and_then(valid_http_image_url)
        })
        .map(|url| {
            let inner = attachment_media_preview(
                attachment,
                MediaPreview {
                    url,
                    alt: "",
                    size: (88., 88.),
                    selector_suffix: "thumb",
                },
                n,
                kcx,
                cx,
            );
            div()
                .flex_none()
                .p_2()
                .border_l_1()
                .border_color(border)
                .child(inner)
        });
    let dismiss = unfurl_dismiss_button(n, kcx, cx);
    h_flex()
        .debug_selector(move || format!("bk-link-unfurl-{n}"))
        .relative()
        .max_w(px(640.))
        .min_w_0()
        .items_stretch()
        .rounded_lg()
        .border_1()
        .border_color(border)
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .p_3()
                .pr_7()
                .gap_1()
                .children(title)
                .children(description)
                .children(call_action)
                .children(site),
        )
        .children(thumb)
        .children(dismiss)
}

fn attachment_card(attachment: &Attachment, n: usize, kcx: &KitCx, cx: &App) -> Div {
    if attachment.is_msg_unfurl {
        return message_unfurl(attachment, n, kcx, cx);
    }
    // A page preview (no app behind it, no colour bar): Slack's link card.
    if is_page_preview_attachment(attachment) {
        return link_unfurl(attachment, n, kcx, cx);
    }
    let theme = cx.theme();
    let muted = theme.muted_foreground;
    let fixtures = kcx.fixtures;
    let pretext = attachment
        .pretext
        .as_deref()
        .map(|pretext| messages::mrkdwn(pretext, kcx, false, cx));
    let mut body = v_flex().flex_1().min_w_0().gap_1();
    let mut has_body = false;
    if let Some(author) = &attachment.author_name {
        has_body = true;
        let author_text = plain_label(author, cx);
        let label = match &attachment.author_link {
            Some(url) => routed_link(
                format!("bk-{}-att-{n}-author", kcx.ts.as_str()),
                author_text,
                url.clone(),
                kcx,
                FontWeight::SEMIBOLD,
                cx,
            )
            .text_xs()
            .into_any_element(),
            None => div()
                .text_xs()
                .font_weight(FontWeight::SEMIBOLD)
                .child(author_text)
                .into_any_element(),
        };
        body = body.child(
            h_flex()
                .items_center()
                .gap_1p5()
                .when_some(
                    attachment
                        .author_icon
                        .as_deref()
                        .and_then(valid_http_image_url),
                    |row, icon| {
                        row.child(
                            img(SharedString::from(icon.to_owned()))
                                .flex_none()
                                .size(px(16.))
                                .rounded_sm(),
                        )
                    },
                )
                .child(label),
        );
    }
    if let Some(title) = &attachment.title {
        has_body = true;
        let title_text = plain_label(title, cx);
        body = body.child(match &attachment.title_link {
            Some(url) => routed_link(
                format!("bk-{}-att-{n}-title", kcx.ts.as_str()),
                title_text,
                url.clone(),
                kcx,
                FontWeight::SEMIBOLD,
                cx,
            )
            .into_any_element(),
            None => div()
                .font_weight(FontWeight::SEMIBOLD)
                .child(title_text)
                .into_any_element(),
        });
    }
    // Slack shows an attachment's blocks instead of its text when it has both.
    if let Some(text) = attachment
        .text
        .as_ref()
        .filter(|_| attachment.blocks.is_empty())
    {
        has_body = true;
        // Slack collapses text of 700+ characters or 5+ line breaks behind "Show more";
        // static cards (no kit state to expand into) show it whole.
        let key = format!("{}-att-{n}", kcx.ts.as_str());
        let long = text.chars().count() >= 700 || text.matches('\n').count() >= 5;
        let expanded = kcx
            .kit
            .is_none_or(|kit| kit.read(cx).expanded.contains(&key));
        let head;
        let shown = if long && !expanded {
            head = collapsed(text);
            &head
        } else {
            text
        };
        body = body.child(messages::mrkdwn(shown, kcx, false, cx));
        if let Some(kit) = kcx.kit.filter(|_| long).cloned() {
            body = body.child(
                div()
                    .id(SharedString::from(format!("bk-{key}-more")))
                    .text_color(cx.theme().link)
                    .cursor_pointer()
                    .child(if expanded { "Show less" } else { "Show more" })
                    .on_click(move |_, _, cx| {
                        cx.stop_propagation();
                        kit.update(cx, |state, cx| {
                            if !state.expanded.remove(&key) {
                                state.expanded.insert(key.clone());
                            }
                            cx.notify();
                        });
                    }),
            );
        }
    }
    // Short fields pair up in two columns; long fields take a full row.
    if !attachment.fields.is_empty() {
        has_body = true;
    }
    let mut fields = attachment.fields.iter().peekable();
    while let Some(field) = fields.next() {
        let cell = |field: &slackless_core::types::message::AttachmentField| {
            v_flex()
                .flex_1()
                .min_w_0()
                .when_some(field.title.as_deref(), |cell, title| {
                    cell.child(
                        div()
                            .font_weight(FontWeight::BOLD)
                            .child(plain_label(title, cx)),
                    )
                })
                .when_some(field.value.as_deref(), |cell, value| {
                    cell.child(messages::mrkdwn(value, kcx, false, cx))
                })
        };
        let mut row = h_flex().items_start().gap_4().child(cell(field));
        if field.short
            && let Some(next) = fields.next_if(|next| next.short)
        {
            row = row.child(cell(next));
        }
        body = body.child(row);
    }
    if !attachment.blocks.is_empty() {
        has_body = true;
        let block_ts = Ts::new(format!("{}-att{n}", kcx.ts.as_str()));
        let mut nested = kcx.nested(fixtures, kcx.kit, &block_ts);
        nested.attachment = attachment.id;
        for (ix, nested_block) in attachment.blocks.iter().enumerate() {
            body = body.children(messages::render_block(nested_block, ix, &nested, false, cx));
        }
    }
    if let Some(actions_row) = render_attachment_actions(attachment, n, kcx, cx) {
        has_body = true;
        body = body.child(actions_row);
    }
    let valid_image_url = attachment
        .image_url
        .as_deref()
        .and_then(valid_http_image_url);
    let valid_thumb_url = attachment
        .thumb_url
        .as_deref()
        .and_then(valid_http_image_url);
    if let Some(url) = valid_image_url {
        has_body = true;
        let img_w = attachment
            .extra
            .get("image_width")
            .and_then(serde_json::Value::as_i64);
        let img_h = attachment
            .extra
            .get("image_height")
            .and_then(serde_json::Value::as_i64);
        let (w, h) = if img_w.is_some() && img_h.is_some() {
            crate::files::fit(img_w, img_h)
        } else {
            (360., 200.)
        };
        body = body.child(attachment_media_preview(
            attachment,
            MediaPreview {
                url,
                alt: "attachment image",
                size: (w, h),
                selector_suffix: "image",
            },
            n,
            kcx,
            cx,
        ));
    }
    let thumb = if valid_image_url.is_none() {
        valid_thumb_url.map(|url| {
            div()
                .flex_none()
                .self_start()
                .child(attachment_media_preview(
                    attachment,
                    MediaPreview {
                        url,
                        alt: "",
                        size: (88., 88.),
                        selector_suffix: "thumb",
                    },
                    n,
                    kcx,
                    cx,
                ))
        })
    } else {
        None
    };
    // Legacy attachment fallback text (`F-COLLAB-655`) when rich fields are all absent.
    let empty_rich = attachment.title.is_none()
        && attachment.text.is_none()
        && attachment.pretext.is_none()
        && attachment.fields.is_empty()
        && attachment.blocks.is_empty()
        && attachment.actions.is_empty()
        && valid_image_url.is_none()
        && valid_thumb_url.is_none();
    if empty_rich
        && let Some(fallback) = attachment
            .fallback
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    {
        has_body = true;
        body = body.child(messages::mrkdwn(fallback, kcx, false, cx));
    }
    // Slack's footer line: the footer icon, then "<footer> | Yesterday at 9:25 AM" (or 24h),
    // its links shown as their labels.
    if let Some(footer) = attachment_footer_text(attachment, cx) {
        has_body = true;
        body = body.child(
            h_flex()
                .gap_1()
                .items_center()
                .text_xs()
                .text_color(muted)
                .when_some(
                    attachment
                        .footer_icon
                        .as_deref()
                        .and_then(valid_http_image_url),
                    |row, icon| {
                        row.child(
                            img(SharedString::from(icon.to_owned()))
                                .flex_none()
                                .size(px(16.))
                                .rounded_sm(),
                        )
                    },
                )
                .child(footer),
        );
    }

    // Pure block attachments without a color (such as picker GIFs) render flush-left with no
    // vertical color bar, matching official Slack.
    let has_bar = attachment.color.is_some()
        || attachment.blocks.is_empty()
        || attachment.author_name.is_some()
        || attachment.title.is_some()
        || attachment.text.is_some()
        || !attachment.fields.is_empty()
        || !attachment.actions.is_empty()
        || valid_image_url.is_some()
        || valid_thumb_url.is_some()
        || attachment.footer.is_some();

    let is_link_unfurl = is_link_unfurl_attachment(attachment);
    let dismiss = is_link_unfurl
        .then(|| unfurl_dismiss_button(n, kcx, cx))
        .flatten();
    let has_dismiss = dismiss.is_some();
    let constrain_width = is_link_unfurl || thumb.is_some();

    let content = if has_bar {
        h_flex()
            .items_stretch()
            .gap_3()
            .min_w_0()
            .when(has_dismiss, |el| el.relative().pr_7())
            .child(
                div()
                    .flex_none()
                    .w(px(4.))
                    .rounded_full()
                    .bg(bar_color(attachment.color.as_deref(), cx)),
            )
            .when(has_body, |el| el.child(body))
            .children(thumb)
            .children(dismiss)
            .into_any_element()
    } else if thumb.is_some() || has_dismiss {
        h_flex()
            .items_start()
            .gap_3()
            .min_w_0()
            .when(has_dismiss, |el| el.relative().pr_7())
            .when(has_body, |el| el.child(body))
            .children(thumb)
            .children(dismiss)
            .into_any_element()
    } else {
        body.into_any_element()
    };

    v_flex()
        .debug_selector(move || format!("bk-att-card-{n}"))
        .gap_1()
        .min_w_0()
        .when(constrain_width, |el| el.max_w(px(640.)))
        .children(pretext)
        .child(content)
}

/// Formatted attachment footer line (`<footer> | <day and time>`), honoring `clock_24h` and
/// `emoji_text_mode` preferences.
pub(super) fn attachment_footer_text(attachment: &Attachment, cx: &App) -> Option<String> {
    let stamp = attachment_secs(attachment);
    if attachment.footer.is_none() && stamp.is_none() {
        return None;
    }
    let clock_24h = crate::preferences::display_prefs(cx).clock_24h;
    Some(
        [
            attachment
                .footer
                .as_deref()
                .map(|f| plain_label(&link_labels(f), cx)),
            stamp.map(|secs| messages::day_and_time_with(&Ts::new(secs.to_string()), clock_24h)),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" | "),
    )
}

/// 1-based string attachment ID required by `chat.attachmentAction`.
pub(super) fn attachment_action_id(attachment: &Attachment, index: usize) -> String {
    attachment
        .id
        .map_or_else(|| (index + 1).to_string(), |id| id.to_string())
}

/// Convert a legacy `AttachmentConfirm` into the JSON shape consumed by [`elements::maybe_confirm`].
/// Defaults `ok_text` to `"Okay"` per Slack's legacy interactive message specification.
pub(super) fn legacy_confirm_json(
    action: &slackless_core::types::AttachmentAction,
) -> Option<Json> {
    let confirm = action.confirm.as_ref()?;
    let mut obj = serde_json::Map::new();
    if let Some(text) = &confirm.text {
        obj.insert("text".into(), Json::String(text.clone()));
    }
    if let Some(title) = &confirm.title {
        obj.insert("title".into(), Json::String(title.clone()));
    }
    obj.insert(
        "ok_text".into(),
        Json::String(
            confirm
                .ok_text
                .as_deref()
                .filter(|s| !s.is_empty())
                .unwrap_or("Okay")
                .to_owned(),
        ),
    );
    if let Some(dismiss_text) = &confirm.dismiss_text {
        obj.insert("dismiss_text".into(), Json::String(dismiss_text.clone()));
    }
    if action.style.as_deref() == Some("danger") {
        obj.insert("style".into(), Json::String("danger".into()));
    }
    Some(Json::Object(obj))
}

/// Build the single action object sent in `chat.attachmentAction`'s `payload.actions` for either a
/// button (`selected_value == None`) or a select pick (`selected_value == Some(val)`), matching
/// Slack's web-client key set and insertion order (`id`, `name`, `text`, `type`, `value`, `style`,
/// optional `url`/`confirm`, plus `data_source`/`min_query_length`/`selected_options` for selects).
pub(super) fn build_legacy_action_payload(
    action: &slackless_core::types::AttachmentAction,
    selected_value: Option<&str>,
) -> Json {
    let mut obj = serde_json::Map::new();
    obj.insert(
        "id".into(),
        Json::String(action.id.clone().unwrap_or_default()),
    );
    obj.insert("name".into(), Json::String(action.name.clone()));
    obj.insert("text".into(), Json::String(action.text.clone()));
    let kind = if selected_value.is_some() {
        "select"
    } else if action.kind.is_empty() {
        "button"
    } else {
        action.kind.as_str()
    };
    obj.insert("type".into(), Json::String(kind.to_owned()));
    obj.insert(
        "value".into(),
        Json::String(action.value.clone().unwrap_or_default()),
    );
    obj.insert(
        "style".into(),
        Json::String(action.style.clone().unwrap_or_default()),
    );
    if let Some(url) = &action.url {
        obj.insert("url".into(), Json::String(url.clone()));
    }
    if let Some(confirm) = &action.confirm
        && let Ok(val) = serde_json::to_value(confirm)
    {
        obj.insert("confirm".into(), val);
    }
    if let Some(val) = selected_value {
        obj.insert(
            "data_source".into(),
            Json::String(
                action
                    .data_source
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .unwrap_or("static")
                    .to_owned(),
            ),
        );
        if let Some(min_q) = action.min_query_length {
            obj.insert("min_query_length".into(), Json::from(min_q));
        }
        obj.insert(
            "selected_options".into(),
            serde_json::json!([{ "value": val }]),
        );
    }
    Json::Object(obj)
}

/// One optional heading + its `(label, value)` choices in a legacy select dropdown.
pub(super) type LegacySelectGroup = (Option<String>, Vec<(String, String)>);

/// Resolve selectable options for a legacy attachment `select` menu (`static`, `users`, `channels`,
/// or `conversations`), preserving `option_groups` headings when present. Called lazily when the
/// dropdown opens so per-frame renders never clone workspace user/channel directories.
pub(super) fn legacy_select_option_groups(
    action: &slackless_core::types::AttachmentAction,
    fixtures: &Fixtures,
) -> Vec<LegacySelectGroup> {
    match action.data_source.as_deref() {
        Some("users") => {
            let opts: Vec<(String, String)> = fixtures
                .people()
                .filter(|u| !u.deleted)
                .map(|u| (u.display_name().to_owned(), u.id.to_string()))
                .collect();
            if opts.is_empty() {
                Vec::new()
            } else {
                vec![(None, opts)]
            }
        }
        Some("channels") => {
            let opts = elements::filtered_conversations(&Json::Null, "channels_select", fixtures);
            if opts.is_empty() {
                Vec::new()
            } else {
                vec![(None, opts)]
            }
        }
        Some("conversations") => {
            let opts: Vec<(String, String)> = fixtures
                .channels
                .iter()
                .chain(fixtures.dms.iter())
                .map(|ch| (fixtures.conversation_label(ch), ch.id.to_string()))
                .collect();
            if opts.is_empty() {
                Vec::new()
            } else {
                vec![(None, opts)]
            }
        }
        _ => {
            let mut groups = Vec::new();
            if !action.options.is_empty() {
                groups.push((
                    None,
                    action
                        .options
                        .iter()
                        .map(|o| (emoji::replace_shortcodes(&o.text), o.value.clone()))
                        .collect(),
                ));
            }
            for grp in &action.option_groups {
                if !grp.options.is_empty() {
                    groups.push((
                        (!grp.text.is_empty()).then(|| emoji::replace_shortcodes(&grp.text)),
                        grp.options
                            .iter()
                            .map(|o| (emoji::replace_shortcodes(&o.text), o.value.clone()))
                            .collect(),
                    ));
                }
            }
            groups
        }
    }
}

/// Resolve the displayed label for a legacy select menu in O(1) directly from the server's
/// `selected_options` (or the menu's placeholder), avoiding stale local state after
/// `message_changed` and avoiding rebuilding full user/channel lists on every frame.
pub(super) fn legacy_select_label(
    action: &slackless_core::types::AttachmentAction,
    fixtures: &Fixtures,
) -> String {
    if let Some(sel) = action.selected_options.first() {
        if !sel.text.is_empty() {
            return emoji::replace_shortcodes(&sel.text);
        }
        match action.data_source.as_deref() {
            Some("users") => {
                if let Some(u) = fixtures.user(&UserId::from(sel.value.as_str())) {
                    return u.display_name().to_owned();
                }
            }
            Some("channels" | "conversations") => {
                if let Some(ch) = fixtures.conversation(&ChannelId::from(sel.value.as_str())) {
                    return fixtures.conversation_label(ch);
                }
            }
            _ => {
                if let Some(opt) = action
                    .options
                    .iter()
                    .chain(action.option_groups.iter().flat_map(|g| g.options.iter()))
                    .find(|o| o.value == sel.value && !o.text.is_empty())
                {
                    return emoji::replace_shortcodes(&opt.text);
                }
            }
        }
        if !sel.value.is_empty() {
            return sel.value.clone();
        }
    }
    emoji::replace_shortcodes(if action.text.is_empty() {
        "Select an option"
    } else {
        action.text.as_str()
    })
}

/// Render legacy interactive attachment buttons and select menus (`attachments[].actions`,
/// `F-COLLAB-654`), matching official Slack's action row beneath attachment fields.
fn render_attachment_actions(
    attachment: &Attachment,
    att_index: usize,
    kcx: &KitCx,
    cx: &App,
) -> Option<Div> {
    if attachment.actions.is_empty() {
        return None;
    }
    let att_id = attachment_action_id(attachment, att_index);
    let callback_id = attachment.callback_id.clone().unwrap_or_default();
    let controls: Vec<AnyElement> = attachment
        .actions
        .iter()
        .enumerate()
        .filter_map(|(act_ix, action)| {
            let key = format!("{}-att-{att_index}-act-{act_ix}", kcx.ts.as_str());
            match action.kind.as_str() {
                "select" => Some(render_legacy_select(
                    action,
                    key,
                    att_id.clone(),
                    callback_id.clone(),
                    kcx,
                    cx,
                )),
                "button" | "" => Some(render_legacy_button(
                    action,
                    key,
                    att_id.clone(),
                    callback_id.clone(),
                    kcx,
                    cx,
                )),
                _ => None,
            }
        })
        .collect();
    if controls.is_empty() {
        return None;
    }
    Some(
        h_flex()
            .flex_wrap()
            .items_center()
            .gap_2()
            .pt_1()
            .children(controls),
    )
}

fn render_legacy_button(
    action: &slackless_core::types::AttachmentAction,
    key: String,
    attachment_id: String,
    callback_id: String,
    kcx: &KitCx,
    cx: &App,
) -> AnyElement {
    use gpui_kit::component::Disableable as _;

    let label = plain_label(
        if action.text.is_empty() {
            "Button"
        } else {
            action.text.as_str()
        },
        cx,
    );
    let url = action
        .url
        .as_deref()
        .map(str::trim)
        .filter(|u| !u.is_empty())
        .map(str::to_owned);
    // In live mode on read-only preview surfaces (Pins / Search / Toast) with no action handler,
    // keep non-link buttons disabled so a click never fires a misleading fixture toast.
    let read_only_live = url.is_none() && !kcx.fixtures.sample && kcx.on_action.is_none();
    let action_owned = action.clone();
    let on_action = kcx.on_action.clone();
    let links = kcx.links.clone();

    let debug_id = format!("bk-att-btn-{key}");
    let button = Button::new(SharedString::from(debug_id.clone()))
        .with_size(Size::Small)
        .label(label)
        .disabled(read_only_live);
    let button = match action.style.as_deref() {
        Some("primary") => button.primary(),
        Some("danger") => button.danger(),
        _ => button.outline(),
    };
    button
        .debug_selector(|| debug_id.clone())
        .when_some(url.clone(), |btn, _| btn.icon(IconName::ExternalLink))
        .when(read_only_live, |btn| {
            btn.on_mouse_down(gpui_kit::gpui::MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            })
        })
        .on_click(move |_, window, cx| {
            cx.stop_propagation();
            let url = url.clone();
            let links = links.clone();
            let on_action = on_action.clone();
            let confirm = legacy_confirm_json(&action_owned);
            let payload = build_legacy_action_payload(&action_owned, None);
            let attachment_id = attachment_id.clone();
            let callback_id = callback_id.clone();
            elements::maybe_confirm(confirm.as_ref(), window, cx, move |window, cx| {
                if let Some(url) = &url {
                    messages::route_link(
                        links.as_ref(),
                        LinkTarget::Url(url.clone().into()),
                        window,
                        cx,
                    );
                } else if let Some(on_action) = &on_action {
                    on_action(
                        actions::MessageAction::AttachmentAction(actions::AttachmentActionClick {
                            action: payload.clone(),
                            attachment_id: attachment_id.clone(),
                            callback_id: callback_id.clone(),
                        }),
                        window,
                        cx,
                    );
                } else {
                    log_attachment_action(&payload, window, cx);
                }
            });
        })
        .into_any_element()
}

fn render_legacy_select(
    action: &slackless_core::types::AttachmentAction,
    key: String,
    attachment_id: String,
    callback_id: String,
    kcx: &KitCx,
    cx: &App,
) -> AnyElement {
    use gpui_kit::component::Disableable as _;

    let label = legacy_select_label(action, kcx.fixtures);
    let is_external = action.data_source.as_deref() == Some("external");
    let read_only_live = !kcx.fixtures.sample && kcx.on_action.is_none();
    let debug_id = format!("bk-att-sel-{key}");

    if read_only_live {
        return Button::new(SharedString::from(debug_id.clone()))
            .outline()
            .with_size(Size::Small)
            .label(label)
            .dropdown_caret(true)
            .disabled(true)
            .on_mouse_down(gpui_kit::gpui::MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            })
            .debug_selector(|| debug_id.clone())
            .into_any_element();
    }

    if is_external {
        return render_legacy_external_select(
            action,
            key,
            attachment_id,
            callback_id,
            label,
            kcx,
            cx,
        );
    }

    let selected_val = action.selected_options.first().map(|o| o.value.clone());
    let action_owned = action.clone();
    let fixtures = Arc::clone(kcx.fixtures);
    let on_action = kcx.on_action.clone();

    Button::new(SharedString::from(debug_id.clone()))
        .outline()
        .with_size(Size::Small)
        .label(label)
        .dropdown_caret(true)
        .debug_selector(|| debug_id.clone())
        .dropdown_menu(move |mut menu, _, _| {
            // Resolve option groups and confirmation JSON lazily only when the dropdown opens.
            let confirm = legacy_confirm_json(&action_owned);
            let groups = legacy_select_option_groups(&action_owned, &fixtures);
            for (heading, opts) in groups {
                if let Some(heading) = heading {
                    menu = menu.label(heading);
                }
                for (text, value) in opts {
                    let is_selected = selected_val.as_deref() == Some(value.as_str());
                    let value = value.clone();
                    let on_action = on_action.clone();
                    let confirm = confirm.clone();
                    let action_owned = action_owned.clone();
                    let attachment_id = attachment_id.clone();
                    let callback_id = callback_id.clone();
                    menu = menu.item(PopupMenuItem::new(text).checked(is_selected).on_click(
                        move |_, window, cx| {
                            cx.stop_propagation();
                            let value = value.clone();
                            let on_action = on_action.clone();
                            let action_owned = action_owned.clone();
                            let attachment_id = attachment_id.clone();
                            let callback_id = callback_id.clone();
                            elements::maybe_confirm(
                                confirm.as_ref(),
                                window,
                                cx,
                                move |window, cx| {
                                    let payload =
                                        build_legacy_action_payload(&action_owned, Some(&value));
                                    if let Some(on_action) = &on_action {
                                        on_action(
                                            actions::MessageAction::AttachmentAction(
                                                actions::AttachmentActionClick {
                                                    action: payload,
                                                    attachment_id: attachment_id.clone(),
                                                    callback_id: callback_id.clone(),
                                                },
                                            ),
                                            window,
                                            cx,
                                        );
                                    } else {
                                        log_attachment_action(&payload, window, cx);
                                    }
                                },
                            );
                        },
                    ));
                }
            }
            menu
        })
        .into_any_element()
}

fn render_legacy_external_select(
    action: &slackless_core::types::AttachmentAction,
    key: String,
    attachment_id: String,
    callback_id: String,
    label: String,
    kcx: &KitCx,
    cx: &App,
) -> AnyElement {
    use gpui_kit::component::Disableable as _;

    let debug_id = format!("bk-att-sel-{key}");
    let cached_opts: Vec<(String, String)> = kcx
        .kit
        .and_then(|kit| kit.read(cx).suggestions.get(&key).cloned())
        .unwrap_or_else(|| {
            legacy_select_option_groups(action, kcx.fixtures)
                .into_iter()
                .flat_map(|(_, opts)| opts)
                .collect()
        });
    let dropdown_disabled = cached_opts.is_empty();
    if kcx.on_suggest.is_none() && dropdown_disabled {
        return Button::new(SharedString::from(debug_id.clone()))
            .outline()
            .with_size(Size::Small)
            .label(label)
            .dropdown_caret(true)
            .disabled(true)
            .on_mouse_down(gpui_kit::gpui::MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            })
            .debug_selector(|| debug_id.clone())
            .into_any_element();
    }
    let selected_val = action.selected_options.first().map(|o| o.value.clone());
    let action_owned = action.clone();
    let on_action = kcx.on_action.clone();
    let att_id_for_dropdown = attachment_id.clone();
    let cb_id_for_dropdown = callback_id.clone();
    let dropdown = Button::new(SharedString::from(debug_id.clone()))
        .outline()
        .with_size(Size::Small)
        .label(label)
        .dropdown_caret(true)
        .disabled(dropdown_disabled)
        .when(dropdown_disabled, |b| {
            b.on_mouse_down(gpui_kit::gpui::MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            })
        })
        .debug_selector(|| debug_id.clone())
        .dropdown_menu(move |mut menu, _, _| {
            let confirm = legacy_confirm_json(&action_owned);
            for (text, value) in &cached_opts {
                let is_selected = selected_val.as_deref() == Some(value.as_str());
                let value = value.clone();
                let on_action = on_action.clone();
                let confirm = confirm.clone();
                let action_owned = action_owned.clone();
                let attachment_id = att_id_for_dropdown.clone();
                let callback_id = cb_id_for_dropdown.clone();
                menu = menu.item(
                    PopupMenuItem::new(text.clone())
                        .checked(is_selected)
                        .on_click(move |_, window, cx| {
                            cx.stop_propagation();
                            let value = value.clone();
                            let on_action = on_action.clone();
                            let action_owned = action_owned.clone();
                            let attachment_id = attachment_id.clone();
                            let callback_id = callback_id.clone();
                            elements::maybe_confirm(
                                confirm.as_ref(),
                                window,
                                cx,
                                move |window, cx| {
                                    let payload =
                                        build_legacy_action_payload(&action_owned, Some(&value));
                                    if let Some(on_action) = &on_action {
                                        on_action(
                                            actions::MessageAction::AttachmentAction(
                                                actions::AttachmentActionClick {
                                                    action: payload,
                                                    attachment_id: attachment_id.clone(),
                                                    callback_id: callback_id.clone(),
                                                },
                                            ),
                                            window,
                                            cx,
                                        );
                                    } else {
                                        log_attachment_action(&payload, window, cx);
                                    }
                                },
                            );
                        }),
                );
            }
            menu
        });

    let Some(on_suggest) = kcx.on_suggest.clone() else {
        return dropdown.into_any_element();
    };

    let min_query_length = usize::try_from(action.min_query_length.unwrap_or(0)).unwrap_or(0);
    let query_input = kcx
        .kit
        .and_then(|kit| kit.read(cx).suggestion_queries.get(&key).cloned());
    let (is_loading, last_query) = kcx
        .kit
        .map(|kit| {
            let st = kit.read(cx);
            (
                st.suggestions_loading.contains(&key),
                st.suggestion_last_query.get(&key).cloned(),
            )
        })
        .unwrap_or((false, None));
    let current_query = query_input
        .as_ref()
        .map(|q| q.read(cx).value().trim().to_owned())
        .unwrap_or_default();
    let same_query_in_flight = is_loading
        && last_query
            .as_deref()
            .is_none_or(|prev| prev == current_query);
    let fetch_label = if same_query_in_flight {
        "Loading\u{2026}"
    } else if query_input.is_some() {
        "Search"
    } else {
        "Load options"
    };

    let kit_for_fetch = kcx.kit.cloned();
    let query_for_btn = query_input.clone();
    let key_for_btn = key.clone();
    let action_name = action.name.clone();
    let att_id_for_suggest = attachment_id.clone();
    let cb_id_for_suggest = callback_id.clone();
    let fetch_btn = Button::new(SharedString::from(format!("bk-att-ext-load-{key}")))
        .debug_selector(|| format!("bk-att-ext-load-{key}"))
        .outline()
        .with_size(Size::Small)
        .icon(IconName::Search)
        .label(fetch_label)
        .disabled(same_query_in_flight)
        .when(same_query_in_flight, |b| {
            b.on_mouse_down(gpui_kit::gpui::MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            })
        })
        .on_click(move |_, window, cx| {
            cx.stop_propagation();
            let value = query_for_btn
                .as_ref()
                .map(|q| q.read(cx).value().trim().to_owned())
                .unwrap_or_default();
            if min_query_length > 0 && value.chars().count() < min_query_length {
                actions::notify(
                    "Query too short",
                    format!("Type at least {min_query_length} characters to search options."),
                    window,
                    cx,
                );
                return;
            }
            let request_key = if let Some(kit) = &kit_for_fetch {
                let Some(seq_key) = kit.update(cx, |state, cx| {
                    let req = state.begin_suggestion_request(&key_for_btn, &value);
                    if req.is_some() {
                        cx.notify();
                    }
                    req
                }) else {
                    return;
                };
                seq_key
            } else {
                key_for_btn.clone()
            };
            on_suggest(
                SuggestRequest {
                    key: request_key,
                    action_id: action_name.clone(),
                    block_id: String::new(),
                    value,
                    attachment: None,
                    legacy_attachment: Some(LegacySuggestTarget {
                        attachment_id: att_id_for_suggest.clone(),
                        callback_id: cb_id_for_suggest.clone(),
                    }),
                },
                cx,
            );
        });

    if let Some(query) = query_input {
        h_flex()
            .items_center()
            .flex_wrap()
            .gap_1p5()
            .child(
                crate::ui::forms::single_line_input_box(&query, cx)
                    .id(SharedString::from(format!("bk-att-ext-query-{key}")))
                    .w(px(160.))
                    .on_mouse_down(gpui_kit::gpui::MouseButton::Left, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .on_click(|_, _, cx| cx.stop_propagation()),
            )
            .child(fetch_btn)
            .child(dropdown)
            .into_any_element()
    } else {
        h_flex()
            .items_center()
            .gap_1p5()
            .child(fetch_btn)
            .child(dropdown)
            .into_any_element()
    }
}

#[cfg(test)]
mod icon_url_tests {
    use super::*;
    use gpui_kit::gpui::{self, Context, Render, Resource, SharedUri};

    #[gpui::test]
    fn attachments_ignore_empty_and_non_http_icon_urls(cx: &mut gpui::TestAppContext) {
        struct AttachmentUrlHost {
            fixtures: Arc<Fixtures>,
            cache: Entity<crate::media::BoundedImageCache>,
            message: Message,
        }
        impl Render for AttachmentUrlHost {
            fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                let kcx = KitCx::new(&self.fixtures, None, &self.message.ts);
                div()
                    .size_full()
                    .image_cache(self.cache.clone())
                    .children(attachments(&self.message, &kcx, cx))
            }
        }

        let cache = cx.update(|cx| {
            gpui_kit::init(cx);
            crate::theme::init(cx);
            cx.set_http_client(Arc::new(crate::media::OfflineHttp));
            let cache = crate::media::BoundedImageCache::new(
                crate::media::DEFAULT_MEDIA_IMAGE_CACHE_BYTES,
                cx,
            );
            crate::media::set_default_image_cache(cache.clone(), cx);
            cache
        });

        let mut unfurl_extra = serde_json::Map::new();
        unfurl_extra.insert("author_id".into(), serde_json::json!("U_UNKNOWN_EXT"));

        let invalid_msg = Message {
            ts: Ts::from("1700000002.000100"),
            attachments: vec![
                // message_unfurl author_icon (unknown user falls back to user_chip)
                Attachment {
                    is_msg_unfurl: true,
                    author_name: Some("External User".into()),
                    author_icon: Some("javascript:alert(1)".into()),
                    text: Some("Shared message".into()),
                    extra: unfurl_extra.clone(),
                    ..Default::default()
                },
                // link_unfurl service_icon
                Attachment {
                    service_name: Some("Docs".into()),
                    service_icon: Some("/relative/favicon.ico".into()),
                    from_url: Some("https://docs.example/page".into()),
                    title: Some("Guide".into()),
                    ..Default::default()
                },
                // attachment_card author_icon + footer_icon
                Attachment {
                    color: Some("good".into()),
                    author_name: Some("Bot".into()),
                    author_icon: Some("data:image/png;base64,AAAA".into()),
                    text: Some("Deploy succeeded".into()),
                    footer: Some("CI".into()),
                    footer_icon: Some("   ".into()),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };

        let host_cache = cache.clone();
        let (view, vcx) = cx.add_window_view(move |_, _| AttachmentUrlHost {
            fixtures: Arc::new(crate::fixtures::load()),
            cache: host_cache,
            message: invalid_msg,
        });
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            assert_eq!(
                cache.read(cx).len(),
                0,
                "invalid attachment icon URLs must not submit image resources to cache"
            );
        });

        // Valid HTTP icon URLs across all 4 attachment sites still load into the cache.
        let valid_unfurl_author = "https://example.invalid/unfurl-author.png";
        let valid_service = "https://example.invalid/service-icon.png";
        let valid_card_author = "https://example.invalid/card-author.png";
        let valid_footer = "https://example.invalid/footer-icon.png";

        vcx.update(|window, cx| {
            view.update(cx, |host, cx| {
                host.message = Message {
                    ts: Ts::from("1700000002.000200"),
                    attachments: vec![
                        Attachment {
                            is_msg_unfurl: true,
                            author_name: Some("External User".into()),
                            author_icon: Some(valid_unfurl_author.into()),
                            text: Some("Shared message".into()),
                            extra: unfurl_extra,
                            ..Default::default()
                        },
                        Attachment {
                            service_name: Some("Docs".into()),
                            service_icon: Some(valid_service.into()),
                            from_url: Some("https://docs.example/page".into()),
                            title: Some("Guide".into()),
                            ..Default::default()
                        },
                        Attachment {
                            color: Some("good".into()),
                            author_name: Some("Bot".into()),
                            author_icon: Some(valid_card_author.into()),
                            text: Some("Deploy succeeded".into()),
                            footer: Some("CI".into()),
                            footer_icon: Some(valid_footer.into()),
                            ..Default::default()
                        },
                    ],
                    ..Default::default()
                };
                cx.notify();
            });
            let _ = window.draw(cx);
            let c = cache.read(cx);
            assert!(c.contains(&Resource::Uri(SharedUri::from(valid_unfurl_author))));
            assert!(c.contains(&Resource::Uri(SharedUri::from(valid_service))));
            assert!(c.contains(&Resource::Uri(SharedUri::from(valid_card_author))));
            assert!(c.contains(&Resource::Uri(SharedUri::from(valid_footer))));
            cache.update(cx, |c, cx| c.clear(Some(window), cx));
        });
    }

    #[test]
    fn pretext_webhook_and_non_positive_video_width_are_not_misclassified() {
        let mut webhook = Attachment {
            color: Some("danger".into()),
            from_url: Some("https://alerts.example/incidents/42".into()),
            service_name: Some("PagerBot".into()),
            pretext: Some("Production error rate exceeded threshold".into()),
            text: Some("HTTP 5xx spike in eu-north-1".into()),
            ..Default::default()
        };
        assert!(
            !is_link_unfurl_attachment(&webhook),
            "colored webhook alerts with pretext must not be treated as link unfurls"
        );
        webhook.pretext = None;
        assert!(is_link_unfurl_attachment(&webhook));

        for non_positive in [
            serde_json::json!(0),
            serde_json::json!(-1),
            serde_json::json!("480"),
            serde_json::Value::Null,
        ] {
            let mut att = Attachment::default();
            att.extra.insert("video_html_width".into(), non_positive);
            assert!(!is_video_attachment(&att));
        }

        let mut valid_video = Attachment::default();
        valid_video
            .extra
            .insert("video_html_width".into(), serde_json::json!(480));
        assert!(is_video_attachment(&valid_video));
    }
}
