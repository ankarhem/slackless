//! Domain backend trait implementations backed by the real [`SlackApi`] HTTP client.

use std::collections::HashMap;

use crate::api::{
    self, ActionContainer, ActivityEntry, ActivityFeed, ActivityFeedFilter,
    AttachmentActionPayload, BlockSuggestionsRequest, ChannelBookmark, ClientCounts, FilesFilter,
    MessageContent, Page, PinnedItem, PostedMessage, ScheduledMessage, ScheduledMessageCreated,
    SectionCreated, SlackApi, ThreadsView, UploadFile, UserBoot,
};
use crate::types::{
    Block, BotId, BotProfile, ChannelId, ChannelSection, Conversation, DndStatus, File, Message,
    Team, TeamId, Ts, User, UserId, UserPresence, Usergroup, UsergroupId,
};

use super::slack_api_helpers as helpers;
use super::{
    ACTIVITY_PAGE_LIMIT, ChannelsBackend, CollabBackend, FilesBackend, HuddleBackend,
    MessagingBackend, THREADS_PAGE_LIMIT, UsersBackend, WorkspaceBackend,
};

// Every trait method is forwarded below: a method added to a `*Backend` trait with a default
// body must get its `SlackApi` impl, or these `deny` attributes fail clippy.
#[deny(clippy::missing_trait_methods)]
impl WorkspaceBackend for SlackApi {
    async fn user_boot(&self) -> api::Result<UserBoot> {
        self.client_user_boot().await
    }
    async fn counts(&self) -> api::Result<ClientCounts> {
        self.client_counts().await
    }
    async fn users(&self) -> api::Result<Vec<User>> {
        self.users_list_all().await
    }
    async fn channel_sections(&self) -> api::Result<Vec<ChannelSection>> {
        self.users_channel_sections_list().await
    }
    async fn custom_emoji(&self) -> api::Result<HashMap<String, String>> {
        self.emoji_list().await
    }
    async fn dm_list(&self) -> api::Result<Vec<Conversation>> {
        self.client_dms_all().await
    }
    async fn channel_memberships(&self) -> api::Result<Vec<Conversation>> {
        helpers::channel_memberships(self).await
    }
    async fn team_info(&self, team: TeamId) -> api::Result<Team> {
        SlackApi::team_info(self, &team).await
    }
    async fn app_commands(&self) -> api::Result<Vec<api::AppCommand>> {
        SlackApi::client_app_commands(self).await
    }
    async fn auth_revoke(&self) -> api::Result<()> {
        SlackApi::auth_revoke(self).await
    }
}

#[deny(clippy::missing_trait_methods)]
impl ChannelsBackend for SlackApi {
    async fn conversation_info(&self, channel: ChannelId) -> api::Result<Conversation> {
        self.conversations_info(&channel).await
    }
    async fn conversation_members(&self, channel: ChannelId) -> api::Result<Vec<UserId>> {
        self.conversations_members_all(&channel).await
    }
    async fn leave_conversation(&self, channel: ChannelId) -> api::Result<()> {
        self.conversations_leave(&channel).await
    }
    async fn join_conversation(&self, channel: ChannelId) -> api::Result<Conversation> {
        self.conversations_join(&channel).await
    }
    async fn set_topic(&self, channel: ChannelId, topic: String) -> api::Result<Conversation> {
        self.conversations_set_topic(&channel, &topic).await
    }
    async fn set_purpose(&self, channel: ChannelId, purpose: String) -> api::Result<Conversation> {
        self.conversations_set_purpose(&channel, &purpose).await
    }
    async fn channel_managers(&self, channel: ChannelId) -> api::Result<Vec<UserId>> {
        SlackApi::channel_managers(self, &channel).await
    }

    async fn channel_prefs(
        &self,
        channel: ChannelId,
    ) -> api::Result<slackless_types::ChannelPrefs> {
        SlackApi::conversations_list_prefs(self, &channel).await
    }

    async fn invite_shared_channel(
        &self,
        channel: ChannelId,
        email: String,
        external_limited: bool,
    ) -> api::Result<api::SharedInviteSent> {
        SlackApi::conversations_invite_shared(self, &channel, &email, external_limited).await
    }

    async fn accept_shared_invite(
        &self,
        invite_id: String,
        channel_name: String,
        is_private: bool,
    ) -> api::Result<api::SharedInviteAccepted> {
        SlackApi::conversations_accept_shared_invite(self, &invite_id, &channel_name, is_private)
            .await
    }

    async fn list_connect_invites(&self, count: u32) -> api::Result<Vec<api::ConnectInvite>> {
        SlackApi::conversations_list_connect_invites(self, count).await
    }

    async fn revoke_shared_invite(&self, invite_id: String) -> api::Result<()> {
        SlackApi::conversations_revoke_shared_invite(self, &invite_id).await
    }
    async fn open_dm(&self, users: Vec<UserId>) -> api::Result<Conversation> {
        helpers::open_dm(self, users).await
    }
    async fn create_channel(&self, name: String, is_private: bool) -> api::Result<Conversation> {
        SlackApi::conversations_create(self, &name, is_private).await
    }
    async fn rename_channel(&self, channel: ChannelId, name: String) -> api::Result<Conversation> {
        SlackApi::conversations_rename(self, &channel, &name).await
    }
    async fn archive_channel(&self, channel: ChannelId) -> api::Result<()> {
        SlackApi::conversations_archive(self, &channel).await
    }
    async fn unarchive_channel(&self, channel: ChannelId) -> api::Result<()> {
        SlackApi::conversations_unarchive(self, &channel).await
    }
    async fn delete_channel(&self, channel: ChannelId) -> api::Result<()> {
        SlackApi::admin_conversations_delete(self, &channel).await
    }
    async fn convert_channel_to_private(&self, channel: ChannelId) -> api::Result<Conversation> {
        self.conversations_convert_to_private(&channel).await
    }
    async fn invite_to_channel(
        &self,
        channel: ChannelId,
        users: Vec<UserId>,
    ) -> api::Result<Conversation> {
        SlackApi::conversations_invite(self, &channel, &users).await
    }
    async fn invite_to_channel_force(
        &self,
        channel: ChannelId,
        users: Vec<UserId>,
        force: bool,
    ) -> api::Result<Conversation> {
        SlackApi::conversations_invite_force(self, &channel, &users, force).await
    }
    async fn create_section(&self, name: String) -> api::Result<SectionCreated> {
        self.users_channel_sections_create(&name, "").await
    }
    async fn rename_section(
        &self,
        section: String,
        name: String,
        emoji: String,
    ) -> api::Result<()> {
        self.users_channel_sections_set(&section, &name, &emoji)
            .await
    }
    async fn delete_section(&self, section: String) -> api::Result<()> {
        self.users_channel_sections_delete(&section).await
    }
    async fn move_channel(
        &self,
        insert: Option<(String, ChannelId)>,
        remove: Option<(String, ChannelId)>,
    ) -> api::Result<()> {
        helpers::move_channel(self, insert, remove).await
    }
    async fn set_starred(&self, channel: ChannelId, starred: bool) -> api::Result<()> {
        self.set_conversation_starred(&channel, starred).await
    }
    async fn add_conversation_tab(
        &self,
        channel: ChannelId,
        tab_type: String,
        label: Option<String>,
    ) -> api::Result<()> {
        self.conversations_add_tab(&channel, &tab_type, label.as_deref())
            .await
    }
    async fn remove_conversation_tab(&self, channel: ChannelId, tab_id: String) -> api::Result<()> {
        self.conversations_remove_tab(&channel, &tab_id).await
    }
    async fn move_conversation_tab(
        &self,
        channel: ChannelId,
        tab_id: String,
        after: Option<String>,
    ) -> api::Result<()> {
        self.conversations_move_tab(&channel, &tab_id, after.as_deref())
            .await
    }
}

#[deny(clippy::missing_trait_methods)]
impl MessagingBackend for SlackApi {
    async fn history_page(
        &self,
        channel: ChannelId,
        latest: Option<Ts>,
        cursor: Option<String>,
    ) -> api::Result<Page<Message>> {
        helpers::history_page(self, channel, latest, cursor).await
    }
    async fn history_page_after(
        &self,
        channel: ChannelId,
        oldest: Ts,
        cursor: Option<String>,
    ) -> api::Result<Page<Message>> {
        helpers::history_page_after(self, channel, oldest, cursor).await
    }
    async fn replies_page(
        &self,
        channel: ChannelId,
        thread_ts: Ts,
        cursor: Option<String>,
    ) -> api::Result<Page<Message>> {
        helpers::replies_page(self, channel, thread_ts, cursor).await
    }
    async fn latest_message(&self, channel: ChannelId) -> api::Result<Option<Message>> {
        helpers::latest_message(self, channel).await
    }
    async fn recent_history(&self, channel: ChannelId, limit: u32) -> api::Result<Vec<Message>> {
        helpers::recent_history(self, channel, limit).await
    }
    async fn post_message(
        &self,
        channel: ChannelId,
        content: MessageContent,
        thread_ts: Option<Ts>,
        broadcast: bool,
        client_msg_id: Option<String>,
    ) -> api::Result<PostedMessage> {
        self.chat_post_message_with_client_msg_id(
            &channel,
            &content,
            thread_ts.as_ref(),
            broadcast,
            client_msg_id.as_deref(),
        )
        .await
    }
    async fn update_message(
        &self,
        channel: ChannelId,
        ts: Ts,
        content: MessageContent,
    ) -> api::Result<PostedMessage> {
        self.chat_update(&channel, &ts, &content).await
    }
    async fn delete_message(&self, channel: ChannelId, ts: Ts) -> api::Result<()> {
        self.chat_delete(&channel, &ts).await
    }
    async fn add_reaction(&self, channel: ChannelId, ts: Ts, name: String) -> api::Result<()> {
        self.reactions_add(&channel, &ts, &name).await
    }
    async fn remove_reaction(&self, channel: ChannelId, ts: Ts, name: String) -> api::Result<()> {
        self.reactions_remove(&channel, &ts, &name).await
    }
    async fn run_command(
        &self,
        channel: ChannelId,
        command: String,
        args: String,
        thread_ts: Option<Ts>,
        team: TeamId,
    ) -> api::Result<()> {
        self.chat_command(&channel, &command, &args, thread_ts.as_ref(), &team)
            .await
    }
    async fn run_command_for_app(
        &self,
        channel: ChannelId,
        command: String,
        args: String,
        thread_ts: Option<Ts>,
        team: TeamId,
        app_id: Option<String>,
    ) -> api::Result<api::CommandResponse> {
        self.chat_command_for_app(
            &channel,
            &command,
            &args,
            thread_ts.as_ref(),
            &team,
            app_id.as_deref(),
        )
        .await
    }
    async fn run_command_with_token(
        &self,
        target: (ChannelId, Option<Ts>, TeamId),
        invocation: (String, String, Option<String>),
        client_token: String,
    ) -> api::Result<api::CommandResponse> {
        let (channel, thread_ts, team) = target;
        let (command, args, app_id) = invocation;
        self.chat_command_with_token(
            (&channel, thread_ts.as_ref(), &team),
            (&command, &args, app_id.as_deref()),
            &client_token,
        )
        .await
    }
    async fn block_action(
        &self,
        bot: BotId,
        app_id: String,
        team: TeamId,
        action: serde_json::Value,
        container: ActionContainer,
    ) -> api::Result<()> {
        self.blocks_actions(&bot, &app_id, &team, &action, &container)
            .await
    }
    async fn block_action_with_token(
        &self,
        bot: BotId,
        app_id: String,
        team: TeamId,
        action: serde_json::Value,
        container: ActionContainer,
        client_token: String,
    ) -> api::Result<()> {
        self.blocks_actions_with_token(&bot, &app_id, &team, &action, &container, &client_token)
            .await
    }
    async fn attachment_action(
        &self,
        service_id: BotId,
        payload: AttachmentActionPayload,
    ) -> api::Result<()> {
        self.chat_attachment_action(&service_id, &payload).await
    }
    async fn attachment_action_with_token(
        &self,
        service_id: BotId,
        payload: AttachmentActionPayload,
        client_token: String,
    ) -> api::Result<()> {
        self.chat_attachment_action_with_token(&service_id, &payload, &client_token)
            .await
    }
    async fn threads_view(&self) -> api::Result<ThreadsView> {
        self.subscriptions_thread_get_view(THREADS_PAGE_LIMIT).await
    }
    async fn activity_feed(
        &self,
        cursor: Option<String>,
        filter: ActivityFeedFilter,
    ) -> api::Result<ActivityFeed> {
        SlackApi::activity_feed(self, ACTIVITY_PAGE_LIMIT, cursor, &filter).await
    }
    async fn messages_list(
        &self,
        ids: Vec<(ChannelId, Vec<Ts>)>,
    ) -> api::Result<HashMap<ChannelId, Vec<Message>>> {
        SlackApi::messages_list(self, &ids).await
    }
    async fn activity_mark_read(&self, entries: Vec<ActivityEntry>) -> api::Result<()> {
        SlackApi::activity_mark_read(self, &entries).await
    }
    async fn activity_mark_unread(&self, entries: Vec<ActivityEntry>) -> api::Result<()> {
        SlackApi::activity_mark_unread(self, &entries).await
    }
    async fn activity_archive(&self, entries: Vec<ActivityEntry>) -> api::Result<()> {
        SlackApi::activity_archive(self, &entries).await
    }
    async fn mark_read(&self, channel: ChannelId, ts: Ts) -> api::Result<()> {
        self.conversations_mark(&channel, &ts).await
    }
    async fn mark_thread_read(&self, channel: ChannelId, thread_ts: Ts, ts: Ts) -> api::Result<()> {
        self.subscriptions_thread_mark(&channel, &thread_ts, &ts)
            .await
    }
    async fn mark_all_read(&self) -> api::Result<()> {
        self.users_mark_all_read().await
    }
    async fn set_thread_subscribed(
        &self,
        channel: ChannelId,
        thread_ts: Ts,
        last_read: Ts,
        subscribed: bool,
    ) -> api::Result<()> {
        self.subscriptions_thread_set(&channel, &thread_ts, &last_read, subscribed)
            .await
    }
    async fn pins(&self, channel: ChannelId) -> api::Result<Vec<PinnedItem>> {
        Ok(self.pins_list(&channel).await?.items)
    }
    async fn set_pinned(&self, channel: ChannelId, ts: Ts, pinned: bool) -> api::Result<()> {
        helpers::set_pinned(self, channel, ts, pinned).await
    }
    async fn bookmarks(&self, channel: ChannelId) -> api::Result<Vec<ChannelBookmark>> {
        Ok(self.bookmarks_list(&channel).await?.bookmarks)
    }
    async fn add_bookmark(
        &self,
        channel: ChannelId,
        title: String,
        url: String,
    ) -> api::Result<()> {
        self.bookmarks_add_link(&channel, &title, &url).await
    }
    async fn add_bookmark_in_folder(
        &self,
        channel: ChannelId,
        title: String,
        url: String,
        parent_id: String,
    ) -> api::Result<()> {
        self.bookmarks_add_link_in_folder(&channel, &title, &url, Some(&parent_id))
            .await
    }
    async fn remove_bookmark(&self, channel: ChannelId, bookmark_id: String) -> api::Result<()> {
        self.bookmarks_remove(&channel, &bookmark_id).await
    }
    async fn schedule_message(
        &self,
        channel: ChannelId,
        post_at: u64,
        content: MessageContent,
        thread_ts: Option<Ts>,
    ) -> api::Result<ScheduledMessageCreated> {
        self.chat_schedule_message(&channel, post_at, &content, thread_ts.as_ref())
            .await
    }
    async fn scheduled_messages(&self) -> api::Result<Vec<ScheduledMessage>> {
        self.chat_scheduled_messages_list(None).await
    }
    async fn delete_scheduled_message(
        &self,
        channel: ChannelId,
        scheduled_message_id: String,
    ) -> api::Result<()> {
        self.chat_delete_scheduled_message(&channel, &scheduled_message_id)
            .await
    }
    async fn drafts_list(&self) -> api::Result<Vec<api::CloudDraft>> {
        SlackApi::drafts_list(self).await
    }
    async fn drafts_create(
        &self,
        channel: ChannelId,
        blocks: Vec<Block>,
    ) -> api::Result<Option<api::DraftHandle>> {
        SlackApi::drafts_create(self, &channel, &blocks).await
    }
    async fn drafts_create_in_thread(
        &self,
        channel: ChannelId,
        thread_ts: Option<Ts>,
        blocks: Vec<Block>,
    ) -> api::Result<Option<api::DraftHandle>> {
        SlackApi::drafts_create_in_thread(self, &channel, thread_ts.as_ref(), &blocks).await
    }
    async fn drafts_update(
        &self,
        draft: api::DraftHandle,
        channel: ChannelId,
        blocks: Vec<Block>,
    ) -> api::Result<api::DraftHandle> {
        SlackApi::drafts_update(self, &draft, &channel, &blocks).await
    }
    async fn drafts_update_in_thread(
        &self,
        draft: api::DraftHandle,
        channel: ChannelId,
        thread_ts: Option<Ts>,
        blocks: Vec<Block>,
    ) -> api::Result<api::DraftHandle> {
        SlackApi::drafts_update_in_thread(self, &draft, &channel, thread_ts.as_ref(), &blocks).await
    }
    async fn drafts_delete(&self, draft: api::DraftHandle) -> api::Result<()> {
        SlackApi::drafts_delete(self, &draft).await
    }
    async fn saved_list(&self, filter: &'static str) -> api::Result<Vec<api::SavedItem>> {
        SlackApi::saved_list(self, filter, 50).await
    }
    async fn saved_add(
        &self,
        channel: ChannelId,
        ts: Ts,
        date_due: Option<u64>,
    ) -> api::Result<()> {
        SlackApi::saved_add(self, &channel, &ts, date_due).await
    }
    async fn saved_update(
        &self,
        channel: ChannelId,
        ts: Ts,
        mark: Option<api::SavedMark>,
        date_due: Option<Option<u64>>,
    ) -> api::Result<()> {
        SlackApi::saved_update(self, &channel, &ts, mark, date_due).await
    }
    async fn saved_delete(&self, channel: ChannelId, ts: Ts) -> api::Result<()> {
        SlackApi::saved_delete(self, &channel, &ts).await
    }
    async fn saved_clear_completed(&self) -> api::Result<()> {
        SlackApi::saved_clear_completed(self).await
    }
    async fn save_file(&self, file_id: String, date_due: Option<u64>) -> api::Result<()> {
        self.saved_add_file(&file_id, date_due).await
    }
}

#[deny(clippy::missing_trait_methods)]
impl UsersBackend for SlackApi {
    async fn user_info(&self, user: UserId) -> api::Result<User> {
        self.users_info(&user).await
    }
    async fn bot_info(&self, bot: BotId) -> api::Result<BotProfile> {
        self.bots_info(&bot).await
    }
    async fn user_presence(&self, user: UserId) -> api::Result<UserPresence> {
        self.users_get_presence(&user).await
    }
    async fn set_presence(&self, away: bool) -> api::Result<()> {
        SlackApi::presence_set(self, away).await
    }
    async fn update_profile(
        &self,
        update: api::ProfileUpdate,
    ) -> api::Result<slackless_types::Profile> {
        SlackApi::users_profile_set(self, &update).await
    }
    async fn user_profile(&self, user: UserId) -> api::Result<slackless_types::Profile> {
        SlackApi::users_profile_get(self, &user).await
    }
    async fn team_profile_fields(&self) -> api::Result<HashMap<String, String>> {
        SlackApi::team_profile_get(self).await
    }
    async fn team_profile_field_defs(&self) -> api::Result<Vec<api::TeamProfileField>> {
        SlackApi::team_profile_get_detailed(self).await
    }
    async fn users_set_photo(&self, filename: String, bytes: Vec<u8>) -> api::Result<()> {
        SlackApi::users_set_photo(self, &filename, bytes.into()).await
    }
    async fn set_notification_pref(
        &self,
        channel: ChannelId,
        name: &'static str,
        value: &'static str,
    ) -> api::Result<()> {
        self.users_prefs_set_notifications(&channel, name, value)
            .await
    }
    async fn set_global_notification_pref(
        &self,
        name: String,
        value: String,
        sync: bool,
    ) -> api::Result<()> {
        self.users_prefs_set_global_notification(&name, &value, sync)
            .await
    }
    async fn set_user_pref(&self, name: String, value: String) -> api::Result<()> {
        SlackApi::users_prefs_set(self, &name, &value).await
    }
    async fn dnd_info(&self, user: UserId) -> api::Result<DndStatus> {
        SlackApi::dnd_info(self, &user).await
    }
    async fn self_dnd_info(&self) -> api::Result<DndStatus> {
        SlackApi::self_dnd_info(self).await
    }
    async fn set_dnd_snooze(&self, minutes: u32) -> api::Result<DndStatus> {
        self.dnd_set_snooze(minutes).await
    }
    async fn end_dnd_snooze(&self) -> api::Result<DndStatus> {
        self.dnd_end_snooze().await
    }
    async fn create_usergroup(
        &self,
        name: String,
        handle: String,
        description: String,
        channels: Vec<ChannelId>,
    ) -> api::Result<Usergroup> {
        self.usergroups_create(&name, &handle, &description, &channels)
            .await
    }
    async fn update_usergroup(
        &self,
        usergroup: String,
        name: String,
        handle: String,
        description: String,
        channels: Option<Vec<ChannelId>>,
    ) -> api::Result<Usergroup> {
        self.usergroups_update(
            &usergroup,
            &name,
            &handle,
            &description,
            channels.as_deref(),
        )
        .await
    }
    async fn usergroups(&self) -> api::Result<Vec<Usergroup>> {
        self.usergroups_list().await
    }
    async fn disable_usergroup(&self, usergroup: UsergroupId) -> api::Result<Usergroup> {
        self.usergroups_disable(&usergroup).await
    }
    async fn enable_usergroup(&self, usergroup: UsergroupId) -> api::Result<Usergroup> {
        self.usergroups_enable(&usergroup).await
    }
    async fn usergroup_users(&self, usergroup: UsergroupId) -> api::Result<Vec<UserId>> {
        self.usergroups_users_list(&usergroup).await
    }
    async fn update_usergroup_users(
        &self,
        usergroup: UsergroupId,
        users: Vec<UserId>,
    ) -> api::Result<Usergroup> {
        self.usergroups_users_update(&usergroup, &users).await
    }
}

#[deny(clippy::missing_trait_methods)]
impl FilesBackend for SlackApi {
    async fn files(&self, filter: FilesFilter) -> api::Result<Vec<File>> {
        helpers::files(self, filter).await
    }
    async fn upload_files(
        &self,
        channel: ChannelId,
        thread_ts: Option<Ts>,
        content: Option<MessageContent>,
        files: Vec<UploadFile>,
    ) -> api::Result<Vec<File>> {
        SlackApi::upload_files(self, &channel, thread_ts.as_ref(), content.as_ref(), &files).await
    }
    async fn upload_files_with_broadcast(
        &self,
        channel: ChannelId,
        thread_ts: Option<Ts>,
        broadcast: bool,
        content: Option<MessageContent>,
        files: Vec<UploadFile>,
    ) -> api::Result<Vec<File>> {
        SlackApi::upload_files_with_broadcast(
            self,
            &channel,
            thread_ts.as_ref(),
            broadcast,
            content.as_ref(),
            &files,
        )
        .await
    }
    async fn delete_file(&self, file_id: String) -> api::Result<()> {
        self.files_delete(&file_id).await
    }
    async fn files_request_permission(
        &self,
        file_id: String,
        request_type: String,
    ) -> api::Result<()> {
        SlackApi::files_request_permission(self, &file_id, &request_type).await
    }
    async fn files_favorites_list(&self) -> api::Result<Vec<String>> {
        SlackApi::files_favorites_list(self).await
    }
    async fn files_favorites_set(
        &self,
        file_id: String,
        collection_id: Option<String>,
        starred: bool,
    ) -> api::Result<()> {
        SlackApi::files_favorites_set(self, &file_id, collection_id.as_deref(), starred).await
    }
    async fn files_collections_list(&self) -> api::Result<Vec<api::FileCollection>> {
        SlackApi::files_collections_list(self).await
    }
    async fn files_collections_create(
        &self,
        name: String,
        emoji: Option<String>,
    ) -> api::Result<Vec<api::FileCollection>> {
        SlackApi::files_collections_create(self, &name, emoji.as_deref()).await
    }
    async fn files_collections_delete(&self, collection_id: String) -> api::Result<()> {
        SlackApi::files_collections_delete(self, &collection_id).await
    }
    async fn files_recently_deleted(&self) -> api::Result<Vec<api::DeletedFile>> {
        SlackApi::files_recently_deleted(self).await
    }
    async fn files_undelete(&self, file_id: String) -> api::Result<()> {
        SlackApi::files_undelete(self, &file_id).await
    }
    async fn files_info(&self, file_id: String) -> api::Result<File> {
        SlackApi::files_info(self, &file_id).await
    }
}

#[deny(clippy::missing_trait_methods)]
impl CollabBackend for SlackApi {
    async fn edge_search(
        &self,
        team_id: TeamId,
        query: String,
    ) -> api::Result<api::EdgeSearchResults> {
        helpers::edge_search(self, team_id, query).await
    }
    async fn search_remote_messages(
        &self,
        query: String,
        sort: api::SearchSort,
        page: usize,
        only_my_channels: bool,
    ) -> api::Result<api::RemoteMessagePage> {
        SlackApi::search_modules_messages(self, &query, sort, page, only_my_channels).await
    }
    async fn search_remote_files(
        &self,
        query: String,
        sort: api::SearchSort,
        page: usize,
    ) -> api::Result<api::RemoteFilePage> {
        SlackApi::search_modules_files(self, &query, sort, page).await
    }
    async fn gif_featured(&self, limit: u32) -> api::Result<Vec<api::GifItem>> {
        SlackApi::gif_featured(self, limit).await
    }
    async fn gif_search(&self, query: String, limit: u32) -> api::Result<Vec<api::GifItem>> {
        SlackApi::gif_search(self, &query, limit).await
    }
    async fn create_canvas(&self, channel: ChannelId) -> api::Result<String> {
        helpers::create_canvas(self, channel).await
    }
    async fn fetch_canvas_html(&self, file_id: String) -> api::Result<(String, String)> {
        SlackApi::fetch_canvas_html(self, &file_id).await
    }
    async fn fetch_canvas_with_meta(
        &self,
        file_id: String,
    ) -> api::Result<(api::CanvasMeta, String)> {
        SlackApi::fetch_canvas_with_meta(self, &file_id).await
    }
    async fn canvases_create(
        &self,
        title: Option<String>,
        markdown: Option<String>,
        channel: Option<ChannelId>,
    ) -> api::Result<api::CanvasCreated> {
        SlackApi::canvases_create(
            self,
            title.as_deref(),
            markdown.as_deref(),
            channel.as_ref(),
        )
        .await
    }
    async fn canvases_edit(&self, file_id: String, op: api::CanvasEditOp) -> api::Result<()> {
        SlackApi::canvases_edit(self, &file_id, &op).await
    }
    async fn canvases_delete(&self, canvas_id: String) -> api::Result<()> {
        SlackApi::canvases_delete(self, &canvas_id).await
    }
    async fn canvases_access_set(
        &self,
        canvas_id: String,
        access_level: api::CanvasAccessLevel,
        channel_ids: Vec<ChannelId>,
        user_ids: Vec<UserId>,
    ) -> api::Result<()> {
        SlackApi::canvases_access_set(self, &canvas_id, access_level, &channel_ids, &user_ids).await
    }
    async fn canvases_access_delete(
        &self,
        canvas_id: String,
        channel_ids: Vec<ChannelId>,
        user_ids: Vec<UserId>,
    ) -> api::Result<()> {
        SlackApi::canvases_access_delete(self, &canvas_id, &channel_ids, &user_ids).await
    }
    async fn canvas_comments_list(
        &self,
        canvas_id: String,
    ) -> api::Result<Vec<api::CanvasCommentThread>> {
        SlackApi::canvas_comments_list(self, &canvas_id).await
    }
    async fn canvas_comment_post(
        &self,
        canvas_id: String,
        text: String,
        thread_ts: Option<Ts>,
    ) -> api::Result<PostedMessage> {
        SlackApi::canvas_comment_post(self, &canvas_id, &text, thread_ts.as_ref()).await
    }
    async fn quip_thread_archive(&self, channel_id: ChannelId, thread_ts: Ts) -> api::Result<()> {
        SlackApi::quip_thread_archive(self, &channel_id, &thread_ts).await
    }
    async fn quip_thread_unarchive(&self, channel_id: ChannelId, thread_ts: Ts) -> api::Result<()> {
        SlackApi::quip_thread_unarchive(self, &channel_id, &thread_ts).await
    }
    async fn quip_thread_archive_all(&self, channel_id: ChannelId) -> api::Result<()> {
        SlackApi::quip_thread_archive_all(self, &channel_id).await
    }
    async fn fetch_list(&self, file_id: String) -> api::Result<api::SlackListData> {
        SlackApi::fetch_list(self, &file_id).await
    }
    async fn fetch_list_with_meta(
        &self,
        file_id: String,
    ) -> api::Result<(api::SlackListData, api::ListMeta)> {
        SlackApi::fetch_list_with_meta(self, &file_id).await
    }
    async fn team_connections(
        &self,
        channel: ChannelId,
    ) -> api::Result<api::TeamConnectionsResponse> {
        SlackApi::conversations_team_connections(self, &channel).await
    }
    async fn lists_create(
        &self,
        name: String,
        description: Option<String>,
        channel: Option<ChannelId>,
    ) -> api::Result<String> {
        SlackApi::lists_create(self, &name, description.as_deref(), channel.as_ref()).await
    }
    async fn lists_records_create(
        &self,
        list_id: String,
        initial_fields: Vec<api::ListCellInput>,
    ) -> api::Result<api::SlackListRow> {
        SlackApi::lists_records_create(self, &list_id, &initial_fields, None).await
    }
    async fn lists_cells_update(
        &self,
        list_id: String,
        row_id: String,
        cells: Vec<api::ListCellInput>,
    ) -> api::Result<()> {
        SlackApi::lists_cells_update(self, &list_id, &row_id, &cells).await
    }
    async fn lists_records_delete(&self, list_id: String, row_id: String) -> api::Result<()> {
        SlackApi::lists_records_delete(self, &list_id, &row_id).await
    }
    async fn lists_add_to_list(
        &self,
        list_id: String,
        channel: ChannelId,
        ts: Ts,
    ) -> api::Result<String> {
        SlackApi::lists_add_to_list(self, &list_id, &channel, &ts).await
    }
    async fn lists_records_archive(&self, list_id: String, row_id: String) -> api::Result<()> {
        SlackApi::lists_records_archive(self, &list_id, &row_id).await
    }
    async fn lists_access_set(
        &self,
        list_id: String,
        access_level: api::ListAccessLevel,
        channel_ids: Vec<ChannelId>,
        user_ids: Vec<UserId>,
    ) -> api::Result<()> {
        SlackApi::lists_access_set(self, &list_id, access_level, &channel_ids, &user_ids).await
    }
    async fn lists_access_delete(
        &self,
        list_id: String,
        channel_ids: Vec<ChannelId>,
        user_ids: Vec<UserId>,
    ) -> api::Result<api::ListAccessDeleteResult> {
        SlackApi::lists_access_delete(self, &list_id, &channel_ids, &user_ids).await
    }
    async fn lists_get_threads_for_record(
        &self,
        list_id: String,
        record_id: String,
    ) -> api::Result<Vec<Message>> {
        SlackApi::lists_get_threads_for_record(self, &list_id, &record_id).await
    }
    async fn load_app_home(&self, channel: ChannelId) -> api::Result<api::AppHomeResponse> {
        helpers::load_app_home(self, channel).await
    }
    async fn open_app_home(
        &self,
        app_id: String,
        team_id: String,
    ) -> api::Result<Option<ChannelId>> {
        self.apps_home_open(&app_id, &team_id).await
    }
    async fn trip_workflow_trigger(
        &self,
        url: String,
        context: serde_json::Value,
    ) -> api::Result<api::WorkflowTriggerTripResponse> {
        self.workflows_triggers_trip(&url, &context).await
    }
    async fn workflow_trigger_info(
        &self,
        trigger_id: String,
    ) -> api::Result<api::WorkflowTriggerInfo> {
        self.workflows_triggers_info(&trigger_id).await
    }
    async fn views_submit(
        &self,
        view_id: String,
        hash: Option<String>,
        state_values: serde_json::Value,
    ) -> api::Result<api::ViewSubmitResponse> {
        SlackApi::views_submit(self, &view_id, hash.as_deref(), &state_values).await
    }
    async fn views_close(
        &self,
        view_id: String,
        root_view_id: Option<String>,
        hash: Option<String>,
    ) -> api::Result<()> {
        SlackApi::views_close(self, &view_id, root_view_id.as_deref(), hash.as_deref()).await
    }
    async fn block_suggestions(
        &self,
        req: BlockSuggestionsRequest<'_>,
    ) -> api::Result<Vec<(String, String)>> {
        self.blocks_suggestions_for(&req).await
    }
    async fn attachment_suggestions(
        &self,
        service_id: BotId,
        payload: api::AttachmentSuggestionPayload,
    ) -> api::Result<Vec<(String, String)>> {
        self.chat_attachment_suggestion(&service_id, &payload).await
    }
    async fn dialog_get(&self, dialog_id: String) -> api::Result<slackless_types::LegacyDialog> {
        SlackApi::dialog_get(self, &dialog_id).await
    }
    async fn dialog_submit(
        &self,
        dialog_id: String,
        submission: serde_json::Value,
    ) -> api::Result<api::DialogSubmitResponse> {
        SlackApi::dialog_submit(self, &dialog_id, &submission).await
    }
    async fn dialog_select_suggestion(
        &self,
        dialog_id: String,
        name: String,
        value: String,
    ) -> api::Result<Vec<(String, String)>> {
        SlackApi::dialog_select_suggestion(self, &dialog_id, &name, &value).await
    }
    async fn dialog_notify_cancel(&self, dialog_id: String) -> api::Result<()> {
        SlackApi::dialog_notify_cancel(self, &dialog_id).await
    }
    async fn calls_info(&self, call_id: String) -> api::Result<api::CallInfo> {
        SlackApi::calls_info(self, &call_id).await
    }
}

#[deny(clippy::missing_trait_methods)]
impl HuddleBackend for SlackApi {
    async fn huddle_backgrounds(&self) -> api::Result<Vec<api::HuddleBackground>> {
        self.huddles_list_backgrounds().await
    }
    async fn rooms_join(&self, channel: ChannelId) -> api::Result<api::RoomJoinResponse> {
        SlackApi::rooms_join(self, &channel, None, None).await
    }
    async fn rooms_notify_member(&self, channel: ChannelId, user: UserId) -> api::Result<()> {
        SlackApi::rooms_notify_member(self, &channel, &user).await
    }
    async fn rooms_get_link(&self, workspace: TeamId, channel: ChannelId) -> api::Result<String> {
        helpers::rooms_get_link(self, workspace, channel).await
    }
    async fn rooms_rename(&self, room_id: String, name: String) -> api::Result<()> {
        SlackApi::rooms_rename(self, &room_id, &name).await
    }
    async fn rooms_start_transcription(&self, call_id: String) -> api::Result<()> {
        SlackApi::rooms_start_transcription(self, &call_id).await
    }
    async fn rooms_stop_transcription(&self, call_id: String) -> api::Result<()> {
        SlackApi::rooms_stop_transcription(self, &call_id).await
    }
    async fn rooms_invite_response(
        &self,
        channel: ChannelId,
        room_id: String,
        response: String,
    ) -> api::Result<()> {
        SlackApi::rooms_invite_response(self, &channel, &room_id, &response).await
    }
    async fn huddles_update_background(
        &self,
        huddle_id: String,
        background_id: String,
    ) -> api::Result<()> {
        SlackApi::huddles_update_background(self, &huddle_id, &background_id).await
    }
}

#[cfg(test)]
mod tests {
    use wiremock::matchers::{body_string_contains, method as http_method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;

    async fn mock_api() -> (MockServer, SlackApi) {
        let server = MockServer::start().await;
        let api = SlackApi::new(&format!("{}/api/", server.uri()), "xoxc-test", "xoxd-test")
            .expect("api")
            .with_edge_base(&format!("{}/cache/", server.uri()))
            .expect("edge base");
        (server, api)
    }

    async fn mount_ok(server: &MockServer, endpoint: &str, body: serde_json::Value) {
        Mock::given(http_method("POST"))
            .and(path(format!("/api/{endpoint}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn helpers_handle_edge_search_partial_failure_and_auth_expiry() {
        // 1. Users succeeds, channels fails with non-auth error -> partial results kept.
        let (server, api) = mock_api().await;
        Mock::given(http_method("POST"))
            .and(path("/cache/T1/users/search"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "ok": true,
                "results": [{ "id": "U1", "name": "ada" }]
            })))
            .mount(&server)
            .await;
        Mock::given(http_method("POST"))
            .and(path("/cache/T1/channels/search"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "ok": false,
                "error": "internal_error"
            })))
            .mount(&server)
            .await;
        let res = CollabBackend::edge_search(&api, TeamId::from("T1"), "ada".into())
            .await
            .expect("partial edge_search (users ok)");
        assert_eq!(res.users.len(), 1);
        assert!(res.channels.is_empty());

        // 2. Symmetric partial failure: users fails, channels succeeds -> channels kept.
        let (server_sym, api_sym) = mock_api().await;
        Mock::given(http_method("POST"))
            .and(path("/cache/T1/users/search"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "ok": false,
                "error": "internal_error"
            })))
            .mount(&server_sym)
            .await;
        Mock::given(http_method("POST"))
            .and(path("/cache/T1/channels/search"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "ok": true,
                "results": [{ "id": "C1", "name": "eng" }]
            })))
            .mount(&server_sym)
            .await;
        let sym = CollabBackend::edge_search(&api_sym, TeamId::from("T1"), "eng".into())
            .await
            .expect("partial edge_search (channels ok)");
        assert!(sym.users.is_empty());
        assert_eq!(sym.channels.len(), 1);

        // 3. Auth expiry on either branch propagates error immediately.
        let (server2, api2) = mock_api().await;
        Mock::given(http_method("POST"))
            .and(path("/cache/T1/users/search"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "ok": true,
                "results": []
            })))
            .mount(&server2)
            .await;
        Mock::given(http_method("POST"))
            .and(path("/cache/T1/channels/search"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "ok": false,
                "error": "invalid_auth"
            })))
            .mount(&server2)
            .await;
        let err = CollabBackend::edge_search(&api2, TeamId::from("T1"), "ada".into())
            .await
            .expect_err("auth error must propagate");
        assert!(err.is_auth_expired());

        // 4. Both non-auth failures propagate error.
        let (server3, api3) = mock_api().await;
        for p in ["/cache/T1/users/search", "/cache/T1/channels/search"] {
            Mock::given(http_method("POST"))
                .and(path(p))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "ok": false,
                    "error": "service_unavailable"
                })))
                .mount(&server3)
                .await;
        }
        assert!(
            CollabBackend::edge_search(&api3, TeamId::from("T1"), "ada".into())
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn helpers_handle_app_home_rooms_link_and_create_canvas_errors() {
        // 1. load_app_home skips dispatchOpenEvent when home_tab_enabled=false.
        let (server_off, api_off) = mock_api().await;
        mount_ok(
            &server_off,
            "conversations.info",
            serde_json::json!({ "ok": true, "app_home": { "home_tab_enabled": false } }),
        )
        .await;
        Mock::given(http_method("POST"))
            .and(path("/api/apps.home.dispatchOpenEvent"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({ "ok": true })),
            )
            .expect(0)
            .mount(&server_off)
            .await;
        let home_off = CollabBackend::load_app_home(&api_off, ChannelId::from("DAPP"))
            .await
            .expect("home_tab_enabled=false");
        assert!(!home_off.home_tab_enabled);

        // 2. load_app_home swallows non-auth dispatchOpenEvent error, propagates auth expiry.
        let (server, api) = mock_api().await;
        mount_ok(
            &server,
            "conversations.info",
            serde_json::json!({
                "ok": true,
                "app_home": { "home_tab_enabled": true, "messages_tab_enabled": true }
            }),
        )
        .await;
        mount_ok(
            &server,
            "apps.home.dispatchOpenEvent",
            serde_json::json!({ "ok": false, "error": "not_in_channel" }),
        )
        .await;
        let home = CollabBackend::load_app_home(&api, ChannelId::from("DAPP"))
            .await
            .expect("non-auth dispatch error swallowed");
        assert!(home.home_tab_enabled);

        let (server2, api2) = mock_api().await;
        mount_ok(
            &server2,
            "conversations.info",
            serde_json::json!({ "ok": true, "app_home": { "home_tab_enabled": true } }),
        )
        .await;
        mount_ok(
            &server2,
            "apps.home.dispatchOpenEvent",
            serde_json::json!({ "ok": false, "error": "token_revoked" }),
        )
        .await;
        let err = CollabBackend::load_app_home(&api2, ChannelId::from("DAPP"))
            .await
            .expect_err("auth expiry propagates");
        assert!(err.is_auth_expired());

        // 3. rooms_get_link passes through returned link, falls back on non-auth failure, propagates auth expiry.
        mount_ok(
            &server_off,
            "rooms.getLink",
            serde_json::json!({ "ok": true, "link": "https://app.slack.com/huddle/T1/C1/custom" }),
        )
        .await;
        assert_eq!(
            HuddleBackend::rooms_get_link(&api_off, TeamId::from("T1"), ChannelId::from("C1"))
                .await
                .expect("returned link"),
            "https://app.slack.com/huddle/T1/C1/custom"
        );

        mount_ok(
            &server,
            "rooms.getLink",
            serde_json::json!({ "ok": false, "error": "not_allowed" }),
        )
        .await;
        let url = HuddleBackend::rooms_get_link(&api, TeamId::from("T1"), ChannelId::from("C1"))
            .await
            .expect("fallback huddle link");
        assert_eq!(url, "https://app.slack.com/huddle/T1/C1");

        mount_ok(
            &server2,
            "rooms.getLink",
            serde_json::json!({ "ok": false, "error": "invalid_auth" }),
        )
        .await;
        let err = HuddleBackend::rooms_get_link(&api2, TeamId::from("T1"), ChannelId::from("C1"))
            .await
            .expect_err("auth expiry propagates");
        assert!(err.is_auth_expired());

        // 4. create_canvas rejects blank canvas_id and trims padded valid ids.
        mount_ok(
            &server,
            "conversations.canvases.create",
            serde_json::json!({ "ok": true, "canvas_id": "   " }),
        )
        .await;
        let err = CollabBackend::create_canvas(&api, ChannelId::from("C1"))
            .await
            .expect_err("blank canvas_id");
        assert!(matches!(err, api::ApiError::Slack(ref c) if c == "missing_canvas_id"));

        mount_ok(
            &server_off,
            "conversations.canvases.create",
            serde_json::json!({ "ok": true, "canvas_id": "  F_CAN1  " }),
        )
        .await;
        assert_eq!(
            CollabBackend::create_canvas(&api_off, ChannelId::from("C1"))
                .await
                .expect("trimmed canvas_id"),
            "F_CAN1"
        );
    }

    #[tokio::test]
    async fn helper_request_shapes_match_slack_api_contracts() {
        let (server, api) = mock_api().await;
        let ch = ChannelId::from("C1");
        let ts = Ts::from("1700000001.000100");

        // channel_memberships sends public+private channel types and exclude_archived=true.
        Mock::given(http_method("POST"))
            .and(path("/api/users.conversations"))
            .and(body_string_contains(
                "types=public_channel%2Cprivate_channel",
            ))
            .and(body_string_contains("exclude_archived=true"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "ok": true,
                "channels": [{ "id": "C1", "name": "general" }]
            })))
            .expect(1)
            .mount(&server)
            .await;
        assert_eq!(
            WorkspaceBackend::channel_memberships(&api)
                .await
                .expect("memberships")
                .len(),
            1
        );

        // latest_message sends limit=1; recent_history(5) sends limit=5.
        Mock::given(http_method("POST"))
            .and(path("/api/conversations.history"))
            .and(body_string_contains("limit=1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "ok": true,
                "messages": [{ "ts": "1700000001.000100", "text": "latest" }]
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(http_method("POST"))
            .and(path("/api/conversations.history"))
            .and(body_string_contains("limit=5"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "ok": true,
                "messages": [{ "ts": "1700000001.000100", "text": "m1" }]
            })))
            .expect(1)
            .mount(&server)
            .await;
        assert!(
            MessagingBackend::latest_message(&api, ch.clone())
                .await
                .expect("latest")
                .is_some()
        );
        assert_eq!(
            MessagingBackend::recent_history(&api, ch.clone(), 5)
                .await
                .expect("recent")
                .len(),
            1
        );

        // open_dm joins multiple users with a comma.
        Mock::given(http_method("POST"))
            .and(path("/api/conversations.open"))
            .and(body_string_contains("users=U1%2CU2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "ok": true,
                "channel": { "id": "G1", "is_mpim": true }
            })))
            .expect(1)
            .mount(&server)
            .await;
        assert_eq!(
            ChannelsBackend::open_dm(&api, vec![UserId::from("U1"), UserId::from("U2")])
                .await
                .expect("open_dm")
                .id
                .as_str(),
            "G1"
        );

        // move_channel sends insert payload and omits remove when None.
        Mock::given(http_method("POST"))
            .and(path("/api/users.channelSections.channels.bulkUpdate"))
            .and(body_string_contains("insert="))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({ "ok": true })),
            )
            .expect(1)
            .mount(&server)
            .await;
        ChannelsBackend::move_channel(&api, Some(("L1".into(), ch.clone())), None)
            .await
            .expect("move_channel");

        // set_pinned routes true -> pins.add, false -> pins.remove.
        Mock::given(http_method("POST"))
            .and(path("/api/pins.add"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({ "ok": true })),
            )
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(http_method("POST"))
            .and(path("/api/pins.remove"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({ "ok": true })),
            )
            .expect(1)
            .mount(&server)
            .await;
        MessagingBackend::set_pinned(&api, ch.clone(), ts.clone(), true)
            .await
            .expect("pin");
        MessagingBackend::set_pinned(&api, ch.clone(), ts, false)
            .await
            .expect("unpin");

        // files uses count=100 for channel scope and count=200 for workspace scope.
        Mock::given(http_method("POST"))
            .and(path("/api/files.list"))
            .and(body_string_contains("count=100"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "ok": true,
                "files": [{ "id": "F1", "name": "a.txt" }]
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(http_method("POST"))
            .and(path("/api/files.list"))
            .and(body_string_contains("count=200"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "ok": true,
                "files": [{ "id": "F1" }, { "id": "F2" }]
            })))
            .expect(1)
            .mount(&server)
            .await;
        assert_eq!(
            FilesBackend::files(
                &api,
                FilesFilter {
                    channel: Some(ch),
                    ..Default::default()
                }
            )
            .await
            .expect("ch files")
            .len(),
            1
        );
        assert_eq!(
            FilesBackend::files(&api, FilesFilter::default())
                .await
                .expect("ws files")
                .len(),
            2
        );
    }
}
