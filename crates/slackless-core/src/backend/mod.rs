//! The seam between the core and Slack's REST API, decomposed into cohesive domain sub-traits
//! composed under [`Backend`].

mod slack_api;
mod slack_api_helpers;

use std::collections::HashMap;
use std::future::Future;

#[cfg(doc)]
use crate::api::SlackApi;
use crate::api::{
    self, ActionContainer, ActivityEntry, ActivityFeed, ActivityFeedFilter,
    AttachmentActionPayload, BlockSuggestionsRequest, ChannelBookmark, ClientCounts, FilesFilter,
    MessageContent, Page, PinnedItem, PostedMessage, ScheduledMessage, ScheduledMessageCreated,
    SectionCreated, ThreadsView, UploadFile, UserBoot,
};
use crate::types::{
    Block, BotId, BotProfile, ChannelId, ChannelSection, Conversation, DndStatus, File, Message,
    Team, TeamId, Ts, User, UserId, UserPresence, Usergroup, UsergroupId,
};

/// `conversations.history` page size the core requests (Slack max 999).
pub(crate) const HISTORY_PAGE_LIMIT: u32 = 200;
/// Single-page `conversations.history` size for [`crate::Command::FetchLatestHistory`].
pub(crate) const UNREADS_HISTORY_LIMIT: u32 = 50;

/// `subscriptions.thread.getView` page size the core requests.
pub(crate) const THREADS_PAGE_LIMIT: u32 = 50;
/// `activity.feed` page size the core requests for the Activity view.
pub(crate) const ACTIVITY_PAGE_LIMIT: u32 = 50;
/// `files.list` page size the core requests for a conversation's Files & links tab.
pub(crate) const FILES_PAGE: u32 = 100;
/// `files.list` page size the core requests for a workspace-wide list (the Files view's
/// row cap: one page, newest first).
pub(crate) const FILES_WORKSPACE_PAGE: u32 = 200;

/// Boot, workspace metadata, counts, emoji, and session revocation calls.
pub trait WorkspaceBackend: Clone + Send + Sync + 'static {
    fn user_boot(&self) -> impl Future<Output = api::Result<UserBoot>> + Send;
    fn counts(&self) -> impl Future<Output = api::Result<ClientCounts>> + Send;
    /// The workspace's user directory (`client.userBoot` carries only the signed-in user).
    fn users(&self) -> impl Future<Output = api::Result<Vec<User>>> + Send;
    /// The user's sidebar sections (`users.channelSections.list`).
    fn channel_sections(&self) -> impl Future<Output = api::Result<Vec<ChannelSection>>> + Send;
    /// The workspace's custom emoji (`emoji.list`).
    fn custom_emoji(&self) -> impl Future<Output = api::Result<HashMap<String, String>>> + Send;
    /// The DMs-tab list (`client.dms`): IMs and MPIMs with per-DM `is_open`, closed DMs
    /// included. Read-only.
    fn dm_list(&self) -> impl Future<Output = api::Result<Vec<Conversation>>> + Send;
    /// The signed-in user's channel memberships (`users.conversations`, public/private,
    /// unarchived, all pages). Read-only.
    fn channel_memberships(&self) -> impl Future<Output = api::Result<Vec<Conversation>>> + Send;
    /// One workspace's record (`team.info`), by team id.
    fn team_info(&self, team: TeamId) -> impl Future<Output = api::Result<Team>> + Send;
    /// Workspace slash command catalog (`client.appCommands`).
    fn app_commands(&self) -> impl Future<Output = api::Result<Vec<api::AppCommand>>> + Send {
        async { Ok(Vec::new()) }
    }
    /// Revoke the workspace token server-side (`auth.revoke`, `F-CORE-009`).
    fn auth_revoke(&self) -> impl Future<Output = api::Result<()>> + Send {
        async { Ok(()) }
    }
}

/// Messaging, history, threads, reactions, activity, drafts, scheduled messages, pins, bookmarks,
/// and Later/Saved calls.
pub trait MessagingBackend: Clone + Send + Sync + 'static {
    /// One page of channel history, newest first, strictly older than `latest` when set.
    fn history_page(
        &self,
        channel: ChannelId,
        latest: Option<Ts>,
        cursor: Option<String>,
    ) -> impl Future<Output = api::Result<Page<Message>>> + Send;
    /// One page of channel history strictly newer than `oldest` (`conversations.history` with
    /// `oldest=` and no `latest`), used for paging forward out of a detached far-back window and
    /// anchoring at channel creation.
    fn history_page_after(
        &self,
        channel: ChannelId,
        oldest: Ts,
        cursor: Option<String>,
    ) -> impl Future<Output = api::Result<Page<Message>>> + Send {
        let _ = (channel, oldest, cursor);
        async {
            Ok(Page {
                items: Vec::new(),
                next_cursor: None,
            })
        }
    }
    /// One page of a thread (`conversations.replies`): the root followed by its replies.
    fn replies_page(
        &self,
        channel: ChannelId,
        thread_ts: Ts,
        cursor: Option<String>,
    ) -> impl Future<Output = api::Result<Page<Message>>> + Send;
    /// The newest message of a conversation (`conversations.history`, limit 1). Read-only.
    fn latest_message(
        &self,
        channel: ChannelId,
    ) -> impl Future<Output = api::Result<Option<Message>>> + Send;
    /// One page of recent history (`conversations.history`, up to `limit` messages, newest first).
    fn recent_history(
        &self,
        channel: ChannelId,
        limit: u32,
    ) -> impl Future<Output = api::Result<Vec<Message>>> + Send;
    /// `broadcast` also posts a thread reply to the channel (`reply_broadcast`). A retry passes
    /// the `client_msg_id` of the message's first attempt so Slack drops a duplicate post; `None`
    /// mints a fresh one.
    fn post_message(
        &self,
        channel: ChannelId,
        content: MessageContent,
        thread_ts: Option<Ts>,
        broadcast: bool,
        client_msg_id: Option<String>,
    ) -> impl Future<Output = api::Result<PostedMessage>> + Send;
    fn update_message(
        &self,
        _channel: ChannelId,
        _ts: Ts,
        _content: MessageContent,
    ) -> impl Future<Output = api::Result<PostedMessage>> + Send {
        async { Ok(PostedMessage::default()) }
    }
    fn delete_message(
        &self,
        _channel: ChannelId,
        _ts: Ts,
    ) -> impl Future<Output = api::Result<()>> + Send {
        async { Ok(()) }
    }
    fn add_reaction(
        &self,
        _channel: ChannelId,
        _ts: Ts,
        _name: String,
    ) -> impl Future<Output = api::Result<()>> + Send {
        async { Ok(()) }
    }
    fn remove_reaction(
        &self,
        _channel: ChannelId,
        _ts: Ts,
        _name: String,
    ) -> impl Future<Output = api::Result<()>> + Send {
        async { Ok(()) }
    }
    /// Run a slash command Slack handles (`chat.command`).
    fn run_command(
        &self,
        _channel: ChannelId,
        _command: String,
        _args: String,
        _thread_ts: Option<Ts>,
        _team: TeamId,
    ) -> impl Future<Output = api::Result<()>> + Send {
        async { Ok(()) }
    }
    /// Run a slash command with optional `app_id` disambiguation (`F-COLLAB-686`) and inline
    /// response parsing (`F-COLLAB-684`). Defaults to delegating to [`Self::run_command`].
    fn run_command_for_app(
        &self,
        channel: ChannelId,
        command: String,
        args: String,
        thread_ts: Option<Ts>,
        team: TeamId,
        _app_id: Option<String>,
    ) -> impl Future<Output = api::Result<api::CommandResponse>> + Send {
        async move {
            self.run_command(channel, command, args, thread_ts, team)
                .await?;
            Ok(api::CommandResponse::default())
        }
    }
    /// Run a slash command with a tracked `client_token` (`chat.command`).
    fn run_command_with_token(
        &self,
        target: (ChannelId, Option<Ts>, TeamId),
        invocation: (String, String, Option<String>),
        _client_token: String,
    ) -> impl Future<Output = api::Result<api::CommandResponse>> + Send {
        let (channel, thread_ts, team) = target;
        let (command, args, app_id) = invocation;
        async move {
            self.run_command_for_app(channel, command, args, thread_ts, team, app_id)
                .await
        }
    }
    /// Dispatch a Block Kit interaction (`blocks.actions`).
    fn block_action(
        &self,
        _bot: BotId,
        _app_id: String,
        _team: TeamId,
        _action: serde_json::Value,
        _container: ActionContainer,
    ) -> impl Future<Output = api::Result<()>> + Send {
        async { Ok(()) }
    }
    /// Dispatch a Block Kit interaction with a tracked `client_token` (`blocks.actions`).
    fn block_action_with_token(
        &self,
        bot: BotId,
        app_id: String,
        team: TeamId,
        action: serde_json::Value,
        container: ActionContainer,
        _client_token: String,
    ) -> impl Future<Output = api::Result<()>> + Send {
        async move {
            self.block_action(bot, app_id, team, action, container)
                .await
        }
    }
    /// Dispatch a legacy interactive attachment action (`chat.attachmentAction`, `F-COLLAB-654`).
    fn attachment_action(
        &self,
        _service_id: BotId,
        _payload: AttachmentActionPayload,
    ) -> impl Future<Output = api::Result<()>> + Send {
        async { Ok(()) }
    }
    /// Dispatch a legacy interactive attachment action with a tracked `client_token`.
    fn attachment_action_with_token(
        &self,
        service_id: BotId,
        payload: AttachmentActionPayload,
        _client_token: String,
    ) -> impl Future<Output = api::Result<()>> + Send {
        async move { self.attachment_action(service_id, payload).await }
    }
    /// The followed threads of the Threads view (`subscriptions.thread.getView`), page one.
    fn threads_view(&self) -> impl Future<Output = api::Result<ThreadsView>> + Send;
    /// One page of the Activity view's feed (`activity.feed`); `cursor = None` fetches page one.
    fn activity_feed(
        &self,
        cursor: Option<String>,
        filter: ActivityFeedFilter,
    ) -> impl Future<Output = api::Result<ActivityFeed>> + Send;
    /// `messages.list`: the bodies of the given (channel, ts) pairs, batched per call.
    fn messages_list(
        &self,
        ids: Vec<(ChannelId, Vec<Ts>)>,
    ) -> impl Future<Output = api::Result<HashMap<ChannelId, Vec<Message>>>> + Send;
    /// `activity.markRead` for feed entries.
    fn activity_mark_read(
        &self,
        entries: Vec<ActivityEntry>,
    ) -> impl Future<Output = api::Result<()>> + Send;
    /// `activity.markUnread` for feed entries.
    fn activity_mark_unread(
        &self,
        entries: Vec<ActivityEntry>,
    ) -> impl Future<Output = api::Result<()>> + Send;
    /// `activity.archive`: clears feed entries (Slack's Activity "Clear").
    fn activity_archive(
        &self,
        entries: Vec<ActivityEntry>,
    ) -> impl Future<Output = api::Result<()>> + Send;
    fn mark_read(&self, channel: ChannelId, ts: Ts)
    -> impl Future<Output = api::Result<()>> + Send;
    /// Move the read cursor of a thread (`subscriptions.thread.mark`).
    fn mark_thread_read(
        &self,
        channel: ChannelId,
        thread_ts: Ts,
        ts: Ts,
    ) -> impl Future<Output = api::Result<()>> + Send;
    /// Mark every conversation and thread read (`users.markAllRead`).
    fn mark_all_read(&self) -> impl Future<Output = api::Result<()>> + Send;
    /// Follow or unfollow a thread (`subscriptions.thread.add` / `.remove`).
    fn set_thread_subscribed(
        &self,
        channel: ChannelId,
        thread_ts: Ts,
        last_read: Ts,
        subscribed: bool,
    ) -> impl Future<Output = api::Result<()>> + Send;
    /// A conversation's pinned items (`pins.list`), oldest pin first. Read-only.
    fn pins(&self, channel: ChannelId)
    -> impl Future<Output = api::Result<Vec<PinnedItem>>> + Send;
    /// Pin (`pins.add`) or unpin (`pins.remove`) the message `ts` in `channel`.
    fn set_pinned(
        &self,
        channel: ChannelId,
        ts: Ts,
        pinned: bool,
    ) -> impl Future<Output = api::Result<()>> + Send;
    /// A conversation's bookmarks (`bookmarks.list`), folders included. Read-only.
    fn bookmarks(
        &self,
        channel: ChannelId,
    ) -> impl Future<Output = api::Result<Vec<ChannelBookmark>>> + Send;
    /// Add a link bookmark to a conversation's bar (`bookmarks.add`).
    fn add_bookmark(
        &self,
        channel: ChannelId,
        title: String,
        url: String,
    ) -> impl Future<Output = api::Result<()>> + Send;
    /// Add a link bookmark inside a folder (`bookmarks.add` with `parent_id`).
    fn add_bookmark_in_folder(
        &self,
        _channel: ChannelId,
        _title: String,
        _url: String,
        _parent_id: String,
    ) -> impl Future<Output = api::Result<()>> + Send {
        async { Ok(()) }
    }
    /// Remove a bookmark (`bookmarks.remove`).
    fn remove_bookmark(
        &self,
        _channel: ChannelId,
        _bookmark_id: String,
    ) -> impl Future<Output = api::Result<()>> + Send {
        async { Ok(()) }
    }
    /// Queue a message for delivery at unix timestamp `post_at` (`chat.scheduleMessage`).
    fn schedule_message(
        &self,
        channel: ChannelId,
        post_at: u64,
        content: MessageContent,
        thread_ts: Option<Ts>,
    ) -> impl Future<Output = api::Result<ScheduledMessageCreated>> + Send;
    /// List pending scheduled messages (`chat.scheduledMessages.list`).
    fn scheduled_messages(&self)
    -> impl Future<Output = api::Result<Vec<ScheduledMessage>>> + Send;
    /// Delete a pending scheduled message (`chat.deleteScheduledMessage`).
    fn delete_scheduled_message(
        &self,
        channel: ChannelId,
        scheduled_message_id: String,
    ) -> impl Future<Output = api::Result<()>> + Send;
    /// Fetch cloud-synced drafts (`drafts.list`).
    fn drafts_list(&self) -> impl Future<Output = api::Result<Vec<api::CloudDraft>>> + Send {
        async { Ok(Vec::new()) }
    }
    /// Create a cloud draft (`drafts.create`), with the conflict token its next write sends.
    fn drafts_create(
        &self,
        _channel: ChannelId,
        _blocks: Vec<Block>,
    ) -> impl Future<Output = api::Result<Option<api::DraftHandle>>> + Send {
        async { Ok(None) }
    }
    /// Create a cloud draft (`drafts.create`), optionally scoped to a thread (`thread_ts`), with
    /// the conflict token its next write sends.
    fn drafts_create_in_thread(
        &self,
        channel: ChannelId,
        thread_ts: Option<Ts>,
        blocks: Vec<Block>,
    ) -> impl Future<Output = api::Result<Option<api::DraftHandle>>> + Send {
        let _ = thread_ts;
        async move { self.drafts_create(channel, blocks).await }
    }
    /// Update an existing cloud draft (`drafts.update`); returns it with its new conflict token.
    fn drafts_update(
        &self,
        draft: api::DraftHandle,
        _channel: ChannelId,
        _blocks: Vec<Block>,
    ) -> impl Future<Output = api::Result<api::DraftHandle>> + Send {
        async { Ok(draft) }
    }
    /// Update an existing cloud draft (`drafts.update`), optionally scoped to a thread
    /// (`thread_ts`); returns it with its new conflict token.
    fn drafts_update_in_thread(
        &self,
        draft: api::DraftHandle,
        channel: ChannelId,
        thread_ts: Option<Ts>,
        blocks: Vec<Block>,
    ) -> impl Future<Output = api::Result<api::DraftHandle>> + Send {
        let _ = thread_ts;
        async move { self.drafts_update(draft, channel, blocks).await }
    }
    /// Delete a cloud draft (`drafts.delete`).
    fn drafts_delete(
        &self,
        _draft: api::DraftHandle,
    ) -> impl Future<Output = api::Result<()>> + Send {
        async { Ok(()) }
    }
    /// Saved-for-Later items (`saved.list`) under `filter` (`"saved"`, `"completed"`, `"archived"`).
    fn saved_list(
        &self,
        _filter: &'static str,
    ) -> impl Future<Output = api::Result<Vec<api::SavedItem>>> + Send {
        async { Ok(Vec::new()) }
    }
    /// Save a message for Later (`saved.add`), optionally with a reminder (`date_due`).
    fn saved_add(
        &self,
        _channel: ChannelId,
        _ts: Ts,
        _date_due: Option<u64>,
    ) -> impl Future<Output = api::Result<()>> + Send {
        async { Ok(()) }
    }
    /// Update a saved item's state (`mark`) and/or reminder (`date_due`).
    fn saved_update(
        &self,
        _channel: ChannelId,
        _ts: Ts,
        _mark: Option<api::SavedMark>,
        _date_due: Option<Option<u64>>,
    ) -> impl Future<Output = api::Result<()>> + Send {
        async { Ok(()) }
    }
    /// Remove a message from Later (`saved.delete`).
    fn saved_delete(
        &self,
        _channel: ChannelId,
        _ts: Ts,
    ) -> impl Future<Output = api::Result<()>> + Send {
        async { Ok(()) }
    }
    /// Clear all completed Later items (`saved.clearCompleted`).
    fn saved_clear_completed(&self) -> impl Future<Output = api::Result<()>> + Send {
        async { Ok(()) }
    }
    /// Save a file for Later (`saved.add` with `item_type=file`, `F-CORE-157`).
    fn save_file(
        &self,
        _file_id: String,
        _date_due: Option<u64>,
    ) -> impl Future<Output = api::Result<()>> + Send {
        async { Ok(()) }
    }
}

/// Conversation lifecycle, sidebar sections, memberships, and conversation tabs calls.
pub trait ChannelsBackend: Clone + Send + Sync + 'static {
    fn conversation_info(
        &self,
        channel: ChannelId,
    ) -> impl Future<Output = api::Result<Conversation>> + Send;
    /// Every member id of a conversation (`conversations.members`, all pages). Read-only.
    fn conversation_members(
        &self,
        channel: ChannelId,
    ) -> impl Future<Output = api::Result<Vec<UserId>>> + Send;
    /// The signed-in user leaves `channel` (`conversations.leave`).
    fn leave_conversation(
        &self,
        channel: ChannelId,
    ) -> impl Future<Output = api::Result<()>> + Send;
    /// The signed-in user joins public `channel` (`conversations.join`).
    fn join_conversation(
        &self,
        channel: ChannelId,
    ) -> impl Future<Output = api::Result<Conversation>> + Send;
    /// Replace `channel`'s topic (`conversations.setTopic`).
    fn set_topic(
        &self,
        channel: ChannelId,
        topic: String,
    ) -> impl Future<Output = api::Result<Conversation>> + Send;
    /// Replace `channel`'s description (`conversations.setPurpose`).
    fn set_purpose(
        &self,
        channel: ChannelId,
        purpose: String,
    ) -> impl Future<Output = api::Result<Conversation>> + Send;
    /// A channel's managers (`admin.roles.entity.listAssignments`). Read-only.
    fn channel_managers(
        &self,
        channel: ChannelId,
    ) -> impl Future<Output = api::Result<Vec<UserId>>> + Send;
    /// Per-channel permissions and feature flags (`conversations.listPrefs`). Read-only.
    fn channel_prefs(
        &self,
        _channel: ChannelId,
    ) -> impl Future<Output = api::Result<slackless_types::ChannelPrefs>> + Send {
        async { Ok(slackless_types::ChannelPrefs::default()) }
    }
    /// Send a Slack Connect channel invitation by email (`conversations.inviteShared`).
    fn invite_shared_channel(
        &self,
        _channel: ChannelId,
        _email: String,
        _external_limited: bool,
    ) -> impl Future<Output = api::Result<api::SharedInviteSent>> + Send {
        async { Ok(api::SharedInviteSent::default()) }
    }
    /// Accept an incoming Slack Connect channel invitation (`conversations.acceptSharedInvite`).
    fn accept_shared_invite(
        &self,
        _invite_id: String,
        _channel_name: String,
        _is_private: bool,
    ) -> impl Future<Output = api::Result<api::SharedInviteAccepted>> + Send {
        async { Ok(api::SharedInviteAccepted::default()) }
    }
    /// List Slack Connect channel invitations (`conversations.listConnectInvites`).
    fn list_connect_invites(
        &self,
        _count: u32,
    ) -> impl Future<Output = api::Result<Vec<api::ConnectInvite>>> + Send {
        async { Ok(Vec::new()) }
    }
    /// Revoke an outgoing Slack Connect channel invitation (`conversations.revokeSharedInvite`).
    fn revoke_shared_invite(
        &self,
        _invite_id: String,
    ) -> impl Future<Output = api::Result<()>> + Send {
        async { Ok(()) }
    }
    /// Open (or find) the DM or group DM with `users` (`conversations.open`).
    fn open_dm(&self, users: Vec<UserId>)
    -> impl Future<Output = api::Result<Conversation>> + Send;
    /// Create a sidebar channel section (`users.channelSections.create`).
    fn create_section(
        &self,
        name: String,
    ) -> impl Future<Output = api::Result<SectionCreated>> + Send;
    /// Rename a sidebar section (`users.channelSections.set`).
    fn rename_section(
        &self,
        section: String,
        name: String,
        emoji: String,
    ) -> impl Future<Output = api::Result<()>> + Send;
    /// Delete a sidebar section (`users.channelSections.delete`).
    fn delete_section(&self, section: String) -> impl Future<Output = api::Result<()>> + Send;
    /// Star or unstar a conversation (`stars.add` / `stars.remove`); Slack then lists it in
    /// the sidebar's Starred section.
    fn set_starred(
        &self,
        channel: ChannelId,
        starred: bool,
    ) -> impl Future<Output = api::Result<()>> + Send;
    /// Move one channel between sections (`users.channelSections.channels.bulkUpdate`).
    fn move_channel(
        &self,
        insert: Option<(String, ChannelId)>,
        remove: Option<(String, ChannelId)>,
    ) -> impl Future<Output = api::Result<()>> + Send;
    /// Create a new public or private channel (`conversations.create`).
    fn create_channel(
        &self,
        name: String,
        is_private: bool,
    ) -> impl Future<Output = api::Result<Conversation>> + Send;
    /// Rename a channel (`conversations.rename`).
    fn rename_channel(
        &self,
        channel: ChannelId,
        name: String,
    ) -> impl Future<Output = api::Result<Conversation>> + Send {
        async move {
            Ok(Conversation {
                id: channel,
                name: Some(name),
                ..Default::default()
            })
        }
    }
    /// Archive a channel (`conversations.archive`).
    fn archive_channel(&self, _channel: ChannelId) -> impl Future<Output = api::Result<()>> + Send {
        async { Ok(()) }
    }
    /// Unarchive a channel (`conversations.unarchive`).
    fn unarchive_channel(
        &self,
        _channel: ChannelId,
    ) -> impl Future<Output = api::Result<()>> + Send {
        async { Ok(()) }
    }
    /// Permanently delete a channel (`admin.conversations.delete`, `F-CORE-053`).
    fn delete_channel(&self, _channel: ChannelId) -> impl Future<Output = api::Result<()>> + Send {
        async { Ok(()) }
    }
    /// Convert a public channel or group DM into a private channel (`conversations.convertToPrivate`).
    fn convert_channel_to_private(
        &self,
        _channel: ChannelId,
    ) -> impl Future<Output = api::Result<Conversation>> + Send {
        async { Err(api::ApiError::Slack("unsupported".to_owned())) }
    }
    /// Invite users to a channel (`conversations.invite`).
    fn invite_to_channel(
        &self,
        channel: ChannelId,
        _users: Vec<UserId>,
    ) -> impl Future<Output = api::Result<Conversation>> + Send {
        async move {
            Ok(Conversation {
                id: channel,
                ..Default::default()
            })
        }
    }
    /// Invite users to a channel with optional `force=true` (`conversations.invite`).
    fn invite_to_channel_force(
        &self,
        channel: ChannelId,
        users: Vec<UserId>,
        _force: bool,
    ) -> impl Future<Output = api::Result<Conversation>> + Send {
        async move { self.invite_to_channel(channel, users).await }
    }
    /// Add a conversation tab (`conversations.addTab`, `F-CORE-061`).
    fn add_conversation_tab(
        &self,
        _channel: ChannelId,
        _tab_type: String,
        _label: Option<String>,
    ) -> impl Future<Output = api::Result<()>> + Send {
        async { Ok(()) }
    }
    /// Remove a conversation tab (`conversations.removeTab`, `F-CORE-061`).
    fn remove_conversation_tab(
        &self,
        _channel: ChannelId,
        _tab_id: String,
    ) -> impl Future<Output = api::Result<()>> + Send {
        async { Ok(()) }
    }
    /// Move a conversation tab (`conversations.moveTab`, `F-CORE-061`).
    fn move_conversation_tab(
        &self,
        _channel: ChannelId,
        _tab_id: String,
        _after: Option<String>,
    ) -> impl Future<Output = api::Result<()>> + Send {
        async { Ok(()) }
    }
}

/// Users, bots, profiles, presence, notification preferences, DND, and usergroups calls.
pub trait UsersBackend: Clone + Send + Sync + 'static {
    /// One user's profile (`users.info`), reaching people `users.list` omits. Read-only.
    fn user_info(&self, user: UserId) -> impl Future<Output = api::Result<User>> + Send;
    /// A bot's profile (`bots.info`), for messages that carry only its id.
    fn bot_info(&self, bot: BotId) -> impl Future<Output = api::Result<BotProfile>> + Send {
        async move {
            Ok(BotProfile {
                id: bot,
                ..Default::default()
            })
        }
    }
    /// A user's current presence (`users.getPresence`). Read-only.
    fn user_presence(&self, user: UserId)
    -> impl Future<Output = api::Result<UserPresence>> + Send;
    /// Manually set presence active or away (`presence.set`).
    fn set_presence(&self, _away: bool) -> impl Future<Output = api::Result<()>> + Send {
        async { Ok(()) }
    }
    /// Update the signed-in user's profile or custom status (`users.profile.set`).
    fn update_profile(
        &self,
        _update: api::ProfileUpdate,
    ) -> impl Future<Output = api::Result<slackless_types::Profile>> + Send {
        async { Ok(slackless_types::Profile::default()) }
    }
    /// Fetch a user's full profile including custom `fields` and `pronouns` (`users.profile.get`).
    fn user_profile(
        &self,
        _user: UserId,
    ) -> impl Future<Output = api::Result<slackless_types::Profile>> + Send {
        async { Ok(slackless_types::Profile::default()) }
    }
    /// Fetch workspace custom profile field definitions (`team.profile.get`).
    fn team_profile_fields(
        &self,
    ) -> impl Future<Output = api::Result<HashMap<String, String>>> + Send {
        async { Ok(HashMap::new()) }
    }
    /// Fetch full workspace profile field definitions including SCIM / admin lock metadata
    /// (`F-SHELL-005`). Defaults to projecting [`Self::team_profile_fields`] as unlocked fields.
    fn team_profile_field_defs(
        &self,
    ) -> impl Future<Output = api::Result<Vec<api::TeamProfileField>>> + Send {
        async move {
            let map = self.team_profile_fields().await?;
            Ok(map
                .into_iter()
                .map(|(id, label)| api::TeamProfileField {
                    id,
                    label,
                    ..Default::default()
                })
                .collect())
        }
    }
    /// Upload a new profile photo (`users.setPhoto`, `F-SHELL-004`).
    fn users_set_photo(
        &self,
        _filename: String,
        _bytes: Vec<u8>,
    ) -> impl Future<Output = api::Result<()>> + Send {
        async { Ok(()) }
    }
    /// One per-channel notification pref (`users.prefs.setNotifications`).
    fn set_notification_pref(
        &self,
        channel: ChannelId,
        name: &'static str,
        value: &'static str,
    ) -> impl Future<Output = api::Result<()>> + Send;
    /// Write a global notification preference (`users.prefs.setNotifications` with `global=true`).
    fn set_global_notification_pref(
        &self,
        _name: String,
        _value: String,
        _sync: bool,
    ) -> impl Future<Output = api::Result<()>> + Send {
        async { Ok(()) }
    }
    /// Write a single user preference back to Slack (`users.prefs.set`).
    fn set_user_pref(
        &self,
        _name: String,
        _value: String,
    ) -> impl Future<Output = api::Result<()>> + Send {
        async { Ok(()) }
    }
    /// A user's do-not-disturb state (`dnd.info`). Read-only.
    fn dnd_info(&self, user: UserId) -> impl Future<Output = api::Result<DndStatus>> + Send;
    /// The signed-in user's DND/snooze status (`dnd.info` with no `user`).
    fn self_dnd_info(&self) -> impl Future<Output = api::Result<DndStatus>> + Send;
    /// Pause the signed-in user's notifications for `minutes` (`dnd.setSnooze`).
    fn set_dnd_snooze(&self, minutes: u32) -> impl Future<Output = api::Result<DndStatus>> + Send;
    /// End the signed-in user's active notification snooze (`dnd.endSnooze`).
    fn end_dnd_snooze(&self) -> impl Future<Output = api::Result<DndStatus>> + Send;
    /// Create a `@handle` user group (`usergroups.create`).
    fn create_usergroup(
        &self,
        _name: String,
        _handle: String,
        _description: String,
        _channels: Vec<ChannelId>,
    ) -> impl Future<Output = api::Result<Usergroup>> + Send {
        async { Err(api::ApiError::Slack("unsupported".to_owned())) }
    }
    /// Update a `@handle` user group (`usergroups.update`).
    fn update_usergroup(
        &self,
        _usergroup: String,
        _name: String,
        _handle: String,
        _description: String,
        _channels: Option<Vec<ChannelId>>,
    ) -> impl Future<Output = api::Result<Usergroup>> + Send {
        async { Err(api::ApiError::Slack("unsupported".to_owned())) }
    }
    /// Active `@handle` user groups (`usergroups.list`).
    fn usergroups(&self) -> impl Future<Output = api::Result<Vec<Usergroup>>> + Send {
        async { Ok(Vec::new()) }
    }
    /// Disable an existing `@handle` user group (`usergroups.disable`).
    fn disable_usergroup(
        &self,
        _usergroup: UsergroupId,
    ) -> impl Future<Output = api::Result<Usergroup>> + Send {
        async { Err(api::ApiError::Slack("unsupported".to_owned())) }
    }
    /// Re-enable a disabled `@handle` user group (`usergroups.enable`).
    fn enable_usergroup(
        &self,
        _usergroup: UsergroupId,
    ) -> impl Future<Output = api::Result<Usergroup>> + Send {
        async { Err(api::ApiError::Slack("unsupported".to_owned())) }
    }
    /// List member user IDs of a `@handle` user group (`usergroups.users.list`).
    fn usergroup_users(
        &self,
        _usergroup: UsergroupId,
    ) -> impl Future<Output = api::Result<Vec<UserId>>> + Send {
        async { Ok(Vec::new()) }
    }
    /// Replace the member list of a `@handle` user group (`usergroups.users.update`).
    fn update_usergroup_users(
        &self,
        _usergroup: UsergroupId,
        _users: Vec<UserId>,
    ) -> impl Future<Output = api::Result<Usergroup>> + Send {
        async { Err(api::ApiError::Slack("unsupported".to_owned())) }
    }
}

/// File listing, uploads, deletions, favorites, collections, permissions, and undelete calls.
pub trait FilesBackend: Clone + Send + Sync + 'static {
    /// The files matching `filter` (`files.list`), newest first.
    fn files(&self, filter: FilesFilter) -> impl Future<Output = api::Result<Vec<File>>> + Send;
    /// Upload files into `channel` via external upload v2.
    fn upload_files(
        &self,
        channel: ChannelId,
        thread_ts: Option<Ts>,
        content: Option<MessageContent>,
        files: Vec<UploadFile>,
    ) -> impl Future<Output = api::Result<Vec<File>>> + Send;
    /// Upload files into `channel` via external upload v2, optionally broadcasting a thread reply
    /// to the channel when `thread_ts.is_some() && broadcast`.
    fn upload_files_with_broadcast(
        &self,
        channel: ChannelId,
        thread_ts: Option<Ts>,
        broadcast: bool,
        content: Option<MessageContent>,
        files: Vec<UploadFile>,
    ) -> impl Future<Output = api::Result<Vec<File>>> + Send {
        let _ = broadcast;
        self.upload_files(channel, thread_ts, content, files)
    }
    /// Permanently delete a user-owned file/clip (`files.delete`, `F-CORE-130`).
    fn delete_file(&self, _file_id: String) -> impl Future<Output = api::Result<()>> + Send {
        async { Ok(()) }
    }
    /// Request edit or comment access on a file/canvas (`files.requestPermission`, `F-COLLAB-129`).
    fn files_request_permission(
        &self,
        _file_id: String,
        _request_type: String,
    ) -> impl Future<Output = api::Result<()>> + Send {
        async { Ok(()) }
    }
    /// Starred file IDs (`files.favorites.list`, `F-CORE-133`).
    fn files_favorites_list(&self) -> impl Future<Output = api::Result<Vec<String>>> + Send {
        async { Ok(Vec::new()) }
    }
    /// Star/unstar a file or add/remove it from a collection (`files.favorites.add`/`.remove`).
    fn files_favorites_set(
        &self,
        _file_id: String,
        _collection_id: Option<String>,
        _starred: bool,
    ) -> impl Future<Output = api::Result<()>> + Send {
        async { Ok(()) }
    }
    /// Custom file collections (`files.collections.list`, `F-CORE-133`).
    fn files_collections_list(
        &self,
    ) -> impl Future<Output = api::Result<Vec<api::FileCollection>>> + Send {
        async { Ok(Vec::new()) }
    }
    /// Create a custom file collection (`files.collections.create`, `F-CORE-133`).
    fn files_collections_create(
        &self,
        _name: String,
        _emoji: Option<String>,
    ) -> impl Future<Output = api::Result<Vec<api::FileCollection>>> + Send {
        async { Ok(Vec::new()) }
    }
    /// Delete a custom file collection (`files.collections.delete`, `F-CORE-133`).
    fn files_collections_delete(
        &self,
        _collection_id: String,
    ) -> impl Future<Output = api::Result<()>> + Send {
        async { Ok(()) }
    }
    /// Recently deleted canvases & lists (`files.recentlyDeleted`, `F-CORE-133`).
    fn files_recently_deleted(
        &self,
    ) -> impl Future<Output = api::Result<Vec<api::DeletedFile>>> + Send {
        async { Ok(Vec::new()) }
    }
    /// Restore a recently deleted canvas or list (`files.undelete`, `F-CORE-133`).
    fn files_undelete(&self, _file_id: String) -> impl Future<Output = api::Result<()>> + Send {
        async { Ok(()) }
    }
    /// Metadata for a single file (`files.info`).
    fn files_info(&self, _file_id: String) -> impl Future<Output = api::Result<File>> + Send {
        async { Err(api::ApiError::Slack("unsupported".to_owned())) }
    }
}

/// Search, GIFs, Canvases, Lists, App Home, Workflows, Modals, and Block Suggestions calls.
pub trait CollabBackend: Clone + Send + Sync + 'static {
    /// Fast remote typeahead (`edgeapi` `users/search` + `channels/search`) for Cmd+K.
    fn edge_search(
        &self,
        _team_id: TeamId,
        _query: String,
    ) -> impl Future<Output = api::Result<api::EdgeSearchResults>> + Send {
        async { Ok(api::EdgeSearchResults::default()) }
    }
    /// Opt-in remote Slack message search (`search.modules.messages`); `only_my_channels` keeps
    /// to the conversations the user is in.
    fn search_remote_messages(
        &self,
        _query: String,
        _sort: api::SearchSort,
        page: usize,
        _only_my_channels: bool,
    ) -> impl Future<Output = api::Result<api::RemoteMessagePage>> + Send {
        async move {
            Ok(api::RemoteMessagePage {
                page,
                ..Default::default()
            })
        }
    }
    /// Opt-in remote Slack file search (`search.modules.files`).
    fn search_remote_files(
        &self,
        _query: String,
        _sort: api::SearchSort,
        page: usize,
    ) -> impl Future<Output = api::Result<api::RemoteFilePage>> + Send {
        async move {
            Ok(api::RemoteFilePage {
                page,
                ..Default::default()
            })
        }
    }
    /// Featured/trending GIFs for the composer picker (`gif.featured`).
    fn gif_featured(
        &self,
        _limit: u32,
    ) -> impl Future<Output = api::Result<Vec<api::GifItem>>> + Send {
        async { Ok(Vec::new()) }
    }
    /// Search GIFs for the composer picker (`gif.search`).
    fn gif_search(
        &self,
        _query: String,
        _limit: u32,
    ) -> impl Future<Output = api::Result<Vec<api::GifItem>>> + Send {
        async { Ok(Vec::new()) }
    }
    /// Create a conversation's empty channel canvas (`conversations.canvases.create`).
    fn create_canvas(&self, channel: ChannelId)
    -> impl Future<Output = api::Result<String>> + Send;
    /// Fetch a live Slack canvas's read-only HTML export (`files.info` + `url_private`).
    fn fetch_canvas_html(
        &self,
        _file_id: String,
    ) -> impl Future<Output = api::Result<(String, String)>> + Send {
        async { Ok((String::new(), String::new())) }
    }
    /// Fetch a live Slack canvas's parsed metadata and HTML export.
    fn fetch_canvas_with_meta(
        &self,
        file_id: String,
    ) -> impl Future<Output = api::Result<(api::CanvasMeta, String)>> + Send {
        async move {
            let (title, html) = self.fetch_canvas_html(file_id.clone()).await?;
            let meta = api::CanvasMeta {
                comment_channel_id: api::canvas_comment_channel_id(&file_id),
                file_id,
                title,
                ..Default::default()
            };
            Ok((meta, html))
        }
    }
    /// Create a standalone or channel-tabbed canvas (`canvases.create`).
    fn canvases_create(
        &self,
        _title: Option<String>,
        _markdown: Option<String>,
        _channel: Option<ChannelId>,
    ) -> impl Future<Output = api::Result<api::CanvasCreated>> + Send {
        async { Ok(api::CanvasCreated::default()) }
    }
    /// Apply a section-level edit to a canvas (`canvases.edit`).
    fn canvases_edit(
        &self,
        _file_id: String,
        _op: api::CanvasEditOp,
    ) -> impl Future<Output = api::Result<()>> + Send {
        async { Ok(()) }
    }
    /// Permanently delete a canvas (`canvases.delete`).
    fn canvases_delete(&self, _canvas_id: String) -> impl Future<Output = api::Result<()>> + Send {
        async { Ok(()) }
    }
    /// Grant read/write/owner access on a canvas (`canvases.access.set`).
    fn canvases_access_set(
        &self,
        _canvas_id: String,
        _access_level: api::CanvasAccessLevel,
        _channel_ids: Vec<ChannelId>,
        _user_ids: Vec<UserId>,
    ) -> impl Future<Output = api::Result<()>> + Send {
        async { Ok(()) }
    }
    /// Revoke canvas access from channels or users (`canvases.access.delete`).
    fn canvases_access_delete(
        &self,
        _canvas_id: String,
        _channel_ids: Vec<ChannelId>,
        _user_ids: Vec<UserId>,
    ) -> impl Future<Output = api::Result<()>> + Send {
        async { Ok(()) }
    }
    /// Load comment threads on a canvas (`conversations.history` + `conversations.replies`).
    fn canvas_comments_list(
        &self,
        _canvas_id: String,
    ) -> impl Future<Output = api::Result<Vec<api::CanvasCommentThread>>> + Send {
        async { Ok(Vec::new()) }
    }
    /// Post a comment or reply into a canvas's comment channel (`chat.postMessage`).
    fn canvas_comment_post(
        &self,
        _canvas_id: String,
        _text: String,
        _thread_ts: Option<Ts>,
    ) -> impl Future<Output = api::Result<PostedMessage>> + Send {
        async { Ok(PostedMessage::default()) }
    }
    /// Resolve one canvas comment thread (`quip.thread.archive`).
    fn quip_thread_archive(
        &self,
        _channel_id: ChannelId,
        _thread_ts: Ts,
    ) -> impl Future<Output = api::Result<()>> + Send {
        async { Ok(()) }
    }
    /// Reopen one resolved canvas comment thread (`quip.thread.unarchive`).
    fn quip_thread_unarchive(
        &self,
        _channel_id: ChannelId,
        _thread_ts: Ts,
    ) -> impl Future<Output = api::Result<()>> + Send {
        async { Ok(()) }
    }
    /// Resolve every open canvas comment thread (`quip.thread.archiveAll`).
    fn quip_thread_archive_all(
        &self,
        _channel_id: ChannelId,
    ) -> impl Future<Output = api::Result<()>> + Send {
        async { Ok(()) }
    }
    /// Fetch a live Slack List's schema and rows (`files.info` + `lists.records.list`).
    fn fetch_list(
        &self,
        _file_id: String,
    ) -> impl Future<Output = api::Result<api::SlackListData>> + Send {
        async { Ok(api::SlackListData::default()) }
    }
    /// Fetch a live Slack List together with its [`api::ListMeta`].
    fn fetch_list_with_meta(
        &self,
        file_id: String,
    ) -> impl Future<Output = api::Result<(api::SlackListData, api::ListMeta)>> + Send {
        async move {
            let data = self.fetch_list(file_id.clone()).await?;
            let meta = api::ListMeta {
                file_id: data.file_id.clone(),
                title: data.title.clone(),
                row_count: u32::try_from(data.rows.len()).ok(),
                comment_channel_id: api::list_comment_channel_id(&file_id),
                ..Default::default()
            };
            Ok((data, meta))
        }
    }
    /// Fetch connected external organizations for a Slack Connect channel
    /// (`conversations.teamConnections`).
    fn team_connections(
        &self,
        _channel: ChannelId,
    ) -> impl Future<Output = api::Result<api::TeamConnectionsResponse>> + Send {
        async { Ok(api::TeamConnectionsResponse::default()) }
    }
    /// Create a new Slack List (`lists.create`).
    fn lists_create(
        &self,
        _name: String,
        _description: Option<String>,
        _channel: Option<ChannelId>,
    ) -> impl Future<Output = api::Result<String>> + Send {
        async { Ok(String::new()) }
    }
    /// Add an item to a Slack List (`lists.records.create`).
    fn lists_records_create(
        &self,
        _list_id: String,
        _initial_fields: Vec<api::ListCellInput>,
    ) -> impl Future<Output = api::Result<api::SlackListRow>> + Send {
        async { Ok(api::SlackListRow::default()) }
    }
    /// Update one or more cells of a Slack List item (`lists.cells.update`).
    fn lists_cells_update(
        &self,
        _list_id: String,
        _row_id: String,
        _cells: Vec<api::ListCellInput>,
    ) -> impl Future<Output = api::Result<()>> + Send {
        async { Ok(()) }
    }
    /// Delete an item from a Slack List (`lists.records.delete`).
    fn lists_records_delete(
        &self,
        _list_id: String,
        _row_id: String,
    ) -> impl Future<Output = api::Result<()>> + Send {
        async { Ok(()) }
    }
    /// Add a message to a Slack List (`lists.addToList`).
    fn lists_add_to_list(
        &self,
        _list_id: String,
        _channel: ChannelId,
        _ts: Ts,
    ) -> impl Future<Output = api::Result<String>> + Send {
        async { Ok(String::new()) }
    }
    /// Archive an item in a Slack List (`lists.records.archive`).
    fn lists_records_archive(
        &self,
        _list_id: String,
        _row_id: String,
    ) -> impl Future<Output = api::Result<()>> + Send {
        async { Ok(()) }
    }
    /// Grant or update sharing/access permissions on a Slack List (`slackLists.access.set`).
    fn lists_access_set(
        &self,
        _list_id: String,
        _access_level: api::ListAccessLevel,
        _channel_ids: Vec<ChannelId>,
        _user_ids: Vec<UserId>,
    ) -> impl Future<Output = api::Result<()>> + Send {
        async { Ok(()) }
    }
    /// Revoke sharing/access permissions on a Slack List (`slackLists.access.delete`).
    fn lists_access_delete(
        &self,
        _list_id: String,
        _channel_ids: Vec<ChannelId>,
        _user_ids: Vec<UserId>,
    ) -> impl Future<Output = api::Result<api::ListAccessDeleteResult>> + Send {
        async { Ok(api::ListAccessDeleteResult::default()) }
    }
    /// Load comment thread messages for a List item (`lists.getThreadsForRecord`).
    fn lists_get_threads_for_record(
        &self,
        _list_id: String,
        _record_id: String,
    ) -> impl Future<Output = api::Result<Vec<Message>>> + Send {
        async { Ok(Vec::new()) }
    }
    /// Fetch an app DM's Home tab view (`conversations.info` `return_app_home=true`).
    fn load_app_home(
        &self,
        _channel: ChannelId,
    ) -> impl Future<Output = api::Result<api::AppHomeResponse>> + Send {
        async { Ok(api::AppHomeResponse::default()) }
    }
    /// Open an app's Home DM conversation (`apps.home.open`).
    fn open_app_home(
        &self,
        _app_id: String,
        _team_id: String,
    ) -> impl Future<Output = api::Result<Option<ChannelId>>> + Send {
        async { Ok(None) }
    }
    /// Trigger a Workflow Builder link trigger (`workflows.triggers.trip`).
    fn trip_workflow_trigger(
        &self,
        _url: String,
        _context: serde_json::Value,
    ) -> impl Future<Output = api::Result<api::WorkflowTriggerTripResponse>> + Send {
        async { Ok(api::WorkflowTriggerTripResponse::default()) }
    }
    /// Fetch workflow trigger metadata and workflow details (`workflows.triggers.info`).
    fn workflow_trigger_info(
        &self,
        trigger_id: String,
    ) -> impl Future<Output = api::Result<api::WorkflowTriggerInfo>> + Send {
        async move {
            Ok(api::WorkflowTriggerInfo {
                trigger_id,
                ..Default::default()
            })
        }
    }
    /// Submit a Block Kit modal view (`views.submit`).
    fn views_submit(
        &self,
        _view_id: String,
        _hash: Option<String>,
        _state_values: serde_json::Value,
    ) -> impl Future<Output = api::Result<api::ViewSubmitResponse>> + Send {
        async { Ok(api::ViewSubmitResponse::Close) }
    }
    /// Close a Block Kit modal view (`views.close`).
    fn views_close(
        &self,
        _view_id: String,
        _root_view_id: Option<String>,
        _hash: Option<String>,
    ) -> impl Future<Output = api::Result<()>> + Send {
        async { Ok(()) }
    }
    /// Fetch dynamic `external_select` options (`blocks.suggestions`).
    fn block_suggestions(
        &self,
        _req: BlockSuggestionsRequest<'_>,
    ) -> impl Future<Output = api::Result<Vec<(String, String)>>> + Send {
        async { Ok(Vec::new()) }
    }
    /// Fetch dynamic options for a legacy interactive attachment select (`chat.attachmentSuggestion`).
    fn attachment_suggestions(
        &self,
        _service_id: BotId,
        _payload: api::AttachmentSuggestionPayload,
    ) -> impl Future<Output = api::Result<Vec<(String, String)>>> + Send {
        async { Ok(Vec::new()) }
    }
    /// Fetch a legacy interactive dialog (`dialog.get`).
    fn dialog_get(
        &self,
        _dialog_id: String,
    ) -> impl Future<Output = api::Result<slackless_types::LegacyDialog>> + Send {
        async { Ok(slackless_types::LegacyDialog::default()) }
    }
    /// Submit a legacy interactive dialog (`dialog.submit`).
    fn dialog_submit(
        &self,
        _dialog_id: String,
        _submission: serde_json::Value,
    ) -> impl Future<Output = api::Result<api::DialogSubmitResponse>> + Send {
        async { Ok(api::DialogSubmitResponse::Accepted) }
    }
    /// Fetch external select options inside a legacy interactive dialog (`dialog.selectSuggestion`).
    fn dialog_select_suggestion(
        &self,
        _dialog_id: String,
        _name: String,
        _value: String,
    ) -> impl Future<Output = api::Result<Vec<(String, String)>>> + Send {
        async { Ok(Vec::new()) }
    }
    /// Notify Slack that a legacy interactive dialog was cancelled (`dialog.notifyCancel`).
    fn dialog_notify_cancel(
        &self,
        _dialog_id: String,
    ) -> impl Future<Output = api::Result<()>> + Send {
        async { Ok(()) }
    }
    /// Hydrate a third-party `call` block (`calls.info`).
    fn calls_info(
        &self,
        call_id: String,
    ) -> impl Future<Output = api::Result<api::CallInfo>> + Send {
        async move {
            Ok(api::CallInfo {
                id: call_id,
                ..Default::default()
            })
        }
    }
}

/// Native Huddle REST signaling & metadata calls.
pub trait HuddleBackend: Clone + Send + Sync + 'static {
    /// The backgrounds a huddle can show (`huddles.listBackgrounds`).
    fn huddle_backgrounds(
        &self,
    ) -> impl Future<Output = api::Result<Vec<api::HuddleBackground>>> + Send {
        async { Ok(Vec::new()) }
    }
    /// Join or start a Slack huddle in `channel` (`rooms.join`, returns Chime `free_willy` credentials).
    fn rooms_join(
        &self,
        _channel: ChannelId,
    ) -> impl Future<Output = api::Result<api::RoomJoinResponse>> + Send {
        async {
            Err(api::ApiError::UnsupportedHuddleBackend(
                "huddles are unavailable in this backend".to_owned(),
            ))
        }
    }
    /// Invite/ring a workspace member into the active huddle (`rooms.notifyMember`).
    fn rooms_notify_member(
        &self,
        _channel: ChannelId,
        _user: UserId,
    ) -> impl Future<Output = api::Result<()>> + Send {
        async { Ok(()) }
    }
    /// Fetch a shareable huddle URL for `channel` (`rooms.getLink`), falling back to the
    /// canonical workspace huddle web link when Slack omits one.
    fn rooms_get_link(
        &self,
        workspace: TeamId,
        channel: ChannelId,
    ) -> impl Future<Output = api::Result<String>> + Send {
        async move {
            Ok(crate::types::net::huddle_fallback_url(
                workspace.as_str(),
                channel.as_str(),
            ))
        }
    }
    /// Set or clear the live huddle topic (`screenhero.rooms.rename`).
    fn rooms_rename(
        &self,
        _room_id: String,
        _name: String,
    ) -> impl Future<Output = api::Result<()>> + Send {
        async { Ok(()) }
    }
    /// Start AWS Transcribe live captions for an active huddle (`rooms.startTranscription`).
    fn rooms_start_transcription(
        &self,
        _call_id: String,
    ) -> impl Future<Output = api::Result<()>> + Send {
        async { Ok(()) }
    }
    /// Stop AWS Transcribe live captions for an active huddle (`rooms.stopTranscription`).
    fn rooms_stop_transcription(
        &self,
        _call_id: String,
    ) -> impl Future<Output = api::Result<()>> + Send {
        async { Ok(()) }
    }
    /// Respond to an incoming huddle invite (`rooms.inviteResponse`, e.g. `"decline"`).
    fn rooms_invite_response(
        &self,
        _channel: ChannelId,
        _room_id: String,
        _response: String,
    ) -> impl Future<Output = api::Result<()>> + Send {
        async { Ok(()) }
    }
    /// Update the active huddle's theme/background (`huddles.update`).
    fn huddles_update_background(
        &self,
        _huddle_id: String,
        _background_id: String,
    ) -> impl Future<Output = api::Result<()>> + Send {
        async { Ok(()) }
    }
}

/// Complete Slack backend supertrait implemented by [`SlackApi`] and test fakes.
pub trait Backend:
    WorkspaceBackend
    + MessagingBackend
    + ChannelsBackend
    + UsersBackend
    + FilesBackend
    + CollabBackend
    + HuddleBackend
{
}

impl<T> Backend for T where
    T: WorkspaceBackend
        + MessagingBackend
        + ChannelsBackend
        + UsersBackend
        + FilesBackend
        + CollabBackend
        + HuddleBackend
{
}
