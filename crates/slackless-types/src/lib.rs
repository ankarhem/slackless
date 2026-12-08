//! Shared Slack data model for slackless. Pure data + serde; no I/O.
//!
//! Patchability: Slack's web-client API is private and drifts. Every response struct tolerates
//! missing and unknown fields, string enums carry an `Other(String)` catch-all, and tagged JSON
//! (`blocks`, rich text elements, websocket events) carries an `Unknown { r#type, raw }` variant,
//! so new Slack data never fails a parse. URLs and method names live in [`endpoints`].

mod macros;

pub mod conversation;
pub mod de;
pub mod dialog;
pub mod endpoints;
pub mod event;
pub mod file;
pub mod ids;
pub mod message;
pub mod net;
pub mod reaction;
pub mod response;
pub mod rich_text;
pub mod section;
pub mod time;
pub mod user;

pub use conversation::{
    ChannelCanvas, ChannelPermissionRule, ChannelPrefs, Conversation, ConversationKind,
    ConversationProperties, ConversationTabKind, ConversationTabSpec, Latest, TabData,
    TopicPurpose,
};
pub use dialog::{
    LegacyDialog, LegacyDialogElement, LegacyDialogFieldError, LegacyDialogOption,
    LegacyDialogOptionGroup,
};
pub use event::{
    HuddleInviteCancelEvent, HuddleInviteEvent, HuddleRef, HuddleRoom, HuddleRoomEvent,
    MessageEvent, SlackEvent,
};
pub use file::{File, FileMode, TranscriptCue};
pub use ids::{BotId, ChannelId, FileId, TeamId, Ts, UserId, UsergroupId};
pub use message::{
    Attachment, AttachmentAction, AttachmentActionOption, AttachmentActionOptionGroup,
    AttachmentConfirm, AttachmentField, BotProfile, Edited, Message, MessageSubtype,
};
pub use reaction::Reaction;
pub use response::{ApiEnvelope, ApiResponse, Empty, ResponseError, ResponseMetadata};
pub use rich_text::{
    Block, RichTextBlock, RichTextContainer, RichTextDivider, RichTextElement, TextStyle,
};
pub use section::{ChannelSection, SectionKind};
pub use user::{DndStatus, Presence, Profile, Team, User, UserPresence, Usergroup};
