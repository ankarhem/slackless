//! Messaging, history options, scheduled messages, threads, cloud drafts, and GIF picker payloads.

use std::collections::HashMap;

use serde::Deserialize;
use serde_json::Value;

use crate::Result;
use crate::client::Params;
use crate::de::{
    lenient_bool, lenient_u32, lenient_u64, lenient_vec, null_default, or_default, value_as_u64,
};
use crate::types::{
    Attachment, Block, ChannelId, Message, RichTextBlock, RichTextContainer, RichTextElement, Ts,
};

/// Window and page size for `conversations.history` / `conversations.replies`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HistoryOpts {
    /// Only messages after this ts.
    pub oldest: Option<Ts>,
    /// Only messages before this ts.
    pub latest: Option<Ts>,
    /// Include messages exactly at `oldest`/`latest`.
    pub inclusive: bool,
    /// Page size (Slack max 999, default 100).
    pub limit: Option<u32>,
}

impl HistoryOpts {
    pub(in crate::methods) fn push(&self, params: &mut Params) {
        if let Some(oldest) = &self.oldest {
            params.push(("oldest", oldest.to_string()));
        }
        if let Some(latest) = &self.latest {
            params.push(("latest", latest.to_string()));
        }
        if self.inclusive {
            params.push(("inclusive", "true".to_owned()));
        }
        if let Some(limit) = self.limit {
            params.push(("limit", limit.to_string()));
        }
    }
}

/// Body of a message to send or edit: fallback `text`, Block Kit `blocks`, and optional
/// `attachments` (such as a GIF picked from the composer's GIFs tab).
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct MessageContent {
    /// Plain-text fallback (notifications, search, old clients).
    pub text: String,
    /// Usually one `rich_text` block, as the web client sends.
    pub blocks: Vec<Block>,
    /// Optional attachments (e.g. Slack's block-only GIF image attachment).
    pub attachments: Vec<Attachment>,
}

impl MessageContent {
    /// A plain message encoded the way the web client does: one `rich_text` block holding one
    /// section with one text run.
    pub fn plain(text: impl Into<String>) -> Self {
        let text = text.into();
        Self {
            blocks: vec![RichTextBlock::plain_text(text.clone()).into()],
            text,
            attachments: Vec::new(),
        }
    }

    pub(in crate::methods) fn push(&self, params: &mut Params) -> Result<()> {
        params.push(("text", self.text.clone()));
        if !self.blocks.is_empty() {
            params.push(("blocks", serde_json::to_string(&self.blocks)?));
        }
        if !self.attachments.is_empty() {
            params.push(("attachments", serde_json::to_string(&self.attachments)?));
        }
        Ok(())
    }
}

/// `chat.postMessage` / `chat.update` result.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(from = "PostedMessageWire")]
pub struct PostedMessage {
    pub channel: ChannelId,
    /// Server-assigned ts: the message's permanent id.
    pub ts: Ts,
    pub message: Option<Message>,
    /// The `client_msg_id` this client generated for a post (dedup / optimistic reconcile).
    pub client_msg_id: Option<String>,
}

#[derive(Deserialize)]
struct PostedMessageWire {
    #[serde(default, deserialize_with = "null_default")]
    channel: ChannelId,
    #[serde(default, deserialize_with = "null_default")]
    ts: Ts,
    #[serde(default, deserialize_with = "posted_inner_message")]
    message: Option<Message>,
}

impl From<PostedMessageWire> for PostedMessage {
    fn from(wire: PostedMessageWire) -> Self {
        let mut posted = Self {
            channel: wire.channel,
            ts: wire.ts,
            message: wire.message,
            client_msg_id: None,
        };
        posted.backfill_message();
        posted
    }
}

impl PostedMessage {
    /// Backfills `message.ts` and `message.channel` from top-level `ts` and `channel` when Slack
    /// omits them inside the nested `message` object (common on `chat.update`).
    ///
    /// Clears `self.message` if `message.ts` is still empty after attempting backfill so callers
    /// never receive a fabricated [`Message`] with `ts == ""`.
    pub(in crate::methods) fn backfill_message(&mut self) {
        if let Some(ref mut msg) = self.message {
            if msg.ts.as_str().is_empty() && !self.ts.as_str().is_empty() {
                msg.ts = self.ts.clone();
            }
            if msg.ts.as_str().is_empty() {
                self.message = None;
                return;
            }
            if msg.channel.as_ref().is_none_or(|c| c.as_str().is_empty())
                && !self.channel.as_str().is_empty()
            {
                msg.channel = Some(self.channel.clone());
            }
        }
    }
}

/// Deserializes `chat.postMessage` / `chat.update`'s inner `message` object.
///
/// Slack's `chat.update` commonly omits `ts` inside the nested `message` object (placing it only
/// at the top level), whereas [`Message`] requires `ts` during deserialization. Injecting an empty
/// placeholder `ts` when missing lets [`Message`] decode normally so [`PostedMessage::backfill_message`]
/// can populate `ts` and `channel` from the top-level fields.
fn posted_inner_message<'de, D>(de: D) -> std::result::Result<Option<Message>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let mut value = Value::deserialize(de)?;
    if let Value::Object(ref mut map) = value
        && matches!(map.get("ts"), None | Some(Value::Null))
    {
        map.insert("ts".to_owned(), Value::String(String::new()));
    }
    Ok(Option::<Message>::deserialize(&value).unwrap_or_default())
}

/// Response to `chat.scheduleMessage` (or `drafts.create` with `date_scheduled`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ScheduledMessageCreated {
    pub scheduled_message_id: String,
    pub channel: ChannelId,
    #[serde(default, deserialize_with = "lenient_u64")]
    pub post_at: u64,
}

/// One pending scheduled message returned by `chat.scheduledMessages.list` or `drafts.list`
/// (`date_scheduled > 0`).
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct ScheduledMessage {
    pub id: String,
    pub channel_id: ChannelId,
    #[serde(default, deserialize_with = "opt_non_empty_ts")]
    pub thread_ts: Option<Ts>,
    #[serde(default, deserialize_with = "lenient_u64")]
    pub post_at: u64,
    #[serde(default, deserialize_with = "lenient_u64")]
    pub date_created: u64,
    #[serde(default, deserialize_with = "null_default")]
    pub text: String,
    #[serde(default, deserialize_with = "lenient_vec")]
    pub blocks: Vec<Block>,
}

fn opt_non_empty_ts<'de, D>(de: D) -> Result<Option<Ts>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw = Option::<Value>::deserialize(de)?;
    Ok(raw
        .as_ref()
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(Ts::from))
}

#[derive(Debug, Deserialize)]
pub(in crate::methods) struct ScheduledMessagesList {
    #[serde(default, deserialize_with = "lenient_vec")]
    pub(in crate::methods) scheduled_messages: Vec<ScheduledMessage>,
}

/// `subscriptions.thread.getView`: the Threads view's followed threads, newest activity
/// first.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct ThreadsView {
    #[serde(default, deserialize_with = "lenient_u32")]
    pub total_unread_replies: u32,
    #[serde(default, deserialize_with = "lenient_bool")]
    pub has_more: bool,
    #[serde(default, deserialize_with = "lenient_vec")]
    pub threads: Vec<ThreadSubscription>,
}

/// One thread of [`ThreadsView`]: the channel-level root plus its latest and unread replies.
/// The root's `extra` carries the view-only fields (`last_read`, `subscribed`, ...); a thread
/// whose root did not parse keeps the default root (empty `ts`) and is skipped by callers.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct ThreadSubscription {
    #[serde(rename = "root_msg", default, deserialize_with = "null_default")]
    pub root: Message,
    #[serde(default, deserialize_with = "lenient_vec")]
    pub latest_replies: Vec<Message>,
    #[serde(default, deserialize_with = "lenient_vec")]
    pub unread_replies: Vec<Message>,
}

#[derive(Deserialize)]
pub(in crate::methods) struct MessagesWire {
    #[serde(default, deserialize_with = "lenient_vec")]
    pub(in crate::methods) messages: Vec<Message>,
}

/// `messages.list`: the bodies of the asked-for messages, by channel.
#[derive(Deserialize, Default)]
pub(in crate::methods) struct MessagesListWire {
    #[serde(default, deserialize_with = "or_default")]
    pub(in crate::methods) messages_data: HashMap<String, MessagesChannelWire>,
}

#[derive(Deserialize, Default)]
pub(in crate::methods) struct MessagesChannelWire {
    #[serde(default, deserialize_with = "lenient_vec")]
    pub(in crate::methods) messages: Vec<Message>,
}

/// Channels per `messages.list` call before Slack answers `too_many_channels`
/// (docs/research/api-activity.md, `messages.list`).
pub(in crate::methods) const MESSAGES_LIST_CHANNELS: usize = 8;

/// One GIF item returned by Slack's `gif.featured` / `gif.search` picker endpoints.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GifItem {
    pub id: String,
    pub title: String,
    /// Single-frame 200w still thumbnail (`media_formats.tinygifpreview.url`) for cheap grid rendering.
    pub still_url: String,
    /// Animated 200w thumbnail URL (`media_formats.tinygif.url`) played on hover and sent as the
    /// `image` block's `image_url`, matching official Slack's `chat.postMessage` payload.
    pub preview_url: String,
    /// Shareable Giphy URL (`url`), falling back to full GIF media URL.
    pub url: String,
}

impl GifItem {
    /// Build the exact Block Kit `image` attachment official Slack sends via `chat.postMessage`
    /// when posting a GIF selected from the composer's GIFs tab.
    pub fn to_attachment(&self) -> Attachment {
        let alt_text = if self.title.trim().is_empty() {
            "GIF"
        } else {
            self.title.as_str()
        };
        let block = Block::from_value(serde_json::json!({
            "type": "image",
            "image_url": self.preview_url,
            "alt_text": alt_text,
            "title": {
                "type": "plain_text",
                "text": "GIF",
                "emoji": true
            }
        }));
        Attachment {
            fallback: Some("shared a GIF".to_owned()),
            blocks: vec![block],
            ..Default::default()
        }
    }
}

#[derive(Deserialize)]
pub(in crate::methods) struct GifMediaFormat {
    #[serde(default, deserialize_with = "null_default")]
    pub(in crate::methods) url: String,
}

#[derive(Deserialize, Default)]
pub(in crate::methods) struct GifMediaFormats {
    #[serde(default)]
    pub(in crate::methods) gif: Option<GifMediaFormat>,
    #[serde(default)]
    pub(in crate::methods) tinygif: Option<GifMediaFormat>,
    #[serde(default)]
    pub(in crate::methods) tinygifpreview: Option<GifMediaFormat>,
    #[serde(default)]
    pub(in crate::methods) gifpreview: Option<GifMediaFormat>,
}

#[derive(Deserialize)]
pub(in crate::methods) struct WireGif {
    #[serde(default, deserialize_with = "null_default")]
    pub(in crate::methods) id: String,
    #[serde(default, deserialize_with = "null_default")]
    pub(in crate::methods) content_description: String,
    #[serde(default, deserialize_with = "null_default")]
    pub(in crate::methods) url: String,
    #[serde(default, deserialize_with = "null_default")]
    pub(in crate::methods) media_formats: GifMediaFormats,
}

#[derive(Deserialize)]
pub(in crate::methods) struct GifListData {
    #[serde(default, deserialize_with = "lenient_vec")]
    pub(in crate::methods) gifs: Vec<WireGif>,
}

pub(in crate::methods) fn parse_gif_list(data: GifListData) -> Vec<GifItem> {
    data.gifs
        .into_iter()
        .filter_map(|gif| {
            let preview_url = [
                gif.media_formats.tinygif.as_ref().map(|m| m.url.as_str()),
                gif.media_formats
                    .tinygifpreview
                    .as_ref()
                    .map(|m| m.url.as_str()),
                gif.media_formats.gif.as_ref().map(|m| m.url.as_str()),
                gif.media_formats
                    .gifpreview
                    .as_ref()
                    .map(|m| m.url.as_str()),
            ]
            .into_iter()
            .flatten()
            .find(|u| !u.is_empty())?
            .to_owned();
            let still_url = [
                gif.media_formats
                    .tinygifpreview
                    .as_ref()
                    .map(|m| m.url.as_str()),
                gif.media_formats
                    .gifpreview
                    .as_ref()
                    .map(|m| m.url.as_str()),
            ]
            .into_iter()
            .flatten()
            .find(|u| !u.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| preview_url.clone());
            let url = if !gif.url.is_empty() {
                gif.url
            } else {
                gif.media_formats
                    .gif
                    .map(|m| m.url)
                    .filter(|u| !u.is_empty())
                    .unwrap_or_else(|| preview_url.clone())
            };
            Some(GifItem {
                id: gif.id,
                title: gif.content_description,
                still_url,
                preview_url,
                url,
            })
        })
        .collect()
}

/// A cloud draft and the conflict token Slack checks on its next write: the 7-decimal padded
/// `client_last_updated_ts`, as the draft's last write or `drafts.list` returned it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DraftHandle {
    pub id: String,
    pub last_updated_ts: Option<String>,
}

/// One cloud-synced draft returned by `drafts.list` (`F-CORE-089`).
#[derive(Debug, Clone, PartialEq)]
pub struct CloudDraft {
    pub id: String,
    pub channel: ChannelId,
    /// Parent thread timestamp when the draft is a thread reply (`destinations[0].thread_ts`).
    pub thread_ts: Option<Ts>,
    pub text: String,
    pub blocks: Vec<Block>,
    pub updated_secs: Option<u64>,
    /// The draft's conflict token (see [`DraftHandle`]).
    pub last_updated_ts: Option<String>,
}

impl CloudDraft {
    /// This draft's id and conflict token, for its next write.
    pub fn handle(&self) -> DraftHandle {
        DraftHandle {
            id: self.id.clone(),
            last_updated_ts: self.last_updated_ts.clone(),
        }
    }
}

fn parse_draft_blocks(value: &Value) -> Vec<Block> {
    match value {
        Value::Array(items) => items
            .iter()
            .filter(|v| v.is_object())
            .filter_map(|v| Block::deserialize(v).ok())
            .collect(),
        _ => Vec::new(),
    }
}

fn container_has_content(container: &RichTextContainer) -> bool {
    let has_inline = |elems: &[RichTextElement]| {
        elems.iter().any(|el| match el {
            RichTextElement::Text(t) => !t.text.trim().is_empty(),
            RichTextElement::Canvas(_) | RichTextElement::Unknown { .. } => false,
            _ => true,
        })
    };
    match container {
        RichTextContainer::Section(s) => has_inline(&s.elements),
        RichTextContainer::Header(h) => has_inline(&h.elements),
        RichTextContainer::Quote(q) => has_inline(&q.elements),
        RichTextContainer::Preformatted(p) => has_inline(&p.elements),
        RichTextContainer::List(l) => l.elements.iter().any(container_has_content),
        RichTextContainer::Divider(_) => true,
        RichTextContainer::Unknown { .. } => false,
    }
}

fn blocks_have_rich_content(blocks: &[Block]) -> bool {
    blocks.iter().any(|block| match block {
        Block::RichText(rt) => rt.elements.iter().any(container_has_content),
        Block::Unknown { .. } => false,
    })
}

fn draft_extract_text(blocks: &Value) -> String {
    fn walk(value: &Value, out: &mut String) {
        match value {
            Value::Array(items) => {
                for item in items {
                    walk(item, out);
                }
            }
            Value::Object(map) => {
                if matches!(
                    map.get("type").and_then(Value::as_str),
                    Some(
                        "rich_text_section"
                            | "rich_text_list"
                            | "rich_text_quote"
                            | "rich_text_preformatted"
                            | "rich_text_header"
                    )
                ) && !out.is_empty()
                    && !out.ends_with('\n')
                {
                    out.push('\n');
                }
                if let Some(t) = map.get("text").and_then(Value::as_str) {
                    out.push_str(t);
                } else if let Some(u) = map.get("url").and_then(Value::as_str) {
                    out.push_str(u);
                }
                if let Some(elems) = map.get("elements") {
                    walk(elems, out);
                }
            }
            _ => {}
        }
    }
    let mut out = String::new();
    walk(blocks, &mut out);
    out
}

/// Pad a Slack draft timestamp (`last_updated_ts` / `date_last_updated`) to 7 fractional digits
/// as required by `drafts.update` and `drafts.delete` (`1700000000.1` -> `1700000000.1000000`).
pub(in crate::methods) fn pad_draft_ts(ts: &str) -> String {
    let trimmed = ts.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    match trimmed.split_once('.') {
        Some((whole, frac)) => {
            let mut f: String = frac.chars().filter(char::is_ascii_digit).take(7).collect();
            while f.len() < 7 {
                f.push('0');
            }
            format!("{whole}.{f}")
        }
        None => format!("{trimmed}.0000000"),
    }
}

fn parse_draft_destination(draft: &Value) -> Option<(ChannelId, Option<Ts>)> {
    let dest = draft["destinations"].as_array()?.first()?;
    let channel = dest["channel_id"].as_str().map(ChannelId::from)?;
    let thread_ts = dest["thread_ts"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(Ts::from);
    Some((channel, thread_ts))
}

pub(in crate::methods) fn parse_cloud_drafts(raw: &Value) -> Vec<CloudDraft> {
    raw["drafts"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|d| {
            if d["is_deleted"].as_bool().unwrap_or(false) || d["is_sent"].as_bool().unwrap_or(false)
            {
                return None;
            }
            // Scheduled drafts (`date_scheduled > 0`) belong in the Scheduled tab, not Drafts.
            if value_as_u64(&d["date_scheduled"]).unwrap_or(0) > 0 {
                return None;
            }
            let id = d["id"].as_str()?.to_owned();
            let (channel, thread_ts) = parse_draft_destination(d)?;
            let blocks = parse_draft_blocks(&d["blocks"]);
            let text = draft_extract_text(&d["blocks"]);
            if text.trim().is_empty() && !blocks_have_rich_content(&blocks) {
                return None;
            }
            let updated_secs = value_as_u64(&d["date_last_updated"])
                .or_else(|| value_as_u64(&d["last_updated_ts"]))
                .or_else(|| value_as_u64(&d["date_created"]));
            Some(CloudDraft {
                id,
                channel,
                thread_ts,
                text,
                blocks,
                updated_secs,
                last_updated_ts: draft_last_updated_ts(d),
            })
        })
        .collect()
}

/// Extract pending scheduled messages (`date_scheduled > 0`) from a `drafts.list` response.
pub(in crate::methods) fn parse_scheduled_drafts(
    raw: &Value,
    channel: Option<&ChannelId>,
) -> Vec<ScheduledMessage> {
    raw["drafts"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|d| {
            if d["is_deleted"].as_bool().unwrap_or(false) || d["is_sent"].as_bool().unwrap_or(false)
            {
                return None;
            }
            let post_at = value_as_u64(&d["date_scheduled"]).filter(|&ts| ts > 0)?;
            let id = d["id"].as_str()?.to_owned();
            let (channel_id, thread_ts) = parse_draft_destination(d)?;
            if let Some(filter) = channel
                && &channel_id != filter
            {
                return None;
            }
            let date_created = value_as_u64(&d["date_created"]).unwrap_or(0);
            let blocks = parse_draft_blocks(&d["blocks"]);
            let text = draft_extract_text(&d["blocks"]);
            Some(ScheduledMessage {
                id,
                channel_id,
                thread_ts,
                post_at,
                date_created,
                text,
                blocks,
            })
        })
        .collect()
}

/// A draft object's 7-decimal padded `last_updated_ts` (or `date_last_updated`).
fn draft_last_updated_ts(draft: &Value) -> Option<String> {
    let non_empty_str = |v: &Value| {
        v.as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
    };
    let finite_f64 = |v: &Value| {
        v.as_f64()
            .filter(|f| f.is_finite())
            .map(|f| format!("{f:.7}"))
    };
    let raw_ts = non_empty_str(&draft["last_updated_ts"])
        .or_else(|| finite_f64(&draft["last_updated_ts"]))
        .or_else(|| draft["date_last_updated"].as_u64().map(|n| n.to_string()))
        .or_else(|| finite_f64(&draft["date_last_updated"]))
        .or_else(|| non_empty_str(&draft["date_last_updated"]))?;
    let padded = pad_draft_ts(&raw_ts);
    (!padded.is_empty()).then_some(padded)
}

/// The draft a `drafts.create` / `drafts.update` response carries, with its new token.
pub(in crate::methods) fn parse_draft_handle(raw: &Value) -> Option<DraftHandle> {
    let draft = raw.get("draft")?;
    Some(DraftHandle {
        id: draft["id"].as_str()?.to_owned(),
        last_updated_ts: draft_last_updated_ts(draft),
    })
}

/// Look up a draft's 7-decimal padded `client_last_updated_ts` from a `drafts.list` payload.
pub(in crate::methods) fn find_draft_last_updated_ts(
    raw: &Value,
    draft_id: &str,
) -> Option<String> {
    raw["drafts"]
        .as_array()?
        .iter()
        .find(|d| d["id"].as_str() == Some(draft_id))
        .and_then(draft_last_updated_ts)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_wire_and_channel_wire_skip_malformed_elements() {
        let payload = serde_json::json!({
            "messages": [{"ts": "1.0", "text": "ok"}, null, 42]
        });

        let wire: MessagesWire =
            serde_json::from_value(payload.clone()).expect("MessagesWire must tolerate bad items");
        assert_eq!(wire.messages.len(), 1);
        assert_eq!(wire.messages[0].ts, Ts::from("1.0"));
        assert_eq!(wire.messages[0].text, "ok");

        let channel_wire: MessagesChannelWire =
            serde_json::from_value(payload).expect("MessagesChannelWire must tolerate bad items");
        assert_eq!(channel_wire.messages.len(), 1);
        assert_eq!(channel_wire.messages[0].ts, Ts::from("1.0"));
        assert_eq!(channel_wire.messages[0].text, "ok");
    }

    #[test]
    fn posted_message_backfills_missing_inner_ts_and_channel() {
        let posted: PostedMessage = serde_json::from_value(serde_json::json!({
            "channel": "C1",
            "ts": "1700000001.000100",
            "message": {
                "text": "edited",
                "user": "U1"
            }
        }))
        .expect("PostedMessage must decode when inner message omits ts and channel");

        assert_eq!(posted.channel, ChannelId::from("C1"));
        assert_eq!(posted.ts, Ts::from("1700000001.000100"));
        let msg = posted.message.expect("inner message must be preserved");
        assert_eq!(msg.ts, Ts::from("1700000001.000100"));
        assert_eq!(msg.channel, Some(ChannelId::from("C1")));
        assert_eq!(msg.text, "edited");
        assert_eq!(msg.user.as_ref().map(|u| u.as_str()), Some("U1"));

        // Explicit inner ts/channel are preserved rather than overwritten.
        let preserved: PostedMessage = serde_json::from_value(serde_json::json!({
            "channel": "C_TOP",
            "ts": "1700000001.000100",
            "message": {
                "channel": "C_INNER",
                "ts": "1700000002.000200",
                "text": "kept"
            }
        }))
        .expect("PostedMessage with inner ts/channel");
        let msg = preserved.message.expect("inner message");
        assert_eq!(msg.ts, Ts::from("1700000002.000200"));
        assert_eq!(msg.channel, Some(ChannelId::from("C_INNER")));

        // Empty inner ts/channel are also backfilled.
        let empty_inner: PostedMessage = serde_json::from_value(serde_json::json!({
            "channel": "C1",
            "ts": "1700000001.000100",
            "message": {
                "channel": "",
                "ts": "",
                "text": "empty"
            }
        }))
        .expect("PostedMessage with empty inner ts/channel");
        let msg = empty_inner.message.expect("inner message");
        assert_eq!(msg.ts, Ts::from("1700000001.000100"));
        assert_eq!(msg.channel, Some(ChannelId::from("C1")));
    }

    #[test]
    fn posted_message_drops_inner_message_when_both_top_and_inner_ts_are_empty() {
        let missing_both: PostedMessage = serde_json::from_value(serde_json::json!({
            "channel": "C1",
            "message": {
                "text": "no ts"
            }
        }))
        .expect("PostedMessage with missing top-level and inner ts");
        assert_eq!(missing_both.channel, ChannelId::from("C1"));
        assert!(missing_both.ts.as_str().is_empty());
        assert_eq!(missing_both.message, None);

        let empty_obj: PostedMessage = serde_json::from_value(serde_json::json!({
            "message": {}
        }))
        .expect("PostedMessage with empty inner message object");
        assert!(empty_obj.ts.as_str().is_empty());
        assert_eq!(empty_obj.message, None);

        let null_and_empty: PostedMessage = serde_json::from_value(serde_json::json!({
            "channel": "C1",
            "ts": "",
            "message": {
                "ts": null,
                "text": "empty ts"
            }
        }))
        .expect("PostedMessage with empty top-level ts and null inner ts");
        assert_eq!(null_and_empty.message, None);
    }
}
