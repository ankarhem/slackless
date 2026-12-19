//! Messaging, Block Kit actions/modals, reactions, users, DND, sections, and search.

use super::*;

impl SlackApi {
    /// `chat.postMessage` in the web client's wire format: `blocks` JSON, a fresh UUID
    /// `client_msg_id` for server-side dedup, `unfurl=[]`. Set `thread_ts` to reply in a thread;
    /// `reply_broadcast` also posts the reply to the channel.
    pub async fn chat_post_message(
        &self,
        channel: &ChannelId,
        content: &MessageContent,
        thread_ts: Option<&Ts>,
        reply_broadcast: bool,
    ) -> Result<PostedMessage> {
        self.chat_post_message_with_client_msg_id(
            channel,
            content,
            thread_ts,
            reply_broadcast,
            None,
        )
        .await
    }

    /// [`Self::chat_post_message`] under a caller-minted `client_msg_id` ([`new_client_msg_id`]);
    /// `None` mints a fresh one. Retrying a send under the id of its first attempt lets Slack drop
    /// the duplicate when that attempt was accepted but its response never arrived.
    pub async fn chat_post_message_with_client_msg_id(
        &self,
        channel: &ChannelId,
        content: &MessageContent,
        thread_ts: Option<&Ts>,
        reply_broadcast: bool,
        client_msg_id: Option<&str>,
    ) -> Result<PostedMessage> {
        let client_msg_id = client_msg_id.map_or_else(new_client_msg_id, str::to_owned);
        let mut params = vec![
            ("channel", channel.to_string()),
            ("type", "message".to_owned()),
            ("client_msg_id", client_msg_id.clone()),
            ("unfurl", "[]".to_owned()),
            ("_x_reason", REASON_MESSAGE_SEND.to_owned()),
            ("_x_mode", MODE_ONLINE.to_owned()),
        ];
        content.push(&mut params)?;
        if let Some(thread_ts) = thread_ts {
            params.push(("thread_ts", thread_ts.to_string()));
            if reply_broadcast {
                params.push(("reply_broadcast", "true".to_owned()));
            }
        }
        let mut posted = self
            .call::<PostedMessage>(method::CHAT_POST_MESSAGE, params)
            .await?
            .data;
        posted.backfill_message();
        posted.client_msg_id = Some(client_msg_id);
        Ok(posted)
    }

    /// `chat.command` in the web client's wire format: the arguments as one `rich_text` block
    /// (omitted when there are none) and a fresh client token. Slack answers on the
    /// websocket: a posted message, an ephemeral (Giphy's preview) or a modal.
    pub async fn chat_command(
        &self,
        channel: &ChannelId,
        command: &str,
        args: &str,
        thread_ts: Option<&Ts>,
        team: &TeamId,
    ) -> Result<()> {
        let _ = self
            .chat_command_for_app(channel, command, args, thread_ts, team, None)
            .await?;
        Ok(())
    }

    /// `chat.command` with optional `app_id` disambiguation (`F-COLLAB-686`) and parsed optional
    /// inline response (`F-COLLAB-684`).
    pub async fn chat_command_for_app(
        &self,
        channel: &ChannelId,
        command: &str,
        args: &str,
        thread_ts: Option<&Ts>,
        team: &TeamId,
        app_id: Option<&str>,
    ) -> Result<CommandResponse> {
        let token = client_token();
        self.chat_command_with_token((channel, thread_ts, team), (command, args, app_id), &token)
            .await
    }

    /// [`Self::chat_command_for_app`] with a caller-supplied `client_token` so incoming
    /// `dialog_opened` / `view_opened` frames can be matched to this client.
    pub async fn chat_command_with_token(
        &self,
        target: (&ChannelId, Option<&Ts>, &TeamId),
        invocation: (&str, &str, Option<&str>),
        token: &str,
    ) -> Result<CommandResponse> {
        let (channel, thread_ts, team) = target;
        let (command, args, app_id) = invocation;
        let mut params = vec![
            ("command", command.to_owned()),
            ("disp", command.to_owned()),
        ];
        if let Some(app_id) = app_id.filter(|s| !s.trim().is_empty()) {
            params.push(("app_id", app_id.to_owned()));
        }
        if !args.is_empty() {
            let blocks: [Block; 1] = [RichTextBlock::plain_text(args.to_owned()).into()];
            params.push(("blocks", serde_json::to_string(&blocks)?));
        }
        params.push(("channel", channel.to_string()));
        params.push(("client_token", token.to_owned()));
        if let Some(thread_ts) = thread_ts {
            params.push(("thread_ts", thread_ts.to_string()));
        }
        params.extend([
            ("team_id", team.to_string()),
            ("_x_reason", REASON_COMMAND.to_owned()),
            ("_x_mode", MODE_ONLINE.to_owned()),
        ]);
        Ok(self
            .call::<CommandResponse>(method::CHAT_COMMAND, params)
            .await?
            .data)
    }

    /// `blocks.actions`: a Block Kit interaction dispatched to the app (`bot`, `app_id`) that
    /// posted the message. `action` is the element as the message declared it plus its
    /// `block_id`. Slack answers on the websocket: the message changed or deleted, a message
    /// posted.
    pub async fn blocks_actions(
        &self,
        bot: &BotId,
        app_id: &str,
        team: &TeamId,
        action: &Value,
        container: &ActionContainer,
    ) -> Result<()> {
        let token = client_token();
        self.blocks_actions_with_token(bot, app_id, team, action, container, &token)
            .await
    }

    /// [`Self::blocks_actions`] using a caller-supplied `client_token` so incoming websocket
    /// `dialog_opened` / `view_opened` frames can be matched to this client's action.
    pub async fn blocks_actions_with_token(
        &self,
        bot: &BotId,
        app_id: &str,
        team: &TeamId,
        action: &Value,
        container: &ActionContainer,
        token: &str,
    ) -> Result<()> {
        let params = vec![
            ("service_id", bot.to_string()),
            ("app_id", app_id.to_owned()),
            ("service_team_id", team.to_string()),
            ("actions", serde_json::to_string(&[action])?),
            ("container", container.json().to_string()),
            ("client_token", token.to_owned()),
            ("state", r#"{"values":{}}"#.to_owned()),
            ("_x_reason", REASON_BLOCK_ACTION.to_owned()),
            ("_x_mode", MODE_ONLINE.to_owned()),
        ];
        self.call_ok(method::BLOCKS_ACTIONS, params).await
    }

    /// `chat.attachmentAction`: dispatch a legacy interactive attachment button click or select
    /// pick (`attachments[].actions`, `F-COLLAB-654`). Effects arrive on the websocket.
    pub async fn chat_attachment_action(
        &self,
        service_id: &BotId,
        payload: &AttachmentActionPayload,
    ) -> Result<()> {
        let token = client_token();
        self.chat_attachment_action_with_token(service_id, payload, &token)
            .await
    }

    /// [`Self::chat_attachment_action`] using a caller-supplied `client_token` so incoming
    /// `dialog_opened` frames are matched to this client.
    pub async fn chat_attachment_action_with_token(
        &self,
        service_id: &BotId,
        payload: &AttachmentActionPayload,
        token: &str,
    ) -> Result<()> {
        let params = vec![
            ("service_id", service_id.to_string()),
            ("payload", payload.json().to_string()),
            ("client_token", token.to_owned()),
            ("_x_mode", MODE_ONLINE.to_owned()),
        ];
        self.call_ok(method::CHAT_ATTACHMENT_ACTION, params).await
    }

    /// `chat.attachmentSuggestion`: fetch dynamic option suggestions for a legacy interactive
    /// attachment select menu (`data_source: "external"`, `docs/research/api-apps-blocks.md`).
    pub async fn chat_attachment_suggestion(
        &self,
        service_id: &BotId,
        payload: &AttachmentSuggestionPayload,
    ) -> Result<Vec<(String, String)>> {
        let params = vec![
            ("service_id", service_id.to_string()),
            ("payload", payload.json().to_string()),
            ("client_token", client_token()),
            ("_x_mode", MODE_ONLINE.to_owned()),
        ];
        let raw: Value = self
            .call(method::CHAT_ATTACHMENT_SUGGESTION, params)
            .await?
            .data;
        Ok(parse_suggestion_options(&raw))
    }

    /// `dialog.get`: fetch a legacy interactive dialog after receiving `dialog_opened`.
    pub async fn dialog_get(&self, dialog_id: &str) -> Result<slackless_types::LegacyDialog> {
        #[derive(Deserialize)]
        struct DialogGetResp {
            #[serde(default)]
            dialog: slackless_types::LegacyDialog,
        }
        let params = vec![
            ("dialog_id", dialog_id.to_owned()),
            ("client_token", client_token()),
            ("_x_mode", MODE_ONLINE.to_owned()),
        ];
        Ok(self
            .call::<DialogGetResp>(method::DIALOG_GET, params)
            .await?
            .data
            .dialog)
    }

    /// `dialog.submit`: submit values for a legacy interactive dialog, returning validation errors
    /// when the app rejects specific fields (`docs/research/api-apps-blocks.md`).
    pub async fn dialog_submit(
        &self,
        dialog_id: &str,
        submission: &Value,
    ) -> Result<DialogSubmitResponse> {
        let params = vec![
            ("dialog_id", dialog_id.to_owned()),
            ("submission", submission.to_string()),
            ("client_token", client_token()),
            ("_x_mode", MODE_ONLINE.to_owned()),
        ];
        let raw = self.call_raw_json(method::DIALOG_SUBMIT, params).await?;
        parse_dialog_submit_response(&raw)
    }

    /// `dialog.selectSuggestion`: fetch external select options inside a legacy interactive dialog.
    pub async fn dialog_select_suggestion(
        &self,
        dialog_id: &str,
        name: &str,
        value: &str,
    ) -> Result<Vec<(String, String)>> {
        let params = vec![
            ("dialog_id", dialog_id.to_owned()),
            ("name", name.to_owned()),
            ("value", value.to_owned()),
            ("client_token", client_token()),
            ("_x_mode", MODE_ONLINE.to_owned()),
        ];
        let raw: Value = self
            .call(method::DIALOG_SELECT_SUGGESTION, params)
            .await?
            .data;
        Ok(parse_suggestion_options(&raw))
    }

    /// `dialog.notifyCancel`: notify an app that the user cancelled a legacy interactive dialog
    /// (`notify_on_cancel == true`).
    pub async fn dialog_notify_cancel(&self, dialog_id: &str) -> Result<()> {
        let params = vec![
            ("dialog_id", dialog_id.to_owned()),
            ("client_token", client_token()),
            ("_x_mode", MODE_ONLINE.to_owned()),
        ];
        self.call_ok(method::DIALOG_NOTIFY_CANCEL, params).await
    }

    /// `blocks.suggestions`: fetch dynamic option suggestions for `external_select` /
    /// `multi_external_select` elements (`F-COLLAB-786`).
    pub async fn blocks_suggestions_for(
        &self,
        req: &BlockSuggestionsRequest<'_>,
    ) -> Result<Vec<(String, String)>> {
        let params = vec![
            ("service_id", req.bot.to_string()),
            ("app_id", req.app_id.to_owned()),
            ("service_team_id", req.team.to_string()),
            ("action_id", req.action_id.to_owned()),
            ("block_id", req.block_id.to_owned()),
            ("value", req.value.to_owned()),
            ("container", req.container.json().to_string()),
            ("client_token", client_token()),
            ("_x_mode", MODE_ONLINE.to_owned()),
        ];
        let raw: Value = self.call(method::BLOCKS_SUGGESTIONS, params).await?.data;
        Ok(parse_suggestion_options(&raw))
    }

    /// `views.submit`: submit a Block Kit modal view's `state.values` back to the app
    /// (`F-COLLAB-605..612`), returning the parsed `response_action` (`push`, `update`, `clear`,
    /// `errors`, or default close).
    pub async fn views_submit(
        &self,
        view_id: &str,
        hash: Option<&str>,
        state_values: &Value,
    ) -> Result<ViewSubmitResponse> {
        let mut params = vec![
            ("client_token", client_token()),
            ("view_id", view_id.to_owned()),
            (
                "state",
                serde_json::json!({ "values": state_values }).to_string(),
            ),
            ("_x_reason", "submit-view".to_owned()),
            ("_x_mode", MODE_ONLINE.to_owned()),
        ];
        if let Some(hash) = hash {
            params.push(("hash", hash.to_owned()));
        }
        let raw = self.call_raw_json(method::VIEWS_SUBMIT, params).await?;
        parse_view_submit_response(&raw)
    }

    /// `views.close`: notify Slack that the user dismissed a Block Kit modal (`notify_on_close`).
    pub async fn views_close(
        &self,
        view_id: &str,
        root_view_id: Option<&str>,
        hash: Option<&str>,
    ) -> Result<()> {
        let mut params = vec![
            ("client_token", client_token()),
            ("view_id", view_id.to_owned()),
            ("_x_mode", MODE_ONLINE.to_owned()),
        ];
        if let Some(root_view_id) = root_view_id.filter(|s| !s.is_empty()) {
            params.push(("root_view_id", root_view_id.to_owned()));
        }
        if let Some(hash) = hash {
            params.push(("hash", hash.to_owned()));
        }
        self.call_ok(method::VIEWS_CLOSE, params).await
    }

    /// `bots.info`: a bot's profile (name, icons, app) for messages that carry only its id.
    pub async fn bots_info(&self, bot: &BotId) -> Result<BotProfile> {
        #[derive(Deserialize)]
        struct BotInfo {
            bot: BotProfile,
        }
        let params = vec![("bot", bot.to_string())];
        Ok(self
            .call::<BotInfo>(method::BOTS_INFO, params)
            .await?
            .data
            .bot)
    }

    /// `chat.update`: replaces the text and blocks of message `ts`.
    pub async fn chat_update(
        &self,
        channel: &ChannelId,
        ts: &Ts,
        content: &MessageContent,
    ) -> Result<PostedMessage> {
        let mut params = vec![
            ("channel", channel.to_string()),
            ("ts", ts.to_string()),
            ("_x_mode", MODE_ONLINE.to_owned()),
        ];
        content.push(&mut params)?;
        let mut posted: PostedMessage = self.call(method::CHAT_UPDATE, params).await?.data;
        if posted.ts.as_str().is_empty() {
            posted.ts = ts.clone();
        }
        posted.backfill_message();
        Ok(posted)
    }

    /// `chat.delete`.
    pub async fn chat_delete(&self, channel: &ChannelId, ts: &Ts) -> Result<()> {
        let params = vec![
            ("channel", channel.to_string()),
            ("ts", ts.to_string()),
            ("_x_mode", MODE_ONLINE.to_owned()),
        ];
        self.call_ok(method::CHAT_DELETE, params).await
    }

    /// `chat.scheduleMessage`: queue a message for delivery at unix timestamp `post_at`.
    /// Falls back transparently to Slack's web-client `drafts.create` (`date_scheduled`) when
    /// Slack returns `not_allowed_token_type` (standard on `xoxc-` session tokens).
    pub async fn chat_schedule_message(
        &self,
        channel: &ChannelId,
        post_at: u64,
        content: &MessageContent,
        thread_ts: Option<&Ts>,
    ) -> Result<ScheduledMessageCreated> {
        if self.uses_drafts_schedule() {
            return self
                .drafts_create_scheduled(channel, post_at, content, thread_ts)
                .await;
        }
        let mut params = vec![
            ("channel", channel.to_string()),
            ("post_at", post_at.to_string()),
            ("_x_mode", MODE_ONLINE.to_owned()),
        ];
        if let Some(thread_ts) = thread_ts {
            params.push(("thread_ts", thread_ts.to_string()));
        }
        content.push(&mut params)?;
        match self.call(method::CHAT_SCHEDULE_MESSAGE, params).await {
            Ok(resp) => Ok(resp.data),
            Err(ApiError::Slack(ref code)) if code == "not_allowed_token_type" => {
                self.mark_drafts_schedule();
                self.drafts_create_scheduled(channel, post_at, content, thread_ts)
                    .await
            }
            Err(e) => Err(e),
        }
    }

    /// `chat.scheduledMessages.list`: pending scheduled messages (all channels when `None`).
    /// Falls back transparently to `drafts.list` (`date_scheduled > 0`) on `not_allowed_token_type`.
    pub async fn chat_scheduled_messages_list(
        &self,
        channel: Option<&ChannelId>,
    ) -> Result<Vec<ScheduledMessage>> {
        if self.uses_drafts_schedule() {
            return self.drafts_list_scheduled(channel).await;
        }
        let mut all = Vec::new();
        let mut cursor: Option<String> = None;
        let mut seen = std::collections::HashSet::new();
        for _ in 0..100 {
            let mut params = vec![("limit", "100".to_owned())];
            if let Some(channel) = channel {
                params.push(("channel", channel.to_string()));
            }
            if let Some(ref c) = cursor {
                params.push(("cursor", c.clone()));
            }
            match self
                .call::<ScheduledMessagesList>(method::CHAT_SCHEDULED_MESSAGES_LIST, params)
                .await
            {
                Ok(resp) => {
                    let next = resp.next_cursor().map(str::to_owned);
                    all.extend(resp.data.scheduled_messages);
                    match next {
                        Some(c) if !c.is_empty() && seen.insert(c.clone()) => cursor = Some(c),
                        _ => break,
                    }
                }
                Err(ApiError::Slack(ref code))
                    if code == "not_allowed_token_type" && all.is_empty() =>
                {
                    self.mark_drafts_schedule();
                    return self.drafts_list_scheduled(channel).await;
                }
                Err(e) => return Err(e),
            }
        }
        Ok(all)
    }

    /// `chat.deleteScheduledMessage`: cancel a pending scheduled message.
    /// Routes Slack web-client draft IDs (`Dr…`) and `not_allowed_token_type` responses to
    /// `drafts.delete`.
    pub async fn chat_delete_scheduled_message(
        &self,
        channel: &ChannelId,
        scheduled_message_id: &str,
    ) -> Result<()> {
        // A scheduled draft's token is only in `drafts.list`.
        let draft = DraftHandle {
            id: scheduled_message_id.to_owned(),
            last_updated_ts: None,
        };
        if self.uses_drafts_schedule() || scheduled_message_id.starts_with("Dr") {
            return self.drafts_delete(&draft).await;
        }
        let params = vec![
            ("channel", channel.to_string()),
            ("scheduled_message_id", scheduled_message_id.to_owned()),
        ];
        match self
            .call_ok(method::CHAT_DELETE_SCHEDULED_MESSAGE, params)
            .await
        {
            Ok(()) => Ok(()),
            Err(ApiError::Slack(ref code)) if code == "not_allowed_token_type" => {
                self.mark_drafts_schedule();
                self.drafts_delete(&draft).await
            }
            Err(e) => Err(e),
        }
    }

    /// `reactions.add`. `name` may include surrounding colons and a `::skin-tone-N` suffix.
    pub async fn reactions_add(&self, channel: &ChannelId, ts: &Ts, name: &str) -> Result<()> {
        self.reaction(method::REACTIONS_ADD, channel, ts, name)
            .await
    }

    /// `reactions.remove`.
    pub async fn reactions_remove(&self, channel: &ChannelId, ts: &Ts, name: &str) -> Result<()> {
        self.reaction(method::REACTIONS_REMOVE, channel, ts, name)
            .await
    }

    async fn reaction(&self, method: &str, channel: &ChannelId, ts: &Ts, name: &str) -> Result<()> {
        let params = vec![
            ("channel", channel.to_string()),
            ("timestamp", ts.to_string()),
            ("name", name.trim_matches(':').to_owned()),
            ("_x_reason", REASON_REACTION.to_owned()),
        ];
        self.call_ok(method, params).await
    }

    /// `users.prefs.setNotifications`: write a per-channel notification preference override.
    pub async fn users_prefs_set_notifications(
        &self,
        channel: &ChannelId,
        name: &str,
        value: &str,
    ) -> Result<()> {
        let params = vec![
            ("name", name.to_owned()),
            ("value", value.to_owned()),
            ("channel_id", channel.to_string()),
            // A per-channel override, as the web client sends it (`prefs-store`).
            ("global", "false".to_owned()),
            ("sync", "false".to_owned()),
        ];
        self.call_ok(method::USERS_PREFS_SET_NOTIFICATIONS, params)
            .await
    }

    /// `users.info`.
    pub async fn users_info(&self, user: &UserId) -> Result<User> {
        let params = vec![("user", user.to_string())];
        Ok(self
            .call::<UserWire>(method::USERS_INFO, params)
            .await?
            .data
            .user)
    }

    /// `users.profile.get`: one user's full profile including custom `fields` and `pronouns`.
    pub async fn users_profile_get(&self, user: &UserId) -> Result<slackless_types::Profile> {
        #[derive(Deserialize)]
        struct Wire {
            profile: slackless_types::Profile,
        }
        let params = vec![
            ("user", user.to_string()),
            ("include_labels", "true".to_owned()),
        ];
        Ok(self
            .call::<Wire>(method::USERS_PROFILE_GET, params)
            .await?
            .data
            .profile)
    }

    /// `team.profile.get`: workspace custom profile field definitions (`id` -> `label`).
    pub async fn team_profile_get(&self) -> Result<HashMap<String, String>> {
        let fields = self.team_profile_get_detailed().await?;
        Ok(fields
            .into_iter()
            .filter(|f| !f.label.is_empty())
            .map(|f| (f.id, f.label))
            .collect())
    }

    /// `team.profile.get`: full field definitions including SCIM / admin lock flags (`F-SHELL-005`).
    pub async fn team_profile_get_detailed(&self) -> Result<Vec<TeamProfileField>> {
        let wire = self
            .call::<TeamProfileWire>(method::TEAM_PROFILE_GET, Vec::new())
            .await?
            .data;
        Ok(parse_team_profile_fields(wire))
    }

    /// `dnd.info`: one user's do-not-disturb schedule and snooze state. Read-only.
    pub async fn dnd_info(&self, user: &UserId) -> Result<DndStatus> {
        let params = vec![("user", user.to_string())];
        Ok(self.call(method::DND_INFO, params).await?.data)
    }

    /// `dnd.info` for the signed-in user (no `user`: Slack defaults to the caller).
    pub async fn self_dnd_info(&self) -> Result<DndStatus> {
        Ok(self.call(method::DND_INFO, Vec::new()).await?.data)
    }

    /// `dnd.setSnooze`: pause the signed-in user's notifications for `num_minutes`.
    pub async fn dnd_set_snooze(&self, num_minutes: u32) -> Result<DndStatus> {
        let params = vec![("num_minutes", num_minutes.to_string())];
        Ok(self.call(method::DND_SET_SNOOZE, params).await?.data)
    }

    /// `dnd.endSnooze`: resume the signed-in user's notifications immediately.
    pub async fn dnd_end_snooze(&self) -> Result<DndStatus> {
        Ok(self.call(method::DND_END_SNOOZE, Vec::new()).await?.data)
    }

    /// `users.getPresence`: one user's current presence. Read-only.
    pub async fn users_get_presence(&self, user: &UserId) -> Result<UserPresence> {
        let params = vec![("user", user.to_string())];
        Ok(self.call(method::USERS_GET_PRESENCE, params).await?.data)
    }

    /// One page of `users.list` (`limit` max 1000).
    pub async fn users_list(
        &self,
        limit: Option<u32>,
        cursor: Option<String>,
    ) -> Result<Page<User>> {
        let mut params = Vec::new();
        if let Some(limit) = limit {
            params.push(("limit", limit.to_string()));
        }
        if let Some(cursor) = cursor {
            params.push(("cursor", cursor));
        }
        let resp = self.call::<MembersWire>(method::USERS_LIST, params).await?;
        Ok(page(resp, |w| w.members))
    }

    /// Every page of `users.list`.
    pub async fn users_list_all(&self) -> Result<Vec<User>> {
        paginate(|cursor| self.users_list(Some(1000), cursor))
            .try_collect()
            .await
    }

    /// `usergroups.list`: the workspace's active `@handle` user groups.
    pub async fn usergroups_list(&self) -> Result<Vec<Usergroup>> {
        let params = vec![
            ("include_count", "true".to_owned()),
            ("include_disabled", "false".to_owned()),
        ];
        #[derive(Deserialize)]
        struct Wire {
            #[serde(default, deserialize_with = "lenient_vec")]
            usergroups: Vec<Usergroup>,
        }
        Ok(self
            .call::<Wire>(method::USERGROUPS_LIST, params)
            .await?
            .data
            .usergroups)
    }

    /// `usergroups.create`: create a workspace `@handle` user group (`F-COLLAB-1161..1163`).
    pub async fn usergroups_create(
        &self,
        name: &str,
        handle: &str,
        description: &str,
        channels: &[ChannelId],
    ) -> Result<Usergroup> {
        let ch_opt = (!channels.is_empty()).then_some(channels);
        self.usergroups_mutate(
            method::USERGROUPS_CREATE,
            None,
            name,
            handle,
            description,
            ch_opt,
        )
        .await
    }

    /// `usergroups.update`: update an existing `@handle` user group's name/handle/description
    /// and optional default channels (`F-COLLAB-1163`, `F-COLLAB-1169`).
    pub async fn usergroups_update(
        &self,
        usergroup: &str,
        name: &str,
        handle: &str,
        description: &str,
        channels: Option<&[ChannelId]>,
    ) -> Result<Usergroup> {
        self.usergroups_mutate(
            method::USERGROUPS_UPDATE,
            Some(usergroup),
            name,
            handle,
            description,
            channels,
        )
        .await
    }

    async fn usergroups_mutate(
        &self,
        endpoint: &str,
        usergroup: Option<&str>,
        name: &str,
        handle: &str,
        description: &str,
        channels: Option<&[ChannelId]>,
    ) -> Result<Usergroup> {
        #[derive(Deserialize)]
        struct Wire {
            usergroup: Usergroup,
        }
        let mut params = Vec::new();
        if let Some(id) = usergroup {
            params.push(("usergroup", id.to_owned()));
        }
        params.push(("name", name.to_owned()));
        let clean_handle = handle.trim().trim_start_matches('@');
        if !clean_handle.is_empty() {
            params.push(("handle", clean_handle.to_owned()));
        }
        let clean_description = description.trim();
        if usergroup.is_some() || !clean_description.is_empty() {
            params.push(("description", clean_description.to_owned()));
        }
        if let Some(channels) = channels {
            let csv = channels
                .iter()
                .map(ChannelId::as_str)
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join(",");
            params.push(("channels", csv));
        }
        Ok(self.call::<Wire>(endpoint, params).await?.data.usergroup)
    }

    /// `usergroups.disable`: disable an existing `@handle` user group.
    pub async fn usergroups_disable(&self, usergroup: &UsergroupId) -> Result<Usergroup> {
        #[derive(Deserialize)]
        struct Wire {
            usergroup: Usergroup,
        }
        let params = vec![("usergroup", usergroup.to_string())];
        Ok(self
            .call::<Wire>("usergroups.disable", params)
            .await?
            .data
            .usergroup)
    }

    /// `usergroups.enable`: re-enable a disabled `@handle` user group.
    pub async fn usergroups_enable(&self, usergroup: &UsergroupId) -> Result<Usergroup> {
        #[derive(Deserialize)]
        struct Wire {
            usergroup: Usergroup,
        }
        let params = vec![("usergroup", usergroup.to_string())];
        Ok(self
            .call::<Wire>("usergroups.enable", params)
            .await?
            .data
            .usergroup)
    }

    /// `usergroups.users.list`: list member user IDs in a `@handle` user group.
    pub async fn usergroups_users_list(&self, usergroup: &UsergroupId) -> Result<Vec<UserId>> {
        #[derive(Deserialize)]
        struct Wire {
            #[serde(default, deserialize_with = "lenient_vec")]
            users: Vec<UserId>,
        }
        let params = vec![("usergroup", usergroup.to_string())];
        Ok(self
            .call::<Wire>("usergroups.users.list", params)
            .await?
            .data
            .users)
    }

    /// `usergroups.users.update`: replace the member list of a `@handle` user group.
    pub async fn usergroups_users_update(
        &self,
        usergroup: &UsergroupId,
        users: &[UserId],
    ) -> Result<Usergroup> {
        #[derive(Deserialize)]
        struct Wire {
            usergroup: Usergroup,
        }
        let joined = users
            .iter()
            .map(UserId::as_str)
            .collect::<Vec<_>>()
            .join(",");
        let params = vec![("usergroup", usergroup.to_string()), ("users", joined)];
        Ok(self
            .call::<Wire>("usergroups.users.update", params)
            .await?
            .data
            .usergroup)
    }

    /// Every page of `users.channelSections.list`: the user's sidebar sections, in the order
    /// Slack returns them (the store applies display order). Unlike most methods, pagination
    /// uses the top-level `cursor`, not `response_metadata.next_cursor`.
    pub async fn users_channel_sections_list(&self) -> Result<Vec<ChannelSection>> {
        let mut sections = Vec::new();
        let mut stream = std::pin::pin!(paginate(|cursor| async move {
            let mut params = Vec::new();
            if let Some(cursor) = cursor {
                params.push(("cursor", cursor));
            }
            let data = self
                .call::<ChannelSectionsWire>(method::USERS_CHANNEL_SECTIONS_LIST, params)
                .await?
                .data;
            Ok(Page {
                items: data
                    .channel_sections
                    .into_iter()
                    .map(ChannelSection::from)
                    .collect(),
                next_cursor: data.cursor,
            })
        }));
        while let Some(section) = stream.try_next().await? {
            merge_section(&mut sections, section);
        }
        Ok(sections)
    }

    /// `users.channelSections.create`: a sidebar section. `emoji` is a bare emoji name; the
    /// key is sent even when empty because Slack rejects a call without it
    /// (docs/research/api-channels.md).
    pub async fn users_channel_sections_create(
        &self,
        name: &str,
        emoji: &str,
    ) -> Result<SectionCreated> {
        let params = vec![("name", name.to_owned()), ("emoji", emoji.to_owned())];
        Ok(self
            .call(method::USERS_CHANNEL_SECTIONS_CREATE, params)
            .await?
            .data)
    }

    /// `users.channelSections.set`: renames a section. Every omitted key is CLEARED, so
    /// `name` and `emoji` must both be sent, with `emoji` read back from
    /// `users.channelSections.list` (`users.channelSections.update` / `.rename` answer
    /// `unknown_method`; docs/research/api-channels.md).
    pub async fn users_channel_sections_set(
        &self,
        channel_section_id: &str,
        name: &str,
        emoji: &str,
    ) -> Result<()> {
        let params = vec![
            ("channel_section_id", channel_section_id.to_owned()),
            ("name", name.to_owned()),
            ("emoji", emoji.to_owned()),
        ];
        self.call_ok(method::USERS_CHANNEL_SECTIONS_SET, params)
            .await
    }

    /// `users.channelSections.delete`: deletes a section; its conversations fall back to
    /// their default buckets.
    pub async fn users_channel_sections_delete(&self, channel_section_id: &str) -> Result<()> {
        let params = vec![("channel_section_id", channel_section_id.to_owned())];
        self.call_ok(method::USERS_CHANNEL_SECTIONS_DELETE, params)
            .await
    }

    /// `users.channelSections.channels.bulkUpdate`: moves channels between sections in one
    /// form-encoded call whose `insert` / `remove` values are JSON strings shaped
    /// `[{"channel_section_id":"L…","channel_ids":["C…"]}]` (docs/research/api-channels.md).
    /// A channel already in a section only moves when `remove` (its source) rides along with
    /// `insert` (its target); each side is omitted when empty, as the observed client does.
    pub async fn users_channel_sections_channels_bulk_update(
        &self,
        insert: Option<(&str, ChannelId)>,
        remove: Option<(&str, ChannelId)>,
    ) -> Result<()> {
        let side = |(section, channel): (&str, ChannelId)| -> Result<String> {
            Ok(serde_json::to_string(&serde_json::json!([{
                "channel_section_id": section,
                "channel_ids": [channel.as_str()],
            }]))?)
        };
        let mut params = Vec::new();
        if let Some(insert) = insert {
            params.push(("insert", side(insert)?));
        }
        if let Some(remove) = remove {
            params.push(("remove", side(remove)?));
        }
        self.call_ok(method::USERS_CHANNEL_SECTIONS_CHANNELS_BULK_UPDATE, params)
            .await
    }

    /// Star or unstar a conversation the way Slack's client does: `stars.add` / `stars.remove`
    /// with only `channel`, after which Slack lists it in the sidebar's Starred section (a
    /// section move into Starred fails `cannot_modify_special_sections`).
    pub async fn set_conversation_starred(&self, channel: &ChannelId, starred: bool) -> Result<()> {
        let method = if starred {
            method::STARS_ADD
        } else {
            method::STARS_REMOVE
        };
        self.call_ok(method, vec![("channel", channel.to_string())])
            .await
    }

    /// `emoji.list`: custom emoji name -> image URL or `alias:<name>`.
    pub async fn emoji_list(&self) -> Result<HashMap<String, String>> {
        Ok(self
            .call::<EmojiWire>(method::EMOJI_LIST, Vec::new())
            .await?
            .data
            .emoji)
    }
}

#[cfg(test)]
mod tests {
    use wiremock::matchers::{method as http_method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;

    #[tokio::test]
    async fn usergroups_update_sends_empty_description_to_clear_it() {
        let server = MockServer::start().await;
        Mock::given(http_method("POST"))
            .and(path("/api/usergroups.update"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "ok": true,
                "usergroup": {
                    "id": "S123",
                    "name": "On-call",
                    "handle": "oncall",
                    "description": ""
                }
            })))
            .expect(1)
            .mount(&server)
            .await;

        Mock::given(http_method("POST"))
            .and(path("/api/usergroups.create"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "ok": true,
                "usergroup": {
                    "id": "S456",
                    "name": "New Group",
                    "handle": "newgroup",
                    "description": ""
                }
            })))
            .expect(1)
            .mount(&server)
            .await;

        let api = SlackApi::new(&format!("{}/api/", server.uri()), "xoxc-test", "xoxd-test")
            .expect("api");
        let updated = api
            .usergroups_update("S123", "On-call", "@oncall", "", None)
            .await
            .expect("usergroups_update");
        assert_eq!(updated.id.as_str(), "S123");

        let created = api
            .usergroups_create("New Group", "newgroup", "   ", &[])
            .await
            .expect("usergroups_create");
        assert_eq!(created.id.as_str(), "S456");

        let reqs = server.received_requests().await.expect("requests");
        assert_eq!(reqs.len(), 2);

        let update_params: HashMap<String, String> = url::form_urlencoded::parse(&reqs[0].body)
            .into_owned()
            .collect();
        assert_eq!(
            update_params.get("usergroup").map(String::as_str),
            Some("S123")
        );
        assert_eq!(
            update_params.get("description").map(String::as_str),
            Some(""),
            "usergroups.update must send empty `description=` so Slack clears the field"
        );

        let create_params: HashMap<String, String> = url::form_urlencoded::parse(&reqs[1].body)
            .into_owned()
            .collect();
        assert!(
            !create_params.contains_key("description"),
            "usergroups.create should omit blank description"
        );
    }
}
