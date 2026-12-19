//! Activity feed and Saved/Later wire payloads and parsers.

use serde::{Deserialize, Serialize};

use crate::de::{lenient_bool, lenient_u32, lenient_u64, lenient_vec, null_default, or_default};
use crate::types::{ChannelId, File, Message, Ts, UserId};

/// Server-side filters for `activity.feed`: archived ("Cleared") items and scoping to specific
/// channels or sidebar channel sections.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ActivityFeedFilter {
    /// Request cleared (archived) activity items (`archive_only=true`).
    pub archive_only: bool,
    /// Restrict feed to specific channels (`channel_ids=<comma-joined>`).
    pub channel_ids: Vec<ChannelId>,
    /// Restrict feed to specific sidebar channel sections (`channel_section_ids=<comma-joined>`).
    pub channel_section_ids: Vec<String>,
}

/// `activity.feed`: the Activity view's items, newest first, with the read state Slack
/// tracks per entry.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ActivityFeed {
    pub items: Vec<ActivityItem>,
    /// Cursor of the next (older) page; `None` on the last page.
    pub next_cursor: Option<String>,
}

/// The feed categories slackless models; each maps onto a tab of the Activity view.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum ActivityKind {
    #[default]
    Unknown,
    /// A message that mentions the user: every mention flavour plus keyword highlights.
    Mention,
    /// A followed thread with activity.
    Thread,
    /// A reaction to the user's message.
    Reaction,
    /// A direct message.
    Dm,
    /// An app/bot DM (`bot_dm_bundle`).
    App,
    /// Activity in a channel the user is not joined to (`channel`).
    Channel,
    /// An internal or Slack Connect channel/DM invitation (`internal_channel_invite`,
    /// `external_channel_invite`, `external_dm_invite`).
    Invitation,
    /// A Later / saved-item reminder that fired (`saved_reminder`).
    Reminder,
}

impl ActivityKind {
    /// The `type` string Slack tags the payload with (the same string `activity.markRead`
    /// hands back; alias mention flavours collapse to `at_user`).
    pub fn type_name(self) -> &'static str {
        match self {
            ActivityKind::Unknown => "unknown",
            ActivityKind::Mention => "at_user",
            ActivityKind::Thread => "thread_v2",
            ActivityKind::Reaction => "message_reaction",
            ActivityKind::Dm => "dm",
            ActivityKind::App => "bot_dm_bundle",
            ActivityKind::Channel => "channel",
            ActivityKind::Invitation => "internal_channel_invite",
            ActivityKind::Reminder => "saved_reminder",
        }
    }
}

/// One `activity.feed` row, normalized from its per-type payload: every modeled type points
/// at a conversation message and says who the row is about, so the view renders one shape.
/// Entries of a type slackless does not model fail the tag parse, so `lenient_vec` skips
/// them.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ActivityItem {
    pub kind: ActivityKind,
    pub unread: bool,
    /// When the entry landed in the feed; with `key`, the `activity.markRead` handles.
    pub feed_ts: Ts,
    /// The entry's server id, e.g. `thread_v2-C0123-1784891984.803759`.
    pub key: String,
    /// The conversation the row opens.
    pub channel: ChannelId,
    /// The thread the row opens (thread activity, replies to the user's threaded message).
    pub thread_ts: Option<Ts>,
    /// The row's message: its author and its stamp.
    pub ts: Ts,
    /// Who the row is about: the mentioning author, the reactor. Thread rows name their
    /// latest replier through the hydrated body.
    pub actor: Option<UserId>,
    /// `message_reaction`: the reaction and who added it.
    pub reaction: Option<ActivityReaction>,
    /// The unread pill count (thread activity), 0 when the row only shows a dot.
    pub count: u32,
    /// The row's body when the feed or [`crate::SlackApi::messages_list`] carried it; the text to
    /// render, and the avatar/name source once present.
    pub message: Option<Message>,
    /// Thread root's `reply_users`, hydrated alongside `message` for `thread_v2` rows so the
    /// Activity view can render Slack's `" +N"` other-participant count without extra API calls.
    pub reply_users: Vec<UserId>,
}

/// A reaction on a `message_reaction` row.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ActivityReaction {
    /// Emoji shortcode, e.g. `eyes`.
    pub name: String,
    /// Who reacted.
    pub user: Option<UserId>,
}

impl ActivityItem {
    /// The entry `activity.markRead` / `activity.markUnread` needs for this row: the type
    /// string is the key's prefix (Slack embeds it: `thread_v2-C…-…`), which keeps alias
    /// mention flavours (`at_channel`, …) their own type.
    pub fn entry(&self) -> ActivityEntry {
        let kind = self
            .key
            .split_once('-')
            .map(|(kind, _)| kind.to_owned())
            .filter(|kind| !kind.is_empty())
            .unwrap_or_else(|| self.kind.type_name().to_owned());
        ActivityEntry {
            kind,
            key: self.key.clone(),
            feed_ts: self.feed_ts.clone(),
        }
    }
}

/// One `activity.markRead` / `activity.markUnread` entry: the `type` / `key` / `feed_ts`
/// handles every feed item carries.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ActivityEntry {
    #[serde(rename = "type")]
    pub kind: String,
    pub key: String,
    pub feed_ts: Ts,
}

/// One `activity.feed` entry as Slack sends it: the read-state envelope around a payload
/// tagged with its `type`. Unknown tags fail the tag parse, so `lenient_vec` skips the
/// whole entry.
#[derive(Deserialize)]
pub(in crate::methods) struct ActivityItemWire {
    #[serde(rename = "is_unread", default, deserialize_with = "lenient_bool")]
    pub(in crate::methods) unread: bool,
    #[serde(default, deserialize_with = "null_default")]
    pub(in crate::methods) feed_ts: Ts,
    #[serde(default, deserialize_with = "null_default")]
    pub(in crate::methods) key: String,
    #[serde(default, deserialize_with = "null_default")]
    pub(in crate::methods) item: ActivityPayloadWire,
}

#[derive(Deserialize, Default)]
#[serde(tag = "type")]
pub(in crate::methods) enum ActivityPayloadWire {
    /// Every mention flavour the feed carries in one shape: `at_user`, `at_user_group`,
    /// `at_channel`, `at_everyone`, `keyword`, `unjoined_channel_mention`.
    #[serde(
        rename = "at_user",
        alias = "at_user_group",
        alias = "at_channel",
        alias = "at_everyone",
        alias = "keyword",
        alias = "unjoined_channel_mention"
    )]
    Mention {
        #[serde(default, deserialize_with = "or_default")]
        message: ActivityRefWire,
    },
    /// A followed thread's activity.
    #[serde(rename = "thread_v2")]
    Thread {
        #[serde(default, deserialize_with = "or_default")]
        bundle_info: ActivityThreadBundleWire,
    },
    /// Someone reacted to the user's message.
    #[serde(rename = "message_reaction")]
    Reaction {
        #[serde(default, deserialize_with = "or_default")]
        message: ActivityRefWire,
        #[serde(default, deserialize_with = "or_default")]
        reaction: ActivityReactionWire,
    },
    /// A DM (`bundle_info.payload.dm_entry`).
    #[serde(rename = "dm")]
    Dm {
        #[serde(default, deserialize_with = "or_default")]
        bundle_info: ActivityMessageBundleWire,
    },
    /// An app/bot DM (`bundle_info.payload.message`).
    #[serde(rename = "bot_dm_bundle")]
    App {
        #[serde(default, deserialize_with = "or_default")]
        bundle_info: ActivityMessageBundleWire,
    },
    /// Channel activity (`bundle_info.payload.channel_entry`).
    #[serde(rename = "channel")]
    Channel {
        #[serde(default, deserialize_with = "or_default")]
        bundle_info: ActivityMessageBundleWire,
    },
    /// A Later / saved-item reminder (`saved_reminder`).
    #[serde(rename = "saved_reminder")]
    Reminder {
        #[serde(default, deserialize_with = "or_default")]
        message: ActivityRefWire,
        #[serde(default, deserialize_with = "or_default")]
        saved_item: Option<ActivitySavedRefWire>,
        #[serde(default, deserialize_with = "null_default", alias = "channel_id")]
        channel: ChannelId,
        #[serde(default, deserialize_with = "null_default")]
        ts: Ts,
    },
    /// An internal or Slack Connect channel/DM invitation.
    #[serde(
        rename = "internal_channel_invite",
        alias = "external_channel_invite",
        alias = "external_dm_invite"
    )]
    Invitation {
        #[serde(default, deserialize_with = "null_default", alias = "channel_id")]
        channel: ChannelId,
        #[serde(
            default,
            alias = "inviter_user_id",
            alias = "sender_id",
            alias = "actor_user_id",
            alias = "user"
        )]
        inviter: Option<UserId>,
        #[serde(default, deserialize_with = "null_default")]
        ts: Ts,
        #[serde(default, deserialize_with = "or_default")]
        message: ActivityRefWire,
        #[serde(default, deserialize_with = "or_default", alias = "channel_invite")]
        invite: Option<ActivityInviteRefWire>,
    },
    /// The envelope's `item` was missing; never produced for a tag Slack sent.
    #[default]
    Unknown,
}

/// Optional `saved_item` sub-object on a `saved_reminder` activity entry.
#[derive(Deserialize, Default)]
pub(in crate::methods) struct ActivitySavedRefWire {
    #[serde(default, deserialize_with = "null_default")]
    pub(in crate::methods) item_id: ChannelId,
    #[serde(default, deserialize_with = "null_default", alias = "channel_id")]
    pub(in crate::methods) channel: ChannelId,
    #[serde(default, deserialize_with = "null_default")]
    pub(in crate::methods) ts: Ts,
}

/// Optional `invite` / `channel_invite` sub-object on an invitation activity entry.
#[derive(Deserialize, Default)]
pub(in crate::methods) struct ActivityInviteRefWire {
    #[serde(default, deserialize_with = "null_default", alias = "channel_id")]
    pub(in crate::methods) channel: ChannelId,
    #[serde(
        default,
        alias = "inviter_user_id",
        alias = "sender_id",
        alias = "actor_user_id",
        alias = "user"
    )]
    pub(in crate::methods) inviter: Option<UserId>,
    #[serde(default, deserialize_with = "null_default")]
    pub(in crate::methods) ts: Ts,
}

/// The message pointer a mention or reaction carries: ids, no body (those rows are hydrated
/// through `messages.list`).
#[derive(Deserialize, Default)]
pub(in crate::methods) struct ActivityRefWire {
    #[serde(default, deserialize_with = "null_default")]
    pub(in crate::methods) channel: ChannelId,
    #[serde(default, deserialize_with = "null_default")]
    pub(in crate::methods) ts: Ts,
    #[serde(rename = "author_user_id", default)]
    pub(in crate::methods) author: Option<UserId>,
    #[serde(default)]
    pub(in crate::methods) thread_ts: Option<Ts>,
}

/// `thread_v2`'s `bundle_info`: the unread pill plus the nested `payload.thread_entry`.
#[derive(Deserialize, Default)]
pub(in crate::methods) struct ActivityThreadBundleWire {
    #[serde(default, deserialize_with = "lenient_u32")]
    pub(in crate::methods) unread_count: u32,
    #[serde(default, deserialize_with = "or_default")]
    pub(in crate::methods) payload: ActivityThreadPayloadWire,
}

#[derive(Deserialize, Default)]
pub(in crate::methods) struct ActivityThreadPayloadWire {
    #[serde(default, deserialize_with = "or_default")]
    pub(in crate::methods) thread_entry: Option<ActivityThreadEntryWire>,
}

#[derive(Deserialize, Default)]
pub(in crate::methods) struct ActivityThreadEntryWire {
    #[serde(rename = "channel_id", default, deserialize_with = "null_default")]
    pub(in crate::methods) channel: ChannelId,
    #[serde(default, deserialize_with = "null_default")]
    pub(in crate::methods) thread_ts: Ts,
    #[serde(default, deserialize_with = "null_default")]
    pub(in crate::methods) latest_ts: Ts,
    #[serde(default, deserialize_with = "lenient_u32")]
    pub(in crate::methods) unread_msg_count: u32,
}

/// `message_reaction`'s `reaction`.
#[derive(Deserialize, Default)]
pub(in crate::methods) struct ActivityReactionWire {
    #[serde(default, deserialize_with = "null_default")]
    pub(in crate::methods) name: String,
    #[serde(default)]
    pub(in crate::methods) user: Option<UserId>,
}

/// `dm` / `bot_dm_bundle` / `channel`'s `bundle_info`: the newest message under `payload`
/// (keyed by the payload's own entry name) plus the bundle's unread count.
#[derive(Deserialize, Default)]
pub(in crate::methods) struct ActivityMessageBundleWire {
    #[serde(default, deserialize_with = "lenient_u32")]
    pub(in crate::methods) unread_count: u32,
    #[serde(default, deserialize_with = "or_default")]
    pub(in crate::methods) payload: ActivityPayloadEntryWire,
}

#[derive(Deserialize, Default)]
pub(in crate::methods) struct ActivityPayloadEntryWire {
    #[serde(default, deserialize_with = "or_default")]
    pub(in crate::methods) dm_entry: Option<ActivityLatestWire>,
    #[serde(default, deserialize_with = "or_default")]
    pub(in crate::methods) channel_entry: Option<ActivityLatestWire>,
    #[serde(default, deserialize_with = "or_default")]
    pub(in crate::methods) message: Option<Message>,
}

/// An entry whose `latest_message` is a full message object (the channel id rides in its
/// `extra`, as with every `Message`).
#[derive(Deserialize, Default)]
pub(in crate::methods) struct ActivityLatestWire {
    #[serde(default, deserialize_with = "or_default")]
    pub(in crate::methods) latest_message: Option<Message>,
}

/// `activity.feed`'s envelope.
#[derive(Deserialize)]
pub(in crate::methods) struct ActivityFeedWire {
    #[serde(default, deserialize_with = "lenient_vec")]
    pub(in crate::methods) items: Vec<ActivityItemWire>,
}

/// Item types the feed is asked for: every category slackless models, minus
/// `unjoined_channel_mention`, which this workspace rejects with `invalid_arguments`
/// (probed live; Slack's fuller bootstrap list adds only types the view skips anyway).
pub(in crate::methods) const ACTIVITY_TYPES: &str = concat!(
    "at_user,at_user_group,at_channel,at_everyone,keyword,",
    "thread_v2,message_reaction,dm,bot_dm_bundle,channel,",
    "saved_reminder,internal_channel_invite,external_channel_invite,external_dm_invite"
);

/// Normalizes one wire entry into the row the view renders; `None` for the shapes slackless
/// does not model (`Unknown`) or cannot place (no channel or message ts).
pub(in crate::methods) fn row(wire: ActivityItemWire) -> Option<ActivityItem> {
    let unread = wire.unread;
    let feed_ts = wire.feed_ts;
    let key = wire.key;
    let item = match wire.item {
        ActivityPayloadWire::Mention { message } => ActivityItem {
            kind: ActivityKind::Mention,
            unread,
            feed_ts,
            key,
            channel: message.channel.clone(),
            thread_ts: message.thread_ts.clone(),
            ts: message.ts.clone(),
            actor: message.author.clone(),
            reaction: None,
            count: 0,
            message: None,
            reply_users: Vec::new(),
        },
        ActivityPayloadWire::Thread { bundle_info } => {
            let entry = bundle_info.payload.thread_entry?;
            // The row shows the reply at `feed_ts`, the newest from someone else, as Slack's does
            // (`latest_ts` can be your own reply after it).
            let ts = if feed_ts.as_str().is_empty() {
                entry.latest_ts.clone()
            } else {
                feed_ts.clone()
            };
            ActivityItem {
                kind: ActivityKind::Thread,
                unread,
                feed_ts,
                key,
                channel: entry.channel.clone(),
                thread_ts: Some(entry.thread_ts.clone()),
                ts,
                actor: None,
                reaction: None,
                count: bundle_info.unread_count.max(entry.unread_msg_count),
                message: None,
                reply_users: Vec::new(),
            }
        }
        ActivityPayloadWire::Reaction { message, reaction } => ActivityItem {
            kind: ActivityKind::Reaction,
            unread,
            feed_ts,
            key,
            channel: message.channel.clone(),
            thread_ts: message.thread_ts.clone(),
            ts: message.ts.clone(),
            actor: reaction.user.clone(),
            reaction: Some(ActivityReaction {
                name: reaction.name,
                user: reaction.user,
            }),
            count: 0,
            message: None,
            reply_users: Vec::new(),
        },
        ActivityPayloadWire::Dm { bundle_info } => {
            let latest = bundle_info
                .payload
                .dm_entry
                .and_then(|entry| entry.latest_message);
            let count = bundle_info.unread_count;
            message_row(ActivityKind::Dm, unread, feed_ts, key, latest, count)?
        }
        ActivityPayloadWire::App { bundle_info } => {
            let count = bundle_info.unread_count;
            message_row(
                ActivityKind::App,
                unread,
                feed_ts,
                key,
                bundle_info.payload.message,
                count,
            )?
        }
        ActivityPayloadWire::Channel { bundle_info } => {
            let latest = bundle_info
                .payload
                .channel_entry
                .and_then(|entry| entry.latest_message);
            let count = bundle_info.unread_count;
            message_row(ActivityKind::Channel, unread, feed_ts, key, latest, count)?
        }
        ActivityPayloadWire::Reminder {
            message,
            saved_item,
            channel,
            ts,
        } => {
            let channel = [
                message.channel,
                saved_item
                    .as_ref()
                    .map(|s| s.channel.clone())
                    .unwrap_or_default(),
                saved_item
                    .as_ref()
                    .map(|s| s.item_id.clone())
                    .unwrap_or_default(),
                channel,
            ]
            .into_iter()
            .find(|c| !c.as_str().is_empty())
            .unwrap_or_default();
            let ts = [
                message.ts,
                saved_item.map(|s| s.ts).unwrap_or_default(),
                ts,
                feed_ts.clone(),
            ]
            .into_iter()
            .find(|t| !t.as_str().is_empty())
            .unwrap_or_default();
            ActivityItem {
                kind: ActivityKind::Reminder,
                unread,
                feed_ts,
                key,
                channel,
                thread_ts: message.thread_ts,
                ts,
                actor: message.author,
                reaction: None,
                count: 0,
                message: None,
                reply_users: Vec::new(),
            }
        }
        ActivityPayloadWire::Invitation {
            channel,
            inviter,
            ts,
            message,
            invite,
        } => {
            let channel = [
                channel,
                message.channel,
                invite
                    .as_ref()
                    .map(|i| i.channel.clone())
                    .unwrap_or_default(),
            ]
            .into_iter()
            .find(|c| !c.as_str().is_empty())
            .unwrap_or_default();
            let actor = inviter
                .or(message.author)
                .or_else(|| invite.as_ref().and_then(|i| i.inviter.clone()));
            let ts = [
                ts,
                message.ts,
                invite.map(|i| i.ts).unwrap_or_default(),
                feed_ts.clone(),
            ]
            .into_iter()
            .find(|t| !t.as_str().is_empty())
            .unwrap_or_default();
            ActivityItem {
                kind: ActivityKind::Invitation,
                unread,
                feed_ts,
                key,
                channel,
                thread_ts: message.thread_ts,
                ts,
                actor,
                reaction: None,
                count: 0,
                message: None,
                reply_users: Vec::new(),
            }
        }
        ActivityPayloadWire::Unknown => return None,
    };
    let valid = if item.kind == ActivityKind::Invitation {
        !item.ts.as_str().is_empty() && (!item.channel.as_str().is_empty() || !item.key.is_empty())
    } else {
        !item.channel.as_str().is_empty() && !item.ts.as_str().is_empty()
    };
    valid.then_some(item)
}

/// A `dm` / `bot_dm_bundle` / `channel` row: its entry points at the newest message, which
/// the feed sends as a bare ref (channel + ts) — the body arrives through `messages.list`
/// hydration, so `message` is only set once that lands (or immediately, when Slack someday
/// sends the body inline).
pub(in crate::methods) fn message_row(
    kind: ActivityKind,
    unread: bool,
    feed_ts: Ts,
    key: String,
    message: Option<Message>,
    count: u32,
) -> Option<ActivityItem> {
    let message = message?;
    let mut item = ActivityItem {
        kind,
        unread,
        feed_ts: feed_ts.clone(),
        key,
        channel: message.channel.clone().unwrap_or_default(),
        thread_ts: message.thread_ts.clone(),
        ts: message.ts.clone(),
        actor: message.user.clone(),
        reaction: None,
        count,
        message: None,
        reply_users: Vec::new(),
    };
    let has_body = !message.text.is_empty() || !message.blocks.is_empty();
    if has_body {
        item.message = Some(message);
    }
    // Like Slack's `getMessageFromActivityItem` (`CWeN uU`), bundled rows (`dm`, `bot_dm_bundle`,
    // `channel`) display the message at `feed_ts`, the newest entry from someone else; the bundle's
    // `latest_message` can be your own reply after it. Keep the inline `latest_message` and its
    // `actor` as a fallback so rows never go blank if `messages.list` fails or misses;
    // `hydrate_activity` still requests `feed_ts` whenever `message.ts != item.ts` and overwrites
    // only on a hit.
    if !feed_ts.as_str().is_empty() && feed_ts != item.ts {
        item.ts = feed_ts;
    }
    Some(item)
}

/// Which tab of Slack's Later / Saved view an item belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SavedItemState {
    InProgress,
    Archived,
    Completed,
}

/// State transition sent to `saved.update`'s `mark` parameter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SavedMark {
    Completed,
    Uncompleted,
    Archived,
    Unarchived,
}

impl SavedMark {
    pub fn as_str(self) -> &'static str {
        match self {
            SavedMark::Completed => "completed",
            SavedMark::Uncompleted => "uncompleted",
            SavedMark::Archived => "archived",
            SavedMark::Unarchived => "unarchived",
        }
    }
}

/// One saved item returned by `saved.list` (message hydrated via `messages.list`, or saved file
/// whose file ID is carried in `channel` with an empty `ts`).
#[derive(Debug, Clone, PartialEq)]
pub struct SavedItem {
    /// Channel ID for saved messages, or file ID for saved files (`item_id` on the wire).
    pub channel: ChannelId,
    /// Message timestamp (`ts`); empty for saved files (`item_type = "file"`).
    pub ts: Ts,
    pub state: SavedItemState,
    /// Reminder due time in unix seconds (`None` when unset / `0`).
    pub date_due: Option<u64>,
    /// Creation timestamp in unix seconds.
    pub date_created: Option<u64>,
    /// Message body once hydrated via `messages.list`.
    pub message: Option<Message>,
    /// File metadata once hydrated via `files.info` (for saved files with empty `ts`).
    pub file: Option<File>,
}

#[derive(Deserialize)]
pub(in crate::methods) struct WireSavedItem {
    #[serde(default, deserialize_with = "null_default")]
    pub(in crate::methods) item_id: String,
    #[serde(default, deserialize_with = "null_default")]
    pub(in crate::methods) item_type: String,
    #[serde(default, deserialize_with = "null_default")]
    pub(in crate::methods) ts: String,
    #[serde(default, deserialize_with = "lenient_u64")]
    pub(in crate::methods) date_created: u64,
    #[serde(default, deserialize_with = "lenient_u64")]
    pub(in crate::methods) date_due: u64,
    #[serde(default, deserialize_with = "lenient_u64")]
    pub(in crate::methods) date_completed: u64,
    #[serde(default, deserialize_with = "lenient_bool")]
    pub(in crate::methods) is_archived: bool,
    #[serde(default, deserialize_with = "null_default")]
    pub(in crate::methods) state: String,
    #[serde(default, deserialize_with = "null_default")]
    pub(in crate::methods) todo_state: String,
}

#[derive(Deserialize, Default)]
pub(in crate::methods) struct SavedListWire {
    #[serde(default, deserialize_with = "lenient_vec")]
    pub(in crate::methods) saved_items: Vec<WireSavedItem>,
    #[serde(default, deserialize_with = "lenient_vec")]
    pub(in crate::methods) items: Vec<WireSavedItem>,
}

pub(in crate::methods) fn parse_saved_list(wire: SavedListWire, filter: &str) -> Vec<SavedItem> {
    let raw = if !wire.saved_items.is_empty() {
        wire.saved_items
    } else {
        wire.items
    };
    raw.into_iter()
        .filter(|item| {
            ((item.item_type.is_empty() || item.item_type == "message")
                && !item.item_id.is_empty()
                && !item.ts.is_empty())
                || (item.item_type == "file" && !item.item_id.is_empty())
        })
        .map(|item| {
            let state = if item.is_archived || item.state == "archived" || filter == "archived" {
                SavedItemState::Archived
            } else if item.date_completed > 0
                || item.todo_state == "completed"
                || item.state == "completed"
                || filter == "completed"
            {
                SavedItemState::Completed
            } else {
                SavedItemState::InProgress
            };
            SavedItem {
                channel: ChannelId::from(item.item_id.as_str()),
                ts: if item.item_type == "file" {
                    Ts::new(String::new())
                } else {
                    Ts::new(item.ts)
                },
                state,
                date_due: (item.date_due > 0).then_some(item.date_due),
                date_created: (item.date_created > 0).then_some(item.date_created),
                message: None,
                file: None,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_saved_list_preserves_file_items_alongside_messages() {
        let wire: SavedListWire = serde_json::from_value(serde_json::json!({
            "saved_items": [
                {
                    "item_id": "C01",
                    "item_type": "message",
                    "ts": "1700000001.000100",
                    "date_created": 1700000010,
                    "date_due": 1700003600
                },
                {
                    "item_id": "F04",
                    "item_type": "file",
                    "ts": "",
                    "date_created": 1700000020,
                    "date_due": 1700007200
                },
                {
                    "item_id": "",
                    "item_type": "file",
                    "ts": ""
                },
                {
                    "item_id": "C02",
                    "item_type": "message",
                    "ts": ""
                },
                {
                    "item_id": "X09",
                    "item_type": "unknown_kind",
                    "ts": "1700000009.000100"
                }
            ]
        }))
        .unwrap();

        let parsed = parse_saved_list(wire, "saved");
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].channel.as_str(), "C01");
        assert_eq!(parsed[0].ts.as_str(), "1700000001.000100");
        assert_eq!(parsed[0].date_due, Some(1700003600));
        assert_eq!(parsed[1].channel.as_str(), "F04");
        assert_eq!(parsed[1].ts.as_str(), "");
        assert_eq!(parsed[1].state, SavedItemState::InProgress);
        assert_eq!(parsed[1].date_created, Some(1700000020));
        assert_eq!(parsed[1].date_due, Some(1700007200));
    }

    #[test]
    fn parse_saved_list_forces_empty_ts_for_file_items_even_when_wire_includes_ts() {
        let wire: SavedListWire = serde_json::from_value(serde_json::json!({
            "saved_items": [
                {
                    "item_id": "F09",
                    "item_type": "file",
                    "ts": "1700000099.000100",
                    "date_created": 1700000090
                }
            ]
        }))
        .unwrap();

        let parsed = parse_saved_list(wire, "saved");
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].channel.as_str(), "F09");
        assert_eq!(parsed[0].ts.as_str(), "");
        assert!(parsed[0].file.is_none());
    }

    #[test]
    fn activity_wire_parses_saved_reminder_and_invitation_variants() {
        let feed: ActivityFeedWire = serde_json::from_value(serde_json::json!({
            "items": [
                {
                    "is_unread": true,
                    "feed_ts": "1700000100.000100",
                    "key": "saved_reminder-C01-1700000001.000100",
                    "item": {
                        "type": "saved_reminder",
                        "message": {
                            "channel": "C01",
                            "ts": "1700000001.000100",
                            "author_user_id": "U0ALICE"
                        }
                    }
                },
                {
                    "is_unread": false,
                    "feed_ts": "1700000150.000100",
                    "key": "saved_reminder-C02-1700000002.000100",
                    "item": {
                        "type": "saved_reminder",
                        "saved_item": {
                            "item_id": "C02",
                            "ts": "1700000002.000100"
                        }
                    }
                },
                {
                    "is_unread": true,
                    "feed_ts": "1700000200.000100",
                    "key": "internal_channel_invite-C03-1700000200.000100",
                    "item": {
                        "type": "internal_channel_invite",
                        "channel_id": "C03",
                        "inviter_user_id": "U0BOB"
                    }
                },
                {
                    "is_unread": true,
                    "feed_ts": "1700000300.000100",
                    "key": "external_channel_invite-I04-1700000300.000100",
                    "item": {
                        "type": "external_channel_invite",
                        "invite": {
                            "channel_id": "C0EXT",
                            "sender_id": "U0PARTNER"
                        }
                    }
                },
                {
                    "is_unread": true,
                    "feed_ts": "1700000400.000100",
                    "key": "external_dm_invite-I05-1700000400.000100",
                    "item": {
                        "type": "external_dm_invite",
                        "actor_user_id": "U0EXTDM"
                    }
                }
            ]
        }))
        .expect("parse activity feed wire");

        let rows: Vec<ActivityItem> = feed.items.into_iter().filter_map(row).collect();
        assert_eq!(rows.len(), 5);

        assert_eq!(rows[0].kind, ActivityKind::Reminder);
        assert_eq!(rows[0].channel, ChannelId::from("C01"));
        assert_eq!(rows[0].ts, Ts::from("1700000001.000100"));
        assert_eq!(rows[0].actor, Some(UserId::from("U0ALICE")));

        assert_eq!(rows[1].kind, ActivityKind::Reminder);
        assert_eq!(rows[1].channel, ChannelId::from("C02"));
        assert_eq!(rows[1].ts, Ts::from("1700000002.000100"));

        assert_eq!(rows[2].kind, ActivityKind::Invitation);
        assert_eq!(rows[2].channel, ChannelId::from("C03"));
        assert_eq!(rows[2].ts, Ts::from("1700000200.000100"));
        assert_eq!(rows[2].actor, Some(UserId::from("U0BOB")));

        assert_eq!(rows[3].kind, ActivityKind::Invitation);
        assert_eq!(rows[3].channel, ChannelId::from("C0EXT"));
        assert_eq!(rows[3].ts, Ts::from("1700000300.000100"));
        assert_eq!(rows[3].actor, Some(UserId::from("U0PARTNER")));

        assert_eq!(rows[4].kind, ActivityKind::Invitation);
        assert_eq!(rows[4].channel.as_str(), "");
        assert_eq!(rows[4].ts, Ts::from("1700000400.000100"));
        assert_eq!(rows[4].actor, Some(UserId::from("U0EXTDM")));
        assert_eq!(rows[4].entry().kind, "external_dm_invite");

        assert_eq!(ActivityKind::Reminder.type_name(), "saved_reminder");
        assert_eq!(
            ActivityKind::Invitation.type_name(),
            "internal_channel_invite"
        );
        assert!(ACTIVITY_TYPES.contains("saved_reminder"));
        assert!(ACTIVITY_TYPES.contains("internal_channel_invite"));
        assert!(ACTIVITY_TYPES.contains("external_channel_invite"));
        assert!(ACTIVITY_TYPES.contains("external_dm_invite"));

        // Invitation rows with empty ts OR missing both channel and key must be dropped.
        let invalid_feed: ActivityFeedWire = serde_json::from_value(serde_json::json!({
            "items": [
                {
                    "id": "inv-no-ts",
                    "feed_ts": "",
                    "item": {
                        "type": "external_dm_invite",
                        "actor_user_id": "U0EXTDM"
                    }
                },
                {
                    "id": "",
                    "feed_ts": "1700000500.000100",
                    "item": {
                        "type": "external_dm_invite",
                        "actor_user_id": "U0EXTDM"
                    }
                }
            ]
        }))
        .expect("parse invalid invitation feed");
        let invalid_rows: Vec<ActivityItem> =
            invalid_feed.items.into_iter().filter_map(row).collect();
        assert!(
            invalid_rows.is_empty(),
            "invitations lacking ts or both channel+key must be dropped, got {invalid_rows:?}"
        );
    }

    #[test]
    fn activity_wire_types_tolerate_explicit_json_nulls() {
        let item: ActivityItemWire = serde_json::from_value(serde_json::json!({
            "is_unread": null,
            "feed_ts": null,
            "key": null,
            "item": null
        }))
        .expect("ActivityItemWire with explicit nulls");
        assert!(!item.unread);
        assert_eq!(item.feed_ts.as_str(), "");
        assert_eq!(item.key, "");
        assert!(matches!(item.item, ActivityPayloadWire::Unknown));

        let mention: ActivityPayloadWire = serde_json::from_value(serde_json::json!({
            "type": "at_user",
            "message": null
        }))
        .expect("Mention with null message");
        assert!(matches!(mention, ActivityPayloadWire::Mention { .. }));

        let thread: ActivityPayloadWire = serde_json::from_value(serde_json::json!({
            "type": "thread_v2",
            "bundle_info": null
        }))
        .expect("Thread with null bundle_info");
        assert!(matches!(thread, ActivityPayloadWire::Thread { .. }));

        let reaction: ActivityPayloadWire = serde_json::from_value(serde_json::json!({
            "type": "message_reaction",
            "message": { "channel": null, "ts": null, "author_user_id": null, "thread_ts": null },
            "reaction": { "name": null, "user": null }
        }))
        .expect("Reaction with null fields");
        assert!(matches!(
            reaction,
            ActivityPayloadWire::Reaction {
                ref message,
                ref reaction,
            } if message.channel.as_str().is_empty()
                && message.ts.as_str().is_empty()
                && reaction.name.is_empty()
        ));

        let dm: ActivityPayloadWire = serde_json::from_value(serde_json::json!({
            "type": "dm",
            "bundle_info": null
        }))
        .expect("Dm with null bundle_info");
        assert!(matches!(dm, ActivityPayloadWire::Dm { .. }));

        let app: ActivityPayloadWire = serde_json::from_value(serde_json::json!({
            "type": "bot_dm_bundle",
            "bundle_info": null
        }))
        .expect("App with null bundle_info");
        assert!(matches!(app, ActivityPayloadWire::App { .. }));

        let channel: ActivityPayloadWire = serde_json::from_value(serde_json::json!({
            "type": "channel",
            "bundle_info": null
        }))
        .expect("Channel with null bundle_info");
        assert!(matches!(channel, ActivityPayloadWire::Channel { .. }));

        let reminder: ActivityPayloadWire = serde_json::from_value(serde_json::json!({
            "type": "saved_reminder",
            "message": null,
            "saved_item": null,
            "channel": null,
            "ts": null
        }))
        .expect("Reminder with null fields");
        assert!(matches!(reminder, ActivityPayloadWire::Reminder { .. }));

        let invite: ActivityPayloadWire = serde_json::from_value(serde_json::json!({
            "type": "internal_channel_invite",
            "channel": null,
            "inviter_user_id": null,
            "ts": null,
            "message": null,
            "invite": null
        }))
        .expect("Invitation with null fields");
        assert!(matches!(invite, ActivityPayloadWire::Invitation { .. }));

        let entry: ActivityThreadEntryWire = serde_json::from_value(serde_json::json!({
            "channel_id": null,
            "thread_ts": null,
            "latest_ts": null,
            "unread_msg_count": null
        }))
        .expect("ActivityThreadEntryWire with null fields");
        assert_eq!(entry.channel.as_str(), "");
        assert_eq!(entry.thread_ts.as_str(), "");
        assert_eq!(entry.latest_ts.as_str(), "");
        assert_eq!(entry.unread_msg_count, 0);

        let react: ActivityReactionWire = serde_json::from_value(serde_json::json!({
            "name": null,
            "user": null
        }))
        .expect("ActivityReactionWire with null fields");
        assert_eq!(react.name, "");
        assert!(react.user.is_none());
    }
}
