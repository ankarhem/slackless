//! Conversations: public/private channels, DMs (IMs) and group DMs (MPIMs).

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value};

use crate::de::{lenient_i64, null_default, ok_or_none, or_default};
use crate::ids::{ChannelId, FileId, TeamId, Ts, UserId};
use crate::macros::string_enum;
use crate::message::Message;

const FLAG_IS_CHANNEL: u32 = 1 << 0;
const FLAG_IS_GROUP: u32 = 1 << 1;
const FLAG_IS_IM: u32 = 1 << 2;
const FLAG_IS_MPIM: u32 = 1 << 3;
const FLAG_IS_PRIVATE: u32 = 1 << 4;
const FLAG_IS_ARCHIVED: u32 = 1 << 5;
const FLAG_IS_GENERAL: u32 = 1 << 6;
const FLAG_IS_MEMBER: u32 = 1 << 7;
const FLAG_IS_OPEN: u32 = 1 << 8;
const FLAG_IS_SHARED: u32 = 1 << 9;
const FLAG_IS_EXT_SHARED: u32 = 1 << 10;
const FLAG_IS_ORG_SHARED: u32 = 1 << 11;
const FLAG_IS_ORG_DEFAULT: u32 = 1 << 12;
const FLAG_IS_ORG_MANDATORY: u32 = 1 << 13;
const FLAG_SHARED_TEAM_IDS: u32 = 1 << 14;
const FLAG_CONNECTED_TEAM_IDS: u32 = 1 << 15;
const FLAG_CONNECTED_LIMITED_TEAM_IDS: u32 = 1 << 16;
const FLAG_PENDING_CONNECTED_TEAM_IDS: u32 = 1 << 17;
const FLAG_INTERNAL_TEAM_IDS: u32 = 1 << 18;

/// Tracks which `is_*` boolean keys and Slack Connect `*_team_ids` arrays were explicitly present
/// when deserializing a [`Conversation`] from JSON so [`Conversation::merge`] can distinguish an
/// explicit `false` or `[]` (e.g. unarchiving, leaving, or disconnecting Slack Connect teams) from
/// an omitted or `null` key.
///
/// Equality ignores wire-presence metadata so programmatic and deserialized [`Conversation`]
/// values with identical fields compare equal.
#[doc(hidden)]
#[derive(Debug, Clone, Copy, Default)]
pub struct PresentFlags(u32);

impl PresentFlags {
    #[inline]
    fn contains(self, bit: u32) -> bool {
        (self.0 & bit) != 0
    }

    #[inline]
    fn insert(&mut self, bit: u32) {
        self.0 |= bit;
    }

    #[inline]
    fn unpack_bool(&mut self, opt: Option<bool>, bit: u32) -> bool {
        if let Some(v) = opt {
            self.insert(bit);
            v
        } else {
            false
        }
    }

    #[inline]
    fn unpack_vec<T>(&mut self, opt: Option<Vec<T>>, bit: u32) -> Vec<T> {
        if let Some(v) = opt {
            self.insert(bit);
            v
        } else {
            Vec::new()
        }
    }
}

impl PartialEq for PresentFlags {
    fn eq(&self, _other: &Self) -> bool {
        true
    }
}

impl Eq for PresentFlags {}

/// A conversation object (`conversations.info/list/view`, `client.userBoot.channels/ims`,
/// `channel_created`, ...). Which flags are present depends on the endpoint and conversation
/// kind, so missing flags read as `false`.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Conversation {
    pub id: ChannelId,
    /// Absent for IMs.
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub name_normalized: Option<String>,
    #[serde(default)]
    pub is_channel: bool,
    #[serde(default)]
    pub is_group: bool,
    #[serde(default)]
    pub is_im: bool,
    #[serde(default)]
    pub is_mpim: bool,
    #[serde(default)]
    pub is_private: bool,
    #[serde(default)]
    pub is_archived: bool,
    #[serde(default)]
    pub is_general: bool,
    #[serde(default)]
    pub is_member: bool,
    #[serde(default)]
    pub is_open: bool,
    #[serde(default)]
    pub is_shared: bool,
    #[serde(default)]
    pub is_ext_shared: bool,
    #[serde(default)]
    pub is_org_shared: bool,
    #[serde(default)]
    pub is_org_default: bool,
    #[serde(default)]
    pub is_org_mandatory: bool,
    #[serde(default)]
    pub topic: Option<TopicPurpose>,
    #[serde(default)]
    pub purpose: Option<TopicPurpose>,
    /// The other party of an IM.
    #[serde(default)]
    pub user: Option<UserId>,
    #[serde(default)]
    pub latest: Option<Latest>,
    #[serde(default)]
    pub last_read: Option<Ts>,
    #[serde(default)]
    pub unread_count: Option<u32>,
    #[serde(default)]
    pub unread_count_display: Option<u32>,
    #[serde(default)]
    pub num_members: Option<u32>,
    #[serde(default)]
    pub members: Vec<UserId>,
    #[serde(default)]
    pub creator: Option<UserId>,
    /// Unix seconds.
    #[serde(default)]
    pub created: Option<i64>,
    /// Last metadata change; unix millis in most responses.
    #[serde(default)]
    pub updated: Option<i64>,
    #[serde(default)]
    pub context_team_id: Option<TeamId>,
    /// Hosting/owning organization team ID for a Slack Connect channel (`F-COLLAB-798`, `828`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation_host_id: Option<TeamId>,
    /// Enterprise Grid organization ID, if this conversation belongs to an Enterprise Grid org.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enterprise_id: Option<TeamId>,
    /// All team IDs sharing this conversation (Slack Connect and Enterprise Grid org-shared).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub shared_team_ids: Vec<TeamId>,
    /// External team IDs connected to this channel via Slack Connect.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub connected_team_ids: Vec<TeamId>,
    /// External team IDs with limited posting/invite permissions in this Slack Connect channel.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub connected_limited_team_ids: Vec<TeamId>,
    /// External team IDs with pending invitations to this Slack Connect channel.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending_connected_team_ids: Vec<TeamId>,
    /// Internal workspaces sharing an Enterprise Grid org-wide channel.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub internal_team_ids: Vec<TeamId>,
    /// IM sidebar priority.
    #[serde(default)]
    pub priority: Option<f64>,
    /// The conversation's `properties` object: tab configuration and the channel canvas.
    #[serde(default)]
    pub properties: Option<ConversationProperties>,
    /// Fields this crate does not model, preserved verbatim.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
    /// Bitmask of `is_*` flags explicitly present in the deserialized JSON payload.
    #[doc(hidden)]
    #[serde(skip)]
    pub present_flags: PresentFlags,
}

#[derive(Deserialize)]
struct ConversationWire {
    id: ChannelId,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    name_normalized: Option<String>,
    #[serde(default)]
    is_channel: Option<bool>,
    #[serde(default)]
    is_group: Option<bool>,
    #[serde(default)]
    is_im: Option<bool>,
    #[serde(default)]
    is_mpim: Option<bool>,
    #[serde(default)]
    is_private: Option<bool>,
    #[serde(default)]
    is_archived: Option<bool>,
    #[serde(default)]
    is_general: Option<bool>,
    #[serde(default)]
    is_member: Option<bool>,
    #[serde(default)]
    is_open: Option<bool>,
    #[serde(default)]
    is_shared: Option<bool>,
    #[serde(default)]
    is_ext_shared: Option<bool>,
    #[serde(default)]
    is_org_shared: Option<bool>,
    #[serde(default)]
    is_org_default: Option<bool>,
    #[serde(default)]
    is_org_mandatory: Option<bool>,
    #[serde(default)]
    topic: Option<TopicPurpose>,
    #[serde(default)]
    purpose: Option<TopicPurpose>,
    #[serde(default)]
    user: Option<UserId>,
    #[serde(default, deserialize_with = "ok_or_none")]
    latest: Option<Latest>,
    #[serde(default)]
    last_read: Option<Ts>,
    #[serde(default)]
    unread_count: Option<u32>,
    #[serde(default)]
    unread_count_display: Option<u32>,
    #[serde(default)]
    num_members: Option<u32>,
    #[serde(default, deserialize_with = "null_default")]
    members: Vec<UserId>,
    #[serde(default)]
    creator: Option<UserId>,
    #[serde(default, deserialize_with = "lenient_i64")]
    created: Option<i64>,
    #[serde(default, deserialize_with = "lenient_i64")]
    updated: Option<i64>,
    #[serde(default)]
    context_team_id: Option<TeamId>,
    #[serde(default)]
    conversation_host_id: Option<TeamId>,
    #[serde(default)]
    enterprise_id: Option<TeamId>,
    #[serde(default)]
    shared_team_ids: Option<Vec<TeamId>>,
    #[serde(default)]
    connected_team_ids: Option<Vec<TeamId>>,
    #[serde(default)]
    connected_limited_team_ids: Option<Vec<TeamId>>,
    #[serde(default)]
    pending_connected_team_ids: Option<Vec<TeamId>>,
    #[serde(default)]
    internal_team_ids: Option<Vec<TeamId>>,
    #[serde(default)]
    priority: Option<f64>,
    #[serde(default)]
    properties: Option<ConversationProperties>,
    #[serde(flatten)]
    extra: Map<String, Value>,
}

impl<'de> Deserialize<'de> for Conversation {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let w = ConversationWire::deserialize(deserializer)?;
        let mut present_flags = PresentFlags::default();
        let is_channel = present_flags.unpack_bool(w.is_channel, FLAG_IS_CHANNEL);
        let is_group = present_flags.unpack_bool(w.is_group, FLAG_IS_GROUP);
        let is_im = present_flags.unpack_bool(w.is_im, FLAG_IS_IM);
        let is_mpim = present_flags.unpack_bool(w.is_mpim, FLAG_IS_MPIM);
        let is_private = present_flags.unpack_bool(w.is_private, FLAG_IS_PRIVATE);
        let is_archived = present_flags.unpack_bool(w.is_archived, FLAG_IS_ARCHIVED);
        let is_general = present_flags.unpack_bool(w.is_general, FLAG_IS_GENERAL);
        let is_member = present_flags.unpack_bool(w.is_member, FLAG_IS_MEMBER);
        let is_open = present_flags.unpack_bool(w.is_open, FLAG_IS_OPEN);
        let is_shared = present_flags.unpack_bool(w.is_shared, FLAG_IS_SHARED);
        let is_ext_shared = present_flags.unpack_bool(w.is_ext_shared, FLAG_IS_EXT_SHARED);
        let is_org_shared = present_flags.unpack_bool(w.is_org_shared, FLAG_IS_ORG_SHARED);
        let is_org_default = present_flags.unpack_bool(w.is_org_default, FLAG_IS_ORG_DEFAULT);
        let is_org_mandatory = present_flags.unpack_bool(w.is_org_mandatory, FLAG_IS_ORG_MANDATORY);
        let shared_team_ids = present_flags.unpack_vec(w.shared_team_ids, FLAG_SHARED_TEAM_IDS);
        let connected_team_ids =
            present_flags.unpack_vec(w.connected_team_ids, FLAG_CONNECTED_TEAM_IDS);
        let connected_limited_team_ids = present_flags.unpack_vec(
            w.connected_limited_team_ids,
            FLAG_CONNECTED_LIMITED_TEAM_IDS,
        );
        let pending_connected_team_ids = present_flags.unpack_vec(
            w.pending_connected_team_ids,
            FLAG_PENDING_CONNECTED_TEAM_IDS,
        );
        let internal_team_ids =
            present_flags.unpack_vec(w.internal_team_ids, FLAG_INTERNAL_TEAM_IDS);

        Ok(Self {
            id: w.id,
            name: w.name,
            name_normalized: w.name_normalized,
            is_channel,
            is_group,
            is_im,
            is_mpim,
            is_private,
            is_archived,
            is_general,
            is_member,
            is_open,
            is_shared,
            is_ext_shared,
            is_org_shared,
            is_org_default,
            is_org_mandatory,
            topic: w.topic,
            purpose: w.purpose,
            user: w.user,
            latest: w.latest,
            last_read: w.last_read,
            unread_count: w.unread_count,
            unread_count_display: w.unread_count_display,
            num_members: w.num_members,
            members: w.members,
            creator: w.creator,
            created: w.created,
            updated: w.updated,
            context_team_id: w.context_team_id,
            conversation_host_id: w.conversation_host_id.filter(|id| !id.as_str().is_empty()),
            enterprise_id: w.enterprise_id.filter(|id| !id.as_str().is_empty()),
            shared_team_ids,
            connected_team_ids,
            connected_limited_team_ids,
            pending_connected_team_ids,
            internal_team_ids,
            priority: w.priority,
            properties: w.properties,
            extra: w.extra,
            present_flags,
        })
    }
}

/// The four conversation kinds the UI distinguishes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ConversationKind {
    PublicChannel,
    PrivateChannel,
    Im,
    Mpim,
}

impl Conversation {
    pub fn kind(&self) -> ConversationKind {
        if self.is_im {
            ConversationKind::Im
        } else if self.is_mpim {
            ConversationKind::Mpim
        } else if self.is_private || self.is_group {
            ConversationKind::PrivateChannel
        } else {
            ConversationKind::PublicChannel
        }
    }

    /// True when this conversation is shared externally via Slack Connect (`is_ext_shared` or
    /// carrying external `connected_team_ids` / `connected_limited_team_ids`).
    pub fn is_external_connect(&self) -> bool {
        self.is_ext_shared
            || !self.connected_team_ids.is_empty()
            || !self.connected_limited_team_ids.is_empty()
    }

    /// The hosting/owning organization team ID of this conversation: explicit
    /// `conversation_host_id` (falling back to any legacy `extra["conversation_host_id"]`), else
    /// `context_team_id`.
    pub fn host_team_id(&self) -> Option<TeamId> {
        self.conversation_host_id
            .as_ref()
            .filter(|id| !id.as_str().is_empty())
            .cloned()
            .or_else(|| {
                self.extra
                    .get("conversation_host_id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(TeamId::from)
            })
            .or_else(|| {
                self.context_team_id
                    .as_ref()
                    .filter(|id| !id.as_str().is_empty())
                    .cloned()
            })
    }

    /// External team IDs participating in this conversation, preserving Slack order
    /// (`shared_team_ids`, `connected_team_ids`, `connected_limited_team_ids`, plus legacy
    /// `extra` arrays), deduplicated and excluding `own_team`.
    pub fn external_team_ids(&self, own_team: Option<&TeamId>) -> Vec<TeamId> {
        let mut out = Vec::new();
        let mut push_unique = |id: &TeamId| {
            if id.as_str().is_empty() || own_team.is_some_and(|own| own == id) {
                return;
            }
            if !out.contains(id) {
                out.push(id.clone());
            }
        };
        for id in self
            .shared_team_ids
            .iter()
            .chain(&self.connected_team_ids)
            .chain(&self.connected_limited_team_ids)
        {
            push_unique(id);
        }
        for key in [
            "shared_team_ids",
            "connected_team_ids",
            "connected_limited_team_ids",
        ] {
            if let Some(arr) = self.extra.get(key).and_then(Value::as_array) {
                for raw in arr.iter().filter_map(Value::as_str) {
                    push_unique(&TeamId::from(raw));
                }
            }
        }
        out
    }

    /// Whether `team_id` has limited external permissions (`connected_limited_team_ids`).
    pub fn is_limited_external_team(&self, team_id: &TeamId) -> bool {
        self.connected_limited_team_ids.contains(team_id)
            || self
                .extra
                .get("connected_limited_team_ids")
                .and_then(Value::as_array)
                .is_some_and(|arr| arr.iter().any(|v| v.as_str() == Some(team_id.as_str())))
    }

    /// Overlays a fresher copy from Slack on this stored one. Endpoints return partial
    /// conversation objects (`client.userBoot` IMs carry unread counts that
    /// `conversations.info` omits; only `conversations.info` carries `num_members`), so a
    /// field moves only when the fresh copy actually carries it: `Option`s when `Some`,
    /// `members` when non-empty, and boolean flags whenever JSON explicitly provided them
    /// (including `false`, so unarchiving/leaving/closing clears a stored `true`) or when a
    /// programmatically constructed `fresh` sets a flag to `true`.
    pub fn merge(&mut self, fresh: &Conversation) {
        macro_rules! carried {
            ($($field:ident),* $(,)?) => {$(
                if fresh.$field.is_some() {
                    self.$field = fresh.$field.clone();
                }
            )*};
        }
        carried!(
            name,
            name_normalized,
            topic,
            purpose,
            user,
            last_read,
            unread_count,
            unread_count_display,
            num_members,
            creator,
            created,
            updated,
            context_team_id,
            conversation_host_id,
            enterprise_id,
            priority,
            properties,
        );
        if let Some(fresh_latest) = &fresh.latest {
            let should_replace = match &self.latest {
                None => true,
                Some(existing) => {
                    fresh_latest.ts() > existing.ts()
                        || (fresh_latest.ts() == existing.ts()
                            && matches!(
                                (existing, fresh_latest),
                                (Latest::Ts(_), Latest::Message(_))
                            ))
                }
            };
            if should_replace {
                self.latest = Some(fresh_latest.clone());
            }
        }
        macro_rules! flagged {
            ($(($field:ident, $bit:ident)),* $(,)?) => {$(
                if fresh.present_flags.contains($bit) {
                    self.$field = fresh.$field;
                    self.present_flags.insert($bit);
                } else if fresh.$field {
                    self.$field = true;
                }
            )*};
        }
        flagged!(
            (is_channel, FLAG_IS_CHANNEL),
            (is_group, FLAG_IS_GROUP),
            (is_im, FLAG_IS_IM),
            (is_mpim, FLAG_IS_MPIM),
            (is_private, FLAG_IS_PRIVATE),
            (is_archived, FLAG_IS_ARCHIVED),
            (is_general, FLAG_IS_GENERAL),
            (is_member, FLAG_IS_MEMBER),
            (is_open, FLAG_IS_OPEN),
            (is_shared, FLAG_IS_SHARED),
            (is_ext_shared, FLAG_IS_EXT_SHARED),
            (is_org_shared, FLAG_IS_ORG_SHARED),
            (is_org_default, FLAG_IS_ORG_DEFAULT),
            (is_org_mandatory, FLAG_IS_ORG_MANDATORY),
        );
        if !fresh.members.is_empty() {
            self.members = fresh.members.clone();
        }
        macro_rules! carried_vec {
            ($(($field:ident, $bit:ident)),* $(,)?) => {$(
                if fresh.present_flags.contains($bit) {
                    self.$field = fresh.$field.clone();
                    self.present_flags.insert($bit);
                } else if !fresh.$field.is_empty() {
                    self.$field = fresh.$field.clone();
                }
            )*};
        }
        carried_vec!(
            (shared_team_ids, FLAG_SHARED_TEAM_IDS),
            (connected_team_ids, FLAG_CONNECTED_TEAM_IDS),
            (connected_limited_team_ids, FLAG_CONNECTED_LIMITED_TEAM_IDS),
            (pending_connected_team_ids, FLAG_PENDING_CONNECTED_TEAM_IDS),
            (internal_team_ids, FLAG_INTERNAL_TEAM_IDS),
        );
        for (key, value) in &fresh.extra {
            self.extra.insert(key.clone(), value.clone());
        }
    }
}

/// `properties`: per-conversation settings. `tabs` drives the conversation tab row and
/// `canvas` identifies the channel canvas; other keys (`posting_restricted_to`, the legacy
/// `tabz`, ...) are preserved verbatim.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ConversationProperties {
    /// The tab row's configuration, in display order after the implicit Messages tab.
    #[serde(default, deserialize_with = "null_default")]
    pub tabs: Vec<ConversationTabSpec>,
    /// Present once the conversation has a canvas (even one disabled as a tab).
    #[serde(default)]
    pub canvas: Option<ChannelCanvas>,
    /// Keys this crate does not model, preserved verbatim.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// A posting/threading permission rule returned in `conversations.listPrefs`
/// (`who_can_post`, `can_thread`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelPermissionRule {
    /// Role codes allowed (e.g. `["ra"]`, `["admin"]`, `["owner"]`, `["creator"]`).
    #[serde(rename = "type", default, deserialize_with = "or_default")]
    pub types: Vec<String>,
    /// Specific user IDs allowed.
    #[serde(default, deserialize_with = "or_default")]
    pub user: Vec<UserId>,
}

/// Per-channel permissions and feature flags returned by `conversations.listPrefs`
/// (`docs/research/api-channels.md`). Uses lenient deserialization so drifted Slack field
/// types never fail decoding.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ChannelPrefs {
    #[serde(default, deserialize_with = "or_default")]
    pub can_huddle: Option<bool>,
    #[serde(default, deserialize_with = "or_default")]
    pub can_upload_files: Option<bool>,
    #[serde(default, deserialize_with = "or_default")]
    pub enable_at_channel: Option<bool>,
    #[serde(default, deserialize_with = "or_default")]
    pub who_can_post: Option<ChannelPermissionRule>,
    #[serde(default, deserialize_with = "or_default")]
    pub can_thread: Option<ChannelPermissionRule>,
    #[serde(default, deserialize_with = "or_default")]
    pub canvas_share_status: Option<String>,
    #[serde(default, deserialize_with = "or_default")]
    pub list_share_status: Option<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

string_enum! {
    /// `properties.tabs[].type`.
    pub enum ConversationTabKind {
        Files = "files",
        /// The channel's bookmarks entry; Slack renders it as the "Pins" tab.
        Bookmarks = "bookmarks",
        ChannelCanvas = "channel_canvas",
        /// A folder of bookmarks, shown under its own label.
        Folder = "folder",
        /// A Slack List tab (not supported by the UI yet).
        List = "list",
    }
}

/// One entry of `properties.tabs`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ConversationTabSpec {
    #[serde(rename = "type", default)]
    pub kind: Option<ConversationTabKind>,
    /// Tab label; the empty string means "the type's default label".
    #[serde(default)]
    pub label: Option<String>,
    /// Stable tab id (`"files"`, a bookmark id for folders, ...).
    #[serde(default)]
    pub id: Option<String>,
    /// A disabled `channel_canvas` tab hides the canvas without deleting it.
    #[serde(default, deserialize_with = "null_default")]
    pub is_disabled: bool,
    /// Type-specific payload (a folder tab's `folder_bookmark_id`).
    #[serde(default)]
    pub data: Option<TabData>,
    /// Fields this crate does not model, preserved verbatim.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// `properties.tabs[].data`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TabData {
    /// The folder bookmark whose entries a `folder` tab lists.
    #[serde(default)]
    pub folder_bookmark_id: Option<String>,
    /// File id (`F…`) backing a `list` or `canvas` tab.
    #[serde(default)]
    pub file_id: Option<String>,
    /// Alternate list id key observed on some `list` tabs.
    #[serde(default)]
    pub list_id: Option<String>,
    /// Fields this crate does not model, preserved verbatim.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// `properties.canvas`: the conversation's canvas, once one exists.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ChannelCanvas {
    /// The canvas document's file id (`F...`), the id every `canvases.*` method takes.
    #[serde(default)]
    pub file_id: Option<FileId>,
    #[serde(default, deserialize_with = "null_default")]
    pub is_empty: bool,
    #[serde(default)]
    pub quip_thread_id: Option<String>,
    #[serde(default, deserialize_with = "null_default")]
    pub is_migrated: bool,
    /// Fields this crate does not model, preserved verbatim.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// `topic` / `purpose`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TopicPurpose {
    #[serde(default, deserialize_with = "null_default")]
    pub value: String,
    /// Empty string when unset.
    #[serde(default)]
    pub creator: Option<UserId>,
    #[serde(default, deserialize_with = "lenient_i64")]
    pub last_set: Option<i64>,
}

/// `latest` is a bare ts in boot/counts payloads and a full message in `conversations.info/view`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Latest {
    Ts(Ts),
    Message(Box<Message>),
}

impl Latest {
    pub fn ts(&self) -> &Ts {
        match self {
            Latest::Ts(ts) => ts,
            Latest::Message(m) => &m.ts,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ids::UserId;

    #[test]
    fn merge_takes_carried_fields_and_keeps_absent_ones() {
        let stored = Conversation {
            id: ChannelId::from("C1"),
            name: Some("general".into()),
            is_channel: true,
            is_member: true,
            unread_count_display: Some(7),
            priority: Some(0.5),
            topic: Some(TopicPurpose {
                value: "kept".into(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let fresh = Conversation {
            id: ChannelId::from("C1"),
            num_members: Some(42),
            is_channel: true,
            // Omitted by the endpoint that produced `fresh`:
            name: None,
            is_member: false,
            unread_count_display: None,
            priority: None,
            topic: None,
            ..Default::default()
        };

        let mut merged = stored;
        merged.merge(&fresh);

        assert_eq!(merged.num_members, Some(42), "newly carried fields land");
        assert_eq!(merged.name.as_deref(), Some("general"));
        assert_eq!(merged.unread_count_display, Some(7));
        assert_eq!(merged.priority, Some(0.5));
        assert_eq!(
            merged.topic.as_ref().map(|t| t.value.as_str()),
            Some("kept")
        );
        assert!(
            merged.is_member,
            "an omitted flag must not erase a stored true"
        );
    }

    #[test]
    fn merge_replaces_carried_values_and_flags_turning_true() {
        let mut merged = Conversation {
            id: ChannelId::from("C1"),
            name: Some("old".into()),
            is_archived: false,
            members: Vec::new(),
            ..Default::default()
        };
        merged.merge(&Conversation {
            id: ChannelId::from("C1"),
            name: Some("renamed".into()),
            is_archived: true,
            members: vec![UserId::from("U1"), UserId::from("U2")],
            ..Default::default()
        });

        assert_eq!(merged.name.as_deref(), Some("renamed"));
        assert!(merged.is_archived);
        assert_eq!(merged.members.len(), 2);
    }

    /// The recorded `properties` of live conversations: default tabs, a disabled canvas tab,
    /// a folder tab and a canvas reference must all parse typed while other keys survive.
    #[test]
    fn parses_recorded_properties_tabs_and_canvas() {
        let json = serde_json::json!({
            "id": "C1",
            "properties": {
                "tabs": [
                    {"type": "folder", "label": "Bookmarks", "id": "Ct1",
                     "data": {"folder_bookmark_id": "Bk1"}},
                    {"type": "bookmarks", "label": "", "id": "bookmarks"},
                    {"type": "files", "label": "", "id": "files"},
                    {"type": "channel_canvas", "label": "Canvas", "id": "channel_canvas",
                     "is_disabled": true},
                    {"type": "brand_new_2027", "label": "??"}
                ],
                "canvas": {"file_id": "F06M7CVHPJP", "is_empty": true,
                           "quip_thread_id": "Q1", "is_migrated": true},
                "tabz": [{"type": "files"}],
                "posting_restricted_to": {"type": ["ra"]}
            }
        });
        let conversation: Conversation = serde_json::from_value(json).expect("parses");
        let properties = conversation.properties.expect("properties");

        let tabs = &properties.tabs;
        assert_eq!(tabs.len(), 5, "every entry parses");
        assert_eq!(tabs[0].kind, Some(ConversationTabKind::Folder));
        assert_eq!(
            tabs[0]
                .data
                .as_ref()
                .and_then(|d| d.folder_bookmark_id.as_deref()),
            Some("Bk1"),
            "a folder tab carries its folder bookmark id"
        );
        assert_eq!(tabs[1].kind, Some(ConversationTabKind::Bookmarks));
        assert_eq!(tabs[2].kind, Some(ConversationTabKind::Files));
        let canvas_tab = &tabs[3];
        assert_eq!(canvas_tab.kind, Some(ConversationTabKind::ChannelCanvas));
        assert!(
            canvas_tab.is_disabled,
            "a disabled canvas tab stays parseable"
        );
        assert_eq!(
            tabs[4].kind,
            Some(ConversationTabKind::Other("brand_new_2027".into())),
            "an unknown tab type lands in the catch-all"
        );
        assert_eq!(
            properties.canvas.as_ref().and_then(|c| c.file_id.as_ref()),
            Some(&FileId::from("F06M7CVHPJP"))
        );
        assert!(
            properties.extra.contains_key("tabz")
                && properties.extra.contains_key("posting_restricted_to"),
            "unmodeled property keys survive verbatim"
        );
        assert!(!conversation.extra.contains_key("properties"));
    }

    #[test]
    fn merge_carries_properties_only_when_present() {
        let stored = Conversation {
            id: ChannelId::from("C1"),
            properties: Some(ConversationProperties {
                tabs: vec![ConversationTabSpec {
                    kind: Some(ConversationTabKind::Files),
                    ..Default::default()
                }],
                ..Default::default()
            }),
            ..Default::default()
        };
        // A response without `properties` (e.g. `client.userBoot` IMs) must not erase it.
        let mut merged = stored.clone();
        merged.merge(&Conversation {
            id: ChannelId::from("C1"),
            ..Default::default()
        });
        assert_eq!(merged.properties, stored.properties);

        // A response with `properties` replaces the stored copy wholesale.
        let fresh = ConversationProperties {
            canvas: Some(ChannelCanvas {
                file_id: Some(FileId::from("F2")),
                ..Default::default()
            }),
            ..Default::default()
        };
        merged.merge(&Conversation {
            id: ChannelId::from("C1"),
            properties: Some(fresh.clone()),
            ..Default::default()
        });
        assert_eq!(merged.properties, Some(fresh));
    }

    #[test]
    fn kind_resolves_overlapping_flags_by_precedence() {
        let im = Conversation {
            is_im: true,
            is_mpim: true,
            is_private: true,
            is_group: true,
            is_channel: true,
            ..Default::default()
        };
        assert_eq!(im.kind(), ConversationKind::Im);

        let mpim = Conversation {
            is_mpim: true,
            is_private: true,
            is_group: true,
            is_channel: true,
            ..Default::default()
        };
        assert_eq!(mpim.kind(), ConversationKind::Mpim);

        let private_channel = Conversation {
            is_private: true,
            is_channel: true,
            ..Default::default()
        };
        assert_eq!(private_channel.kind(), ConversationKind::PrivateChannel);

        let legacy_group = Conversation {
            is_group: true,
            ..Default::default()
        };
        assert_eq!(legacy_group.kind(), ConversationKind::PrivateChannel);

        let public_channel = Conversation {
            is_channel: true,
            ..Default::default()
        };
        assert_eq!(public_channel.kind(), ConversationKind::PublicChannel);
        assert_eq!(
            Conversation::default().kind(),
            ConversationKind::PublicChannel
        );
    }

    #[test]
    fn merge_preserves_members_on_empty_fresh_and_overlays_extra_keys() {
        let mut stored = Conversation {
            id: ChannelId::from("C1"),
            members: vec![UserId::from("U1"), UserId::from("U2")],
            extra: Map::from_iter([
                ("kept".to_owned(), serde_json::json!(1)),
                ("overwritten".to_owned(), serde_json::json!("old")),
            ]),
            ..Default::default()
        };
        let fresh = Conversation {
            id: ChannelId::from("C1"),
            members: Vec::new(),
            extra: Map::from_iter([
                ("overwritten".to_owned(), serde_json::json!("new")),
                ("added".to_owned(), serde_json::json!(true)),
            ]),
            ..Default::default()
        };

        stored.merge(&fresh);
        assert_eq!(
            stored.members,
            vec![UserId::from("U1"), UserId::from("U2")],
            "empty fresh members must not erase stored members"
        );
        assert_eq!(stored.extra.get("kept"), Some(&serde_json::json!(1)));
        assert_eq!(
            stored.extra.get("overwritten"),
            Some(&serde_json::json!("new"))
        );
        assert_eq!(stored.extra.get("added"), Some(&serde_json::json!(true)));
    }

    #[test]
    fn latest_parses_bare_ts_numeric_ts_full_message_and_empty_object() {
        let bare: Conversation = serde_json::from_value(serde_json::json!({
            "id": "C1",
            "latest": "1700000000.000100"
        }))
        .unwrap();
        assert_eq!(bare.latest, Some(Latest::Ts(Ts::from("1700000000.000100"))));
        assert_eq!(
            bare.latest.as_ref().unwrap().ts().as_str(),
            "1700000000.000100"
        );

        let numeric: Conversation = serde_json::from_value(serde_json::json!({
            "id": "C1",
            "latest": 1700000000
        }))
        .unwrap();
        assert_eq!(numeric.latest, Some(Latest::Ts(Ts::from("1700000000"))));

        let full_msg: Conversation = serde_json::from_value(serde_json::json!({
            "id": "C1",
            "latest": {
                "type": "message",
                "ts": "1700000000.000200",
                "user": "U1",
                "text": "hello"
            }
        }))
        .unwrap();
        match full_msg.latest.as_ref().unwrap() {
            Latest::Message(m) => {
                assert_eq!(m.ts.as_str(), "1700000000.000200");
                assert_eq!(m.text, "hello");
            }
            other => panic!("expected Latest::Message, got {other:?}"),
        }
        assert_eq!(
            full_msg.latest.as_ref().unwrap().ts().as_str(),
            "1700000000.000200"
        );

        let empty_obj: Conversation = serde_json::from_value(serde_json::json!({
            "id": "C1",
            "latest": {}
        }))
        .unwrap();
        assert_eq!(empty_obj.latest, None);
    }

    /// Each `is_*` flag Slack sends as `false` clears the stored `true`, and only that one: every
    /// flag's presence is tracked on its own.
    #[test]
    fn merge_clears_exactly_the_flag_slack_sent_false() {
        type Flag = (&'static str, fn(&Conversation) -> bool);
        let flags: [Flag; 14] = [
            ("is_channel", |c: &Conversation| c.is_channel),
            ("is_group", |c: &Conversation| c.is_group),
            ("is_im", |c: &Conversation| c.is_im),
            ("is_mpim", |c: &Conversation| c.is_mpim),
            ("is_private", |c: &Conversation| c.is_private),
            ("is_archived", |c: &Conversation| c.is_archived),
            ("is_general", |c: &Conversation| c.is_general),
            ("is_member", |c: &Conversation| c.is_member),
            ("is_open", |c: &Conversation| c.is_open),
            ("is_shared", |c: &Conversation| c.is_shared),
            ("is_ext_shared", |c: &Conversation| c.is_ext_shared),
            ("is_org_shared", |c: &Conversation| c.is_org_shared),
            ("is_org_default", |c: &Conversation| c.is_org_default),
            ("is_org_mandatory", |c: &Conversation| c.is_org_mandatory),
        ];
        let with = |set: &mut dyn Iterator<Item = (&str, bool)>| -> Conversation {
            let mut json = serde_json::Map::new();
            json.insert("id".into(), "C1".into());
            for (key, value) in set {
                json.insert(key.into(), value.into());
            }
            serde_json::from_value(json.into()).expect("conversation")
        };
        for (sent, _) in flags {
            let mut stored = with(&mut flags.iter().map(|&(key, _)| (key, true)));
            stored.merge(&with(&mut std::iter::once((sent, false))));
            for (key, read) in flags {
                assert_eq!(read(&stored), key != sent, "{sent} sent false: {key}");
            }
        }
    }

    /// The host organization is Slack's `conversation_host_id`, else the legacy extra key, else
    /// `context_team_id`, and an empty id never counts; a team is limited when listed in
    /// `connected_limited_team_ids`, the legacy extra copy included.
    #[test]
    fn host_and_limited_teams_read_every_field_slack_uses() {
        let team = |id: &str| Some(TeamId::from(id));
        for (host, extra, context, expected) in [
            (team("T1"), None, team("T3"), team("T1")),
            (team(""), Some("T2"), team("T3"), team("T2")),
            (team(""), Some(""), team("T3"), team("T3")),
            (None, None, team(""), None),
        ] {
            let mut conversation = Conversation {
                conversation_host_id: host.clone(),
                context_team_id: context,
                ..Default::default()
            };
            if let Some(extra) = extra {
                conversation
                    .extra
                    .insert("conversation_host_id".into(), extra.into());
            }
            assert_eq!(conversation.host_team_id(), expected, "{host:?} {extra:?}");
        }

        let mut legacy = Conversation::default();
        legacy.extra.insert(
            "connected_limited_team_ids".into(),
            serde_json::json!(["T9"]),
        );
        assert!(legacy.is_limited_external_team(&TeamId::from("T9")));
        assert!(!legacy.is_limited_external_team(&TeamId::from("T8")));
    }

    #[test]
    fn merge_clears_flags_when_explicitly_false_in_json_and_preserves_omitted() {
        let mut stored: Conversation = serde_json::from_value(serde_json::json!({
            "id": "C1",
            "name": "ops",
            "is_channel": true,
            "is_archived": true,
            "is_member": true,
            "is_open": true
        }))
        .unwrap();

        // Unarchived + left channel, while `is_channel` and `is_open` are omitted (and `is_open`
        // null in another payload): explicit `false` must clear the stored `true`, while omitted
        // and `null` flags must preserve the stored `true`.
        let fresh: Conversation = serde_json::from_value(serde_json::json!({
            "id": "C1",
            "is_archived": false,
            "is_member": false,
            "is_open": null
        }))
        .unwrap();

        stored.merge(&fresh);
        assert!(
            !stored.is_archived,
            "explicit is_archived:false must clear true"
        );
        assert!(
            !stored.is_member,
            "explicit is_member:false must clear true"
        );
        assert!(stored.is_channel, "omitted is_channel must remain true");
        assert!(stored.is_open, "null is_open must remain true");

        // Closing a DM via explicit `is_open: false`.
        let closed: Conversation = serde_json::from_value(serde_json::json!({
            "id": "C1",
            "is_open": false
        }))
        .unwrap();
        stored.merge(&closed);
        assert!(!stored.is_open, "explicit is_open:false must clear true");
        assert!(stored.is_channel, "omitted is_channel still preserved");

        // Deserialized and programmatic conversations with equal public fields compare equal.
        let programmatic = Conversation {
            id: ChannelId::from("C1"),
            name: Some("ops".into()),
            is_channel: true,
            ..Default::default()
        };
        assert_eq!(stored, programmatic);
    }

    #[test]
    fn any_one_connect_signal_marks_a_conversation_external() {
        let partner = || vec![TeamId::from("T0PARTNER")];
        for (conversation, external) in [
            (Conversation::default(), false),
            (
                Conversation {
                    is_ext_shared: true,
                    ..Default::default()
                },
                true,
            ),
            (
                Conversation {
                    connected_team_ids: partner(),
                    ..Default::default()
                },
                true,
            ),
            (
                Conversation {
                    connected_limited_team_ids: partner(),
                    ..Default::default()
                },
                true,
            ),
        ] {
            assert_eq!(
                conversation.is_external_connect(),
                external,
                "{conversation:?}"
            );
        }
    }

    #[test]
    fn slack_connect_fields_deserialize_merge_and_compute_helpers() {
        let mut stored: Conversation = serde_json::from_value(serde_json::json!({
            "id": "C0CONNECT",
            "name": "partner-ops",
            "is_channel": true,
            "is_ext_shared": true,
            "is_org_shared": true,
            "is_org_default": true,
            "is_org_mandatory": false,
            "context_team_id": "T0ACME",
            "conversation_host_id": "T0KLARNA",
            "enterprise_id": "E0ENT",
            "shared_team_ids": ["T0ACME", "T0KLARNA"],
            "connected_team_ids": ["T0KLARNA", "T0ZETA"],
            "connected_limited_team_ids": ["T0ZETA"],
            "pending_connected_team_ids": ["T0PEND"],
            "internal_team_ids": ["T0ACME"]
        }))
        .unwrap();

        assert!(stored.is_external_connect());
        assert!(stored.is_org_default);
        assert!(!stored.is_org_mandatory);
        assert_eq!(stored.host_team_id(), Some(TeamId::from("T0KLARNA")));
        assert_eq!(stored.enterprise_id, Some(TeamId::from("E0ENT")));
        assert!(stored.is_limited_external_team(&TeamId::from("T0ZETA")));
        assert!(!stored.is_limited_external_team(&TeamId::from("T0KLARNA")));

        let ext = stored.external_team_ids(Some(&TeamId::from("T0ACME")));
        assert_eq!(
            ext,
            vec![TeamId::from("T0KLARNA"), TeamId::from("T0ZETA")],
            "external_team_ids should deduplicate and exclude own team"
        );

        // Merging a minimal update without the team arrays must preserve existing Slack Connect
        // metadata, while an explicit `is_org_mandatory: true` updates the flag.
        let patch: Conversation = serde_json::from_value(serde_json::json!({
            "id": "C0CONNECT",
            "is_org_mandatory": true
        }))
        .unwrap();
        stored.merge(&patch);
        assert!(stored.is_org_mandatory);
        assert!(stored.is_ext_shared);
        assert_eq!(stored.host_team_id(), Some(TeamId::from("T0KLARNA")));
        assert_eq!(
            stored.pending_connected_team_ids,
            vec![TeamId::from("T0PEND")]
        );
    }

    #[test]
    fn merge_never_regresses_latest_and_upgrades_equal_ts_to_message() {
        let newer_msg = Message {
            ts: Ts::from("1700000200.000100"),
            text: "newer".into(),
            ..Default::default()
        };
        let older_msg = Message {
            ts: Ts::from("1700000100.000100"),
            text: "older".into(),
            ..Default::default()
        };

        // 1. Stale `fresh.latest` with older ts must never regress stored `latest`.
        let mut conv = Conversation {
            id: ChannelId::from("C1"),
            latest: Some(Latest::Message(Box::new(newer_msg.clone()))),
            ..Default::default()
        };
        let stale = Conversation {
            id: ChannelId::from("C1"),
            latest: Some(Latest::Message(Box::new(older_msg))),
            ..Default::default()
        };
        conv.merge(&stale);
        assert_eq!(
            conv.latest,
            Some(Latest::Message(Box::new(newer_msg.clone())))
        );

        // 2. Equal ts bare `Latest::Ts` must not downgrade a stored `Latest::Message`.
        let bare_same = Conversation {
            id: ChannelId::from("C1"),
            latest: Some(Latest::Ts(Ts::from("1700000200.000100"))),
            ..Default::default()
        };
        conv.merge(&bare_same);
        assert_eq!(
            conv.latest,
            Some(Latest::Message(Box::new(newer_msg.clone())))
        );

        // 3. Equal ts `Latest::Message` upgrades a stored bare `Latest::Ts`.
        let mut bare_stored = Conversation {
            id: ChannelId::from("C1"),
            latest: Some(Latest::Ts(Ts::from("1700000200.000100"))),
            ..Default::default()
        };
        let rich_same = Conversation {
            id: ChannelId::from("C1"),
            latest: Some(Latest::Message(Box::new(newer_msg.clone()))),
            ..Default::default()
        };
        bare_stored.merge(&rich_same);
        assert_eq!(
            bare_stored.latest,
            Some(Latest::Message(Box::new(newer_msg)))
        );

        // 4. Strictly newer `fresh.latest` advances stored `latest`.
        let newest = Conversation {
            id: ChannelId::from("C1"),
            latest: Some(Latest::Ts(Ts::from("1700000300.000100"))),
            ..Default::default()
        };
        bare_stored.merge(&newest);
        assert_eq!(
            bare_stored.latest,
            Some(Latest::Ts(Ts::from("1700000300.000100")))
        );
    }

    #[test]
    fn merge_clears_explicitly_emptied_slack_connect_team_arrays_and_preserves_omitted() {
        let mut stored: Conversation = serde_json::from_value(serde_json::json!({
            "id": "C1",
            "name": "partner-ops",
            "is_channel": true,
            "is_ext_shared": true,
            "shared_team_ids": ["T0OWN", "T0EXT"],
            "connected_team_ids": ["T0EXT"],
            "connected_limited_team_ids": ["T0LIM"],
            "pending_connected_team_ids": ["T0PEND"],
            "internal_team_ids": ["T0OWN"]
        }))
        .expect("stored slack connect channel");
        assert!(stored.is_external_connect());

        // An omitted-key or null patch must preserve all stored Slack Connect arrays.
        let omitted_patch: Conversation = serde_json::from_value(serde_json::json!({
            "id": "C1",
            "name": "partner-ops-renamed",
            "connected_team_ids": null
        }))
        .expect("omitted patch");
        stored.merge(&omitted_patch);
        assert!(stored.is_external_connect());
        assert_eq!(stored.connected_team_ids, vec![TeamId::from("T0EXT")]);
        assert_eq!(
            stored.connected_limited_team_ids,
            vec![TeamId::from("T0LIM")]
        );
        assert_eq!(
            stored.pending_connected_team_ids,
            vec![TeamId::from("T0PEND")]
        );
        assert_eq!(
            stored.shared_team_ids,
            vec![TeamId::from("T0OWN"), TeamId::from("T0EXT")]
        );
        assert_eq!(stored.internal_team_ids, vec![TeamId::from("T0OWN")]);

        // Explicitly empty arrays clear the corresponding fields while omitted arrays stay intact.
        let disconnect_patch: Conversation = serde_json::from_value(serde_json::json!({
            "id": "C1",
            "is_ext_shared": false,
            "connected_team_ids": [],
            "connected_limited_team_ids": [],
            "pending_connected_team_ids": []
        }))
        .expect("disconnect patch");
        stored.merge(&disconnect_patch);
        assert!(!stored.is_ext_shared);
        assert!(stored.connected_team_ids.is_empty());
        assert!(stored.connected_limited_team_ids.is_empty());
        assert!(stored.pending_connected_team_ids.is_empty());
        assert!(
            !stored.is_external_connect(),
            "channel with is_ext_shared=false and emptied connected arrays must no longer be external"
        );
        // Omitted team arrays were untouched.
        assert_eq!(
            stored.shared_team_ids,
            vec![TeamId::from("T0OWN"), TeamId::from("T0EXT")]
        );
        assert_eq!(stored.internal_team_ids, vec![TeamId::from("T0OWN")]);

        // Clearing shared_team_ids and internal_team_ids explicitly also empties them.
        let clear_rest: Conversation = serde_json::from_value(serde_json::json!({
            "id": "C1",
            "shared_team_ids": [],
            "internal_team_ids": []
        }))
        .expect("clear remaining team arrays");
        stored.merge(&clear_rest);
        assert!(stored.shared_team_ids.is_empty());
        assert!(stored.internal_team_ids.is_empty());
    }
}
