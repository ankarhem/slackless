//! Message toasts, clipboard helpers, row status banners, and delete confirmation dialog.

use std::rc::Rc;
use std::sync::Arc;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::ButtonVariant;
use gpui_kit::component::notification::Notification;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{ActiveTheme as _, Icon, WindowExt as _, h_flex, v_flex};
use gpui_kit::gpui::prelude::FluentBuilder as _;
use gpui_kit::gpui::{
    AnyView, App, ClipboardItem, Div, FontWeight, InteractiveElement as _, ParentElement as _,
    SharedString, StatefulInteractiveElement as _, Styled as _, Window, div, px,
};
use serde_json::Value;
use slackless_core::types::{Block, ChannelId, Message, Team, Ts};

use super::{ActionHandler, MessageAction};
use crate::fixtures::Fixtures;

/// Slack's "Saved for later" marker above a saved message.
pub fn saved_banner(cx: &App) -> Div {
    let warning = cx.theme().warning;
    h_flex()
        .items_center()
        .gap_1()
        .pb_0p5()
        .text_xs()
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(warning)
        .child(
            Icon::new(IconName::Bookmark)
                .text_color(warning)
                .size(px(12.)),
        )
        .child("Saved for later")
}

/// Slack's "Only visible to you" marker above an ephemeral message, with an optional
/// "Dismiss" link that removes it from the transcript (`F-COLLAB-683`).
pub fn ephemeral_banner(key: &str, handler: Option<&ActionHandler>, cx: &App) -> Div {
    let theme = cx.theme();
    let (muted, link, tint) = (
        theme.muted_foreground,
        theme.link,
        theme.secondary.opacity(0.55),
    );
    h_flex()
        .items_center()
        .gap_1p5()
        .mb_1()
        .px_2()
        .py_0p5()
        .rounded_sm()
        .bg(tint)
        .text_xs()
        .text_color(muted)
        .child(Icon::new(IconName::Eye).text_color(muted).size(px(12.)))
        .child("Only visible to you")
        .when_some(handler.cloned(), |row, handler| {
            row.child("·").child(
                div()
                    .id(SharedString::from(format!("{key}-dismiss-eph")))
                    .cursor_pointer()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(link)
                    .hover(|el| el.underline())
                    .child("Dismiss")
                    .on_click(move |_, window, cx| {
                        handler(MessageAction::DismissEphemeral, window, cx)
                    }),
            )
        })
}

/// A toast for feedback on message actions.
pub fn notify(title: &str, message: impl Into<SharedString>, window: &mut Window, cx: &mut App) {
    window.push_notification(
        Notification::new()
            .title(title.to_owned())
            .message(message)
            .autohide(true),
        cx,
    );
}

/// Copy an arbitrary hyperlink URL to the clipboard with a confirmation toast.
pub fn copy_url(url: &str, window: &mut Window, cx: &mut App) {
    cx.write_to_clipboard(ClipboardItem::new_string(url.to_owned()));
    notify("Link copied", url.to_owned(), window, cx);
}

/// Build a compact hover tooltip showing the destination URL of a link in a message.
pub fn link_url_tooltip(url: SharedString, window: &mut Window, cx: &mut App) -> AnyView {
    Tooltip::element(move |_, cx| {
        let muted = cx.theme().muted_foreground;
        h_flex()
            .items_center()
            .gap_1p5()
            .max_w(px(480.))
            .text_xs()
            .child(
                Icon::new(IconName::Link2)
                    .flex_none()
                    .size(px(12.))
                    .text_color(muted),
            )
            .child(div().min_w_0().truncate().child(url.clone()))
    })
    .build(window, cx)
}

/// Copy the message's permalink (Slack's `archives/{channel}/p{ts}` shape) with a toast.
pub fn copy_link(
    fixtures: &Fixtures,
    channel: &ChannelId,
    ts: &Ts,
    window: &mut Window,
    cx: &mut App,
) {
    let link = permalink(fixtures, channel, ts);
    copy_url(&link, window, cx);
}

fn push_non_empty(out: &mut Vec<String>, text: String) {
    if !text.trim().is_empty() {
        out.push(text);
    }
}

fn extract_text_object(value: &Value, fixtures: &Fixtures) -> Option<String> {
    if let Some(s) = value.as_str() {
        let plain = crate::messages::plain_text(s, fixtures);
        return (!plain.trim().is_empty()).then_some(plain);
    }
    let obj = value.as_object()?;
    let raw = obj.get("text")?.as_str()?;
    let text = if obj.get("type").and_then(Value::as_str) == Some("plain_text") {
        raw.to_owned()
    } else {
        crate::messages::plain_text(raw, fixtures)
    };
    (!text.trim().is_empty()).then_some(text)
}

fn extract_block_text(block: &Block, fixtures: &Fixtures, out: &mut Vec<String>) {
    match block {
        Block::RichText(_) => {
            if let Some(doc) = crate::editor::from_rich_text(std::slice::from_ref(block), fixtures)
            {
                let plain = crate::messages::plain_text(&doc.to_mrkdwn(), fixtures);
                push_non_empty(out, plain);
            }
        }
        Block::Unknown { r#type, raw } => match r#type.as_str() {
            "header" | "markdown" => {
                if let Some(text) = raw
                    .get("text")
                    .and_then(|v| extract_text_object(v, fixtures))
                {
                    out.push(text);
                }
            }
            "section" => {
                if let Some(text) = raw
                    .get("text")
                    .and_then(|v| extract_text_object(v, fixtures))
                {
                    out.push(text);
                }
                if let Some(fields) = raw.get("fields").and_then(Value::as_array) {
                    for field in fields {
                        if let Some(text) = extract_text_object(field, fixtures) {
                            out.push(text);
                        }
                    }
                }
            }
            "context" => {
                if let Some(elements) = raw.get("elements").and_then(Value::as_array) {
                    let parts: Vec<String> = elements
                        .iter()
                        .filter_map(|el| extract_text_object(el, fixtures))
                        .collect();
                    if !parts.is_empty() {
                        out.push(parts.join(" "));
                    }
                }
            }
            "image" | "video" => {
                if let Some(title) = raw
                    .get("title")
                    .and_then(|v| extract_text_object(v, fixtures))
                {
                    out.push(title);
                } else if let Some(alt) = raw
                    .get("alt_text")
                    .and_then(|v| extract_text_object(v, fixtures))
                {
                    out.push(alt);
                }
            }
            _ => {
                for key in ["title", "text", "description"] {
                    if let Some(val) = raw.get(key).and_then(|v| extract_text_object(v, fixtures)) {
                        out.push(val);
                    }
                }
            }
        },
    }
}

/// Extract readable plain text from `message` for "Copy message", falling back to Block Kit
/// blocks and legacy attachments when `message.text` is empty.
fn message_copy_text(fixtures: &Fixtures, message: &Message) -> String {
    let primary = crate::messages::plain_text(&message.text, fixtures);
    if !primary.trim().is_empty() {
        return primary;
    }

    let mut parts = Vec::new();
    for block in &message.blocks {
        extract_block_text(block, fixtures, &mut parts);
    }
    for att in &message.attachments {
        let start = parts.len();
        for field in [
            att.pretext.as_deref(),
            att.title.as_deref(),
            att.text.as_deref(),
        ]
        .into_iter()
        .flatten()
        {
            push_non_empty(&mut parts, crate::messages::plain_text(field, fixtures));
        }
        for af in &att.fields {
            let title = af
                .title
                .as_deref()
                .map(|t| crate::messages::plain_text(t, fixtures))
                .filter(|t| !t.trim().is_empty());
            let value = af
                .value
                .as_deref()
                .map(|v| crate::messages::plain_text(v, fixtures))
                .filter(|v| !v.trim().is_empty());
            match (title, value) {
                (Some(t), Some(v)) => parts.push(format!("{t}: {v}")),
                (Some(t), None) => parts.push(t),
                (None, Some(v)) => parts.push(v),
                (None, None) => {}
            }
        }
        for block in &att.blocks {
            extract_block_text(block, fixtures, &mut parts);
        }
        if parts.len() == start
            && let Some(fallback) = att.fallback.as_deref()
        {
            push_non_empty(&mut parts, crate::messages::plain_text(fallback, fixtures));
        }
    }
    parts.join("\n")
}

/// Copy `message`'s plain text to the clipboard with a consistent confirmation toast.
pub fn copy_message_text(
    fixtures: &Fixtures,
    message: &Message,
    window: &mut Window,
    cx: &mut App,
) {
    let text = message_copy_text(fixtures, message);
    cx.write_to_clipboard(ClipboardItem::new_string(text));
    notify("Copied", "Message text copied.", window, cx);
}

/// Toast after toggling a message's pin state.
pub fn notify_pin_toggled(
    pinned: bool,
    detail: impl Into<SharedString>,
    window: &mut Window,
    cx: &mut App,
) {
    notify(
        if pinned {
            "Pinned to conversation"
        } else {
            "Unpinned from conversation"
        },
        detail,
        window,
        cx,
    );
}

/// Toast after toggling a message's saved-for-later state.
pub fn notify_saved_toggled(
    saved: bool,
    detail: impl Into<SharedString>,
    window: &mut Window,
    cx: &mut App,
) {
    notify(
        if saved {
            "Saved for later"
        } else {
            "Removed from Later"
        },
        detail,
        window,
        cx,
    );
}

fn team_domain(team: Option<&Team>) -> &str {
    team.map(|t| t.domain.as_str())
        .filter(|d| !d.is_empty())
        .unwrap_or("app")
}

/// Slack's permalink to the message `ts` in `channel`.
pub fn permalink(fixtures: &Fixtures, channel: &ChannelId, ts: &Ts) -> String {
    let domain = team_domain(fixtures.own_team());
    format!(
        "https://{domain}.slack.com/archives/{channel}/p{}",
        ts.as_str().replace('.', "")
    )
}

/// Slack's permalink to `ts` in `channel`, appending `?thread_ts={thread_ts}&cid={channel}` when
/// `ts != thread_ts` so thread replies open inside their thread (matching `parse_permalink`).
pub fn thread_permalink(team: &Team, channel: &ChannelId, thread_ts: &Ts, ts: &Ts) -> String {
    let domain = team_domain(Some(team));
    let base = format!(
        "https://{domain}.slack.com/archives/{channel}/p{}",
        ts.as_str().replace('.', "")
    );
    if ts == thread_ts {
        base
    } else {
        format!("{base}?thread_ts={thread_ts}&cid={channel}")
    }
}

/// Slack's "Delete message" confirmation, previewing `message`; `delete` runs only when the
/// user picks Delete.
pub fn confirm_delete(
    message: Message,
    fixtures: Arc<Fixtures>,
    window: &mut Window,
    cx: &mut App,
    delete: impl Fn(&mut App) + 'static,
) {
    let delete = Rc::new(delete);
    window.open_alert_dialog(cx, move |alert, _, cx| {
        let delete = delete.clone();
        let preview = div()
            .p_3()
            .rounded_lg()
            .border_1()
            .border_color(cx.theme().border)
            .child(crate::messages::message_row(&fixtures, &message, None, cx));
        alert
            // Slack seats it in the middle of the window, the message shown under the question.
            .centered()
            .width(px(520.))
            .title("Delete message")
            .description(
                v_flex()
                    .gap_3()
                    .child("Are you sure you want to delete this message? This cannot be undone.")
                    .child(preview),
            )
            .show_cancel(true)
            .ok_text("Delete")
            .ok_variant(ButtonVariant::Danger)
            .on_ok(move |_, _, cx| {
                delete(cx);
                true
            })
    });
}

#[cfg(test)]
mod tests {
    use gpui_kit::gpui;

    use super::*;

    /// Parse a Slack permalink using the same path/query grammar as `app::helpers::parse_permalink`.
    fn parse_like_app(url: &str) -> Option<(ChannelId, Ts, Option<Ts>)> {
        let (base, query) = url.split_once('?').unwrap_or((url, ""));
        let mut path = base.strip_prefix("https://")?.split('/');
        let host = path.next()?;
        if !host.ends_with(".slack.com") || path.next()? != "archives" {
            return None;
        }
        let mut channel = ChannelId::from(path.next()?.trim());
        let digits = path.next()?.trim().strip_prefix('p')?;
        if digits.len() < 7 || !digits.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let (secs, frac) = digits.split_at(digits.len() - 6);
        let ts = Ts::new(format!("{secs}.{frac}"));
        let mut thread_ts = None;
        for (key, value) in query.split('&').filter_map(|pair| pair.split_once('=')) {
            match key {
                "thread_ts" => thread_ts = Some(Ts::new(value)),
                "cid" => channel = ChannelId::from(value),
                _ => {}
            }
        }
        Some((channel, ts, thread_ts))
    }

    #[test]
    fn thread_permalink_formats_and_round_trips_root_and_reply() {
        let team = Team {
            domain: "acme".into(),
            ..Default::default()
        };
        let channel = ChannelId::from("D0ALICE");
        let root_ts = Ts::new("17600000000.123456");
        let reply_ts = Ts::new("17600000000.654321");

        let root_url = thread_permalink(&team, &channel, &root_ts, &root_ts);
        assert_eq!(
            root_url,
            "https://acme.slack.com/archives/D0ALICE/p17600000000123456"
        );
        assert_eq!(
            parse_like_app(&root_url),
            Some((channel.clone(), root_ts.clone(), None))
        );

        let reply_url = thread_permalink(&team, &channel, &root_ts, &reply_ts);
        assert_eq!(
            reply_url,
            "https://acme.slack.com/archives/D0ALICE/p17600000000654321?thread_ts=17600000000.123456&cid=D0ALICE"
        );
        assert_eq!(
            parse_like_app(&reply_url),
            Some((channel.clone(), reply_ts.clone(), Some(root_ts.clone())))
        );

        let empty_domain_team = Team::default();
        assert_eq!(
            thread_permalink(&empty_domain_team, &channel, &root_ts, &root_ts),
            "https://app.slack.com/archives/D0ALICE/p17600000000123456"
        );
    }

    #[test]
    fn message_copy_text_falls_back_to_blocks_and_attachments() {
        use serde_json::json;
        use slackless_core::types::{Attachment, AttachmentField, RichTextBlock};

        let fixtures = crate::fixtures::load();

        // 1. Non-empty `message.text` continues to take precedence.
        let plain_msg = Message {
            text: "Hello *world*".to_owned(),
            blocks: vec![Block::from_value(json!({
                "type": "header",
                "text": { "type": "plain_text", "text": "Ignored header" }
            }))],
            ..Default::default()
        };
        assert_eq!(message_copy_text(&fixtures, &plain_msg), "Hello world");

        // 2. Block-only message (rich_text, header, section + fields, context).
        let block_msg = Message {
            text: String::new(),
            blocks: vec![
                Block::from_value(json!({
                    "type": "header",
                    "text": { "type": "plain_text", "text": "Release v2.4" }
                })),
                Block::from_value(json!({
                    "type": "section",
                    "text": { "type": "mrkdwn", "text": "All *checks* green" },
                    "fields": [
                        { "type": "mrkdwn", "text": "*Env*: prod" }
                    ]
                })),
                Block::RichText(RichTextBlock::plain_text("Rollout complete")),
                Block::from_value(json!({
                    "type": "context",
                    "elements": [
                        { "type": "plain_text", "text": "CI Bot" },
                        { "type": "mrkdwn", "text": "2m ago" }
                    ]
                })),
            ],
            ..Default::default()
        };
        assert_eq!(
            message_copy_text(&fixtures, &block_msg),
            "Release v2.4\nAll checks green\nEnv: prod\nRollout complete\nCI Bot 2m ago"
        );

        // 3. Attachment-only message with pretext, title, text, and fields (avoids duplicating fallback).
        let att_msg = Message {
            text: String::new(),
            attachments: vec![Attachment {
                pretext: Some("Pager alert".to_owned()),
                title: Some("High CPU".to_owned()),
                text: Some("Node *web-1* at 95%".to_owned()),
                fallback: Some("Duplicate fallback".to_owned()),
                fields: vec![AttachmentField {
                    title: Some("Region".to_owned()),
                    value: Some("eu-north-1".to_owned()),
                    short: true,
                }],
                ..Default::default()
            }],
            ..Default::default()
        };
        assert_eq!(
            message_copy_text(&fixtures, &att_msg),
            "Pager alert\nHigh CPU\nNode web-1 at 95%\nRegion: eu-north-1"
        );

        // 4. Fallback-only attachment.
        let fallback_msg = Message {
            text: String::new(),
            attachments: vec![Attachment {
                fallback: Some("Build #42 succeeded".to_owned()),
                ..Default::default()
            }],
            ..Default::default()
        };
        assert_eq!(
            message_copy_text(&fixtures, &fallback_msg),
            "Build #42 succeeded"
        );
    }

    #[gpui::test]
    fn copy_message_text_writes_block_fallback_to_clipboard(cx: &mut gpui::TestAppContext) {
        use gpui::{AppContext as _, EmptyView};
        use serde_json::json;

        cx.update(gpui_kit::init);
        let (_root, vcx) = cx.add_window_view(|window, cx| {
            let view = cx.new(|_| EmptyView);
            gpui_kit::base::Root::new(view, window, cx)
        });
        let fixtures = crate::fixtures::load();
        let msg = Message {
            text: String::new(),
            blocks: vec![Block::from_value(json!({
                "type": "section",
                "text": { "type": "mrkdwn", "text": "*Bot* summary ready" }
            }))],
            ..Default::default()
        };
        vcx.update(|window, cx| {
            copy_message_text(&fixtures, &msg, window, cx);
            assert_eq!(
                cx.read_from_clipboard().and_then(|item| item.text()),
                Some("Bot summary ready".to_owned())
            );
        });
    }
}
