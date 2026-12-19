//! Conversation listing, DM tabs, channel sections, pins, bookmarks, and role assignments.

use serde::Deserialize;
use serde_json::{Map, Value};

use crate::client::Params;
use crate::de::{lenient_vec, null_default, or_default};
use crate::types::{
    ChannelId, ChannelSection, Conversation, ConversationKind, File, Latest, Message, SectionKind,
    Ts, UserId,
};

/// Filters for `conversations.list`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ListOpts {
    /// Kinds to list; empty means Slack's default (public channels).
    pub kinds: Vec<ConversationKind>,
    pub exclude_archived: bool,
    /// Page size (Slack max 999, default 100).
    pub limit: Option<u32>,
}

/// `users.channelSections.create`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct SectionCreated {
    #[serde(default)]
    pub channel_section_id: String,
}

/// `pins.list`: a conversation's pinned messages and files, oldest pin first.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct PinsList {
    #[serde(default, deserialize_with = "lenient_vec")]
    pub items: Vec<PinnedItem>,
}

/// One `pins.list` item: a pinned message or file.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct PinnedItem {
    /// `message` or `file`.
    #[serde(rename = "type", default, deserialize_with = "or_default")]
    pub kind: Option<String>,
    /// When it was pinned; unix seconds.
    #[serde(default, deserialize_with = "or_default")]
    pub created: Option<i64>,
    #[serde(default)]
    pub created_by: Option<UserId>,
    #[serde(default, deserialize_with = "or_default")]
    pub message: Option<Message>,
    #[serde(default, deserialize_with = "or_default")]
    pub file: Option<File>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// `bookmarks.list`: a conversation's bookmarks (links, folders, shortcuts), bar order.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct BookmarksList {
    #[serde(default, deserialize_with = "lenient_vec")]
    pub bookmarks: Vec<ChannelBookmark>,
}

/// One channel bookmark. Folders carry no `link`; entries inside a folder carry its id in
/// `parent_id` (the empty string at the top level).
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct ChannelBookmark {
    #[serde(default, deserialize_with = "or_default")]
    pub id: String,
    #[serde(default)]
    pub channel_id: ChannelId,
    #[serde(default, deserialize_with = "or_default")]
    pub title: String,
    #[serde(default)]
    pub link: Option<String>,
    /// Bookmark icon tag, e.g. `:clap:`.
    #[serde(default)]
    pub emoji: Option<String>,
    #[serde(default)]
    pub icon_url: Option<String>,
    /// `link`, `folder`, ...
    #[serde(rename = "type", default, deserialize_with = "or_default")]
    pub kind: Option<String>,
    #[serde(default, deserialize_with = "or_default")]
    pub parent_id: Option<String>,
    #[serde(default, deserialize_with = "or_default")]
    pub entity_id: Option<String>,
    /// Unix seconds.
    #[serde(default, deserialize_with = "or_default")]
    pub date_created: Option<i64>,
    #[serde(default)]
    pub last_updated_by_user_id: Option<UserId>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Deserialize)]
pub(in crate::methods) struct ChannelWire {
    pub(in crate::methods) channel: Conversation,
}

#[derive(Deserialize)]
pub(in crate::methods) struct ChannelsWire {
    #[serde(default, deserialize_with = "lenient_vec")]
    pub(in crate::methods) channels: Vec<Conversation>,
}

/// `conversations.members` returns bare member ids.
#[derive(Deserialize)]
pub(in crate::methods) struct MemberIdsWire {
    #[serde(default, deserialize_with = "lenient_vec")]
    pub(in crate::methods) members: Vec<UserId>,
}

/// `admin.roles.entity.listAssignments`: who holds which role on one entity.
#[derive(Deserialize)]
pub(in crate::methods) struct RoleAssignmentsWire {
    #[serde(default, deserialize_with = "lenient_vec")]
    pub(in crate::methods) role_assignments: Vec<RoleAssignmentWire>,
}

#[derive(Deserialize)]
pub(in crate::methods) struct RoleAssignmentWire {
    #[serde(default, deserialize_with = "null_default")]
    pub(in crate::methods) role_id: String,
    #[serde(default, deserialize_with = "lenient_vec")]
    pub(in crate::methods) users: Vec<UserId>,
}

/// Slack's channel-manager role, as its client reads it from
/// `admin.roles.entity.listAssignments`.
pub(in crate::methods) const CHANNEL_MANAGER_ROLE: &str = "Rl0A";

/// `client.dms` answers one DMs-tab row per conversation: the `channel` object with the
/// row's bare `latest` duplicated beside it.
#[derive(Deserialize)]
pub(in crate::methods) struct DmWire {
    #[serde(default)]
    pub(in crate::methods) id: ChannelId,
    #[serde(default, deserialize_with = "or_default")]
    pub(in crate::methods) latest: Option<Ts>,
    #[serde(default, deserialize_with = "or_default")]
    pub(in crate::methods) channel: Option<Conversation>,
}

impl DmWire {
    /// The row's conversation: the nested object when Slack sent one, else the bare minimum
    /// (`id` + `latest`) the row carries on its own. `is_mpim` reflects which array (`ims` vs
    /// `mpims`) the row arrived in so bare or partial rows keep their conversation kind.
    pub(in crate::methods) fn into_conversation(self, is_mpim: bool) -> Conversation {
        let latest = self.latest.map(Latest::Ts);
        let mut conversation = match self.channel {
            Some(mut conversation) => {
                if conversation.id.as_str().is_empty() {
                    conversation.id = self.id;
                }
                if conversation.latest.is_none() {
                    conversation.latest = latest;
                }
                conversation
            }
            None => Conversation {
                id: self.id,
                latest,
                ..Default::default()
            },
        };
        if is_mpim {
            conversation.is_mpim = true;
        } else if !conversation.is_mpim {
            conversation.is_im = true;
        }
        conversation
    }
}

#[derive(Deserialize)]
pub(in crate::methods) struct DmsWire {
    #[serde(default, deserialize_with = "lenient_vec")]
    pub(in crate::methods) ims: Vec<DmWire>,
    #[serde(default, deserialize_with = "lenient_vec")]
    pub(in crate::methods) mpims: Vec<DmWire>,
}

#[derive(Deserialize)]
pub(in crate::methods) struct ChannelSectionsWire {
    /// Pagination cursor, top-level on this method; empty string on the last page.
    #[serde(default, deserialize_with = "or_default")]
    pub(in crate::methods) cursor: Option<String>,
    #[serde(default, deserialize_with = "lenient_vec")]
    pub(in crate::methods) channel_sections: Vec<SectionWire>,
}

#[derive(Deserialize)]
pub(in crate::methods) struct SectionWire {
    #[serde(default, deserialize_with = "or_default")]
    pub(in crate::methods) channel_section_id: String,
    #[serde(default, deserialize_with = "or_default")]
    pub(in crate::methods) name: String,
    #[serde(rename = "type", default, deserialize_with = "or_default")]
    pub(in crate::methods) kind: Option<SectionKind>,
    #[serde(default, deserialize_with = "or_default")]
    pub(in crate::methods) emoji: String,
    /// The next section in display order; empty string when this is the last one.
    #[serde(default, deserialize_with = "or_default")]
    pub(in crate::methods) next_channel_section_id: String,
    #[serde(default, deserialize_with = "or_default")]
    pub(in crate::methods) channel_ids_page: IdsPageWire,
}

#[derive(Default, Deserialize)]
pub(in crate::methods) struct IdsPageWire {
    #[serde(default, deserialize_with = "or_default")]
    pub(in crate::methods) channel_ids: Vec<ChannelId>,
}

impl From<SectionWire> for ChannelSection {
    fn from(wire: SectionWire) -> Self {
        Self {
            id: wire.channel_section_id,
            name: wire.name,
            kind: wire.kind.unwrap_or(SectionKind::Standard),
            emoji: wire.emoji,
            next_id: (!wire.next_channel_section_id.is_empty())
                .then_some(wire.next_channel_section_id),
            channel_ids: wire.channel_ids_page.channel_ids,
        }
    }
}

/// Add one page's `section` to `sections`. Later pages repeat a section to carry more of its
/// channel ids, so a known id gains the ids it lacks instead of a second entry.
pub(in crate::methods) fn merge_section(
    sections: &mut Vec<ChannelSection>,
    section: ChannelSection,
) {
    match sections.iter_mut().find(|known| known.id == section.id) {
        Some(known) => {
            for id in section.channel_ids {
                if !known.channel_ids.contains(&id) {
                    known.channel_ids.push(id);
                }
            }
        }
        None => sections.push(section),
    }
}

pub(in crate::methods) fn kind_wire(kind: ConversationKind) -> &'static str {
    match kind {
        ConversationKind::PublicChannel => "public_channel",
        ConversationKind::PrivateChannel => "private_channel",
        ConversationKind::Im => "im",
        ConversationKind::Mpim => "mpim",
    }
}

/// The shared `types`/`exclude_archived`/`limit`/`cursor` params of the conversation listing
/// methods (`conversations.list`, `users.conversations`).
pub(in crate::methods) fn listing_params(opts: &ListOpts, cursor: Option<String>) -> Params {
    let mut params = Vec::new();
    if !opts.kinds.is_empty() {
        let kinds: Vec<_> = opts.kinds.iter().copied().map(kind_wire).collect();
        params.push(("types", kinds.join(",")));
    }
    if opts.exclude_archived {
        params.push(("exclude_archived", "true".to_owned()));
    }
    if let Some(limit) = opts.limit {
        params.push(("limit", limit.to_string()));
    }
    if let Some(cursor) = cursor {
        params.push(("cursor", cursor));
    }
    params
}

/// Response of `conversations.teamConnections`: connected, pending, and previous organizations
/// for a Slack Connect channel (`docs/research/api-channels.md`).
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct TeamConnectionsResponse {
    #[serde(default, deserialize_with = "lenient_vec")]
    pub connections: Vec<crate::types::Team>,
    #[serde(default, deserialize_with = "lenient_vec")]
    pub pending_connections: Vec<crate::types::Team>,
    #[serde(default, deserialize_with = "lenient_vec")]
    pub previous_connections: Vec<crate::types::Team>,
}

/// Response of `conversations.listPrefs`: channel posting/threading/broadcast permissions.
#[derive(Debug, Deserialize)]
pub(crate) struct ChannelPrefsResponse {
    #[serde(default)]
    pub(crate) prefs: crate::types::ChannelPrefs,
}

/// Response of `conversations.inviteShared` (`docs/research/api-channels.md`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct SharedInviteSent {
    #[serde(default, deserialize_with = "null_default")]
    pub invite_id: String,
    #[serde(default, deserialize_with = "null_default")]
    pub is_legacy_shared_channel: bool,
}

/// Response of `conversations.acceptSharedInvite` (`docs/research/api-channels.md`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct SharedInviteAccepted {
    #[serde(default, deserialize_with = "null_default")]
    pub implicit_approval: bool,
    #[serde(default)]
    pub channel_id: Option<ChannelId>,
    #[serde(default, deserialize_with = "null_default")]
    pub invite_id: String,
}

/// One Slack Connect channel invitation returned by `conversations.listConnectInvites`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConnectInvite {
    pub id: String,
    /// `"incoming"` or `"outgoing"`.
    pub direction: String,
    /// e.g. `"accepted"`, `"pending"`, `"revoked"`, `"expired"`.
    pub status: String,
    pub channel_id: Option<ChannelId>,
    pub channel_name: Option<String>,
    pub is_private: bool,
    pub recipient_email: Option<String>,
    pub inviting_team_name: Option<String>,
    pub date_created: i64,
}

pub(in crate::methods) fn parse_connect_invites(raw: &serde_json::Value) -> Vec<ConnectInvite> {
    let arr = raw["invites"]
        .as_array()
        .or_else(|| raw["connect_invites"].as_array());
    let Some(items) = arr else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            let invite = item.get("invite").unwrap_or(item);
            let id = invite["id"]
                .as_str()
                .or_else(|| item["id"].as_str())?
                .to_owned();
            if id.is_empty() {
                return None;
            }
            let direction = item["direction"]
                .as_str()
                .or_else(|| invite["direction"].as_str())
                .unwrap_or_default()
                .to_owned();
            let status = item["status"]
                .as_str()
                .or_else(|| invite["status"].as_str())
                .unwrap_or_default()
                .to_owned();
            let channel = item.get("channel").unwrap_or(&serde_json::Value::Null);
            let channel_id = channel["id"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(ChannelId::from);
            let channel_name = channel["name"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let is_private = channel["is_private"].as_bool().unwrap_or(false);
            let recipient_email = invite["recipient_email"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let inviting_team_name = invite["inviting_team"]["name"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let date_created = invite["date_created"].as_i64().unwrap_or(0);
            Some(ConnectInvite {
                id,
                direction,
                status,
                channel_id,
                channel_name,
                is_private,
                recipient_email,
                inviting_team_name,
                date_created,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn role_assignments_wire_tolerates_explicit_json_nulls() {
        let outer_null: RoleAssignmentsWire = serde_json::from_value(serde_json::json!({
            "role_assignments": null
        }))
        .expect("RoleAssignmentsWire with null role_assignments");
        assert!(outer_null.role_assignments.is_empty());

        let inner_null: RoleAssignmentsWire = serde_json::from_value(serde_json::json!({
            "role_assignments": [
                { "role_id": null, "users": null },
                { "role_id": "Rl0A", "users": ["U1", null] }
            ]
        }))
        .expect("RoleAssignmentsWire with null inner fields");
        assert_eq!(inner_null.role_assignments.len(), 2);
        assert_eq!(inner_null.role_assignments[0].role_id, "");
        assert!(inner_null.role_assignments[0].users.is_empty());
        assert_eq!(inner_null.role_assignments[1].role_id, "Rl0A");
        assert_eq!(
            inner_null.role_assignments[1].users,
            vec![UserId::from("U1")]
        );
    }
}
