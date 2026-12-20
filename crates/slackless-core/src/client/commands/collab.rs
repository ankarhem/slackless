//! Search, GIFs, canvases, lists, files/uploads/favorites/collections/restore, app home,
//! workflows, modals, and block suggestions command handlers.

use super::super::*;
use crate::api::{
    self, ActionContainer, BlockSuggestionsRequest, CanvasAccessLevel, CanvasEditOp, FilesFilter,
    ListAccessLevel, ListCellInput, MessageContent, SearchSort, UploadFile,
};
use crate::domain::canvas::format_canvas_api_error;
use crate::domain::lists::format_list_api_error;

/// Owned parameters for [`Core::block_suggestions`], avoiding multi-argument sprawl.
pub(super) struct BlockSuggestionsParams {
    pub key: String,
    pub bot: BotId,
    pub app_id: String,
    pub team: TeamId,
    pub action_id: String,
    pub block_id: String,
    pub value: String,
    pub container: ActionContainer,
}

impl<B: Backend> Core<B> {
    pub(super) fn quick_switch_search(&self, query: String) {
        let ctx = self.ctx();
        self.spawn("edgeapi.search", async move {
            let trimmed = query.trim().to_owned();
            if trimmed.is_empty() {
                return Ok(());
            }
            let results = ctx.backend.edge_search(ctx.workspace, trimmed).await?;
            ctx.events.emit(Event::QuickSwitchResults {
                query,
                results: Box::new(results),
            });
            Ok(())
        });
    }

    pub(super) fn search_remote_messages(&self, query: String, sort: SearchSort, page: usize) {
        let ctx = self.ctx();
        self.spawn("search.modules.messages", async move {
            let res = ctx
                .backend
                .search_remote_messages(query.clone(), sort, page, false)
                .await;
            answer_load(&ctx.events, res.map(Box::new), |result| {
                Event::RemoteMessagesPage {
                    query,
                    sort,
                    page,
                    result,
                }
            })
        });
    }

    pub(super) fn search_remote_files(&self, query: String, sort: SearchSort, page: usize) {
        let ctx = self.ctx();
        self.spawn("search.modules.files", async move {
            let res = ctx
                .backend
                .search_remote_files(query.clone(), sort, page)
                .await;
            answer_load(&ctx.events, res.map(Box::new), |result| {
                Event::RemoteFilesPage {
                    query,
                    sort,
                    page,
                    result,
                }
            })
        });
    }

    pub(super) fn search_gifs(&self, query: String) {
        let ctx = self.ctx();
        let method = if query.trim().is_empty() {
            "gif.featured"
        } else {
            "gif.search"
        };
        self.spawn(method, async move {
            let trimmed = query.trim().to_owned();
            let res = if trimmed.is_empty() {
                ctx.backend.gif_featured(24).await
            } else {
                ctx.backend.gif_search(trimmed, 24).await
            };
            match res {
                Ok(gifs) => {
                    ctx.events.emit(Event::GifResults { query, gifs });
                    Ok(())
                }
                Err(e) => {
                    // Always emit an empty result so the GIF picker clears its loading spinner.
                    ctx.events.emit(Event::GifResults {
                        query,
                        gifs: Vec::new(),
                    });
                    Err(e.into())
                }
            }
        });
    }

    pub(super) fn load_files(&self, filter: FilesFilter) {
        let ctx = self.ctx();
        self.spawn("files.list", async move {
            let files = ctx.backend.files(filter.clone()).await;
            answer_load(&ctx.events, files, |files| Event::FilesLoaded {
                filter,
                files,
            })
        });
    }

    pub(super) fn upload_files(
        &self,
        channel: ChannelId,
        thread_ts: Option<Ts>,
        broadcast: bool,
        mut content: Option<MessageContent>,
        files: Vec<UploadFile>,
    ) {
        let ctx = self.ctx();
        self.spawn("files.upload", async move {
            // `files.completeUploadExternal` only carries `blocks` / `initial_comment`, not
            // legacy `attachments` (e.g. a staged GIF alongside uploaded files). Extract any
            // staged attachments so they are posted cleanly alongside the upload instead of
            // being silently dropped.
            let attachments = content
                .as_mut()
                .map(|c| std::mem::take(&mut c.attachments))
                .unwrap_or_default();
            let upload_content =
                content.filter(|c| !c.blocks.is_empty() || !c.text.trim().is_empty());
            ctx.backend
                .upload_files_with_broadcast(
                    channel.clone(),
                    thread_ts.clone(),
                    broadcast,
                    upload_content,
                    files,
                )
                .await?;
            if !attachments.is_empty() {
                super::messaging::post_message_and_store(
                    &ctx,
                    channel,
                    MessageContent {
                        text: String::new(),
                        blocks: Vec::new(),
                        attachments,
                    },
                    thread_ts,
                    broadcast,
                    None,
                )
                .await?;
            }
            Ok(())
        });
    }

    pub(super) fn delete_file(&self, file_id: String) {
        let ctx = self.ctx();
        self.spawn("files.delete", async move {
            ctx.backend.delete_file(file_id.clone()).await?;
            ctx.events.emit(Event::FileDeleted { file_id });
            Ok(())
        });
    }

    pub(super) fn request_file_permission(&self, file_id: String, request_type: String) {
        let ctx = self.ctx();
        self.spawn("files.requestPermission", async move {
            ctx.backend
                .files_request_permission(file_id.clone(), request_type)
                .await?;
            ctx.events.emit(Event::FilePermissionRequested { file_id });
            Ok(())
        });
    }

    pub(super) fn load_files_extras(&self) {
        let ctx = self.ctx();
        self.spawn("files.extras", async move {
            reload_files_extras(&ctx.backend, &ctx.events).await
        });
    }

    pub(super) fn set_file_favorite(
        &self,
        file_id: String,
        collection_id: Option<String>,
        starred: bool,
    ) {
        let ctx = self.ctx();
        self.spawn("files.favorites", async move {
            ctx.backend
                .files_favorites_set(file_id, collection_id, starred)
                .await?;
            reload_files_extras(&ctx.backend, &ctx.events).await
        });
    }

    pub(super) fn create_file_collection(&self, name: String, emoji: Option<String>) {
        let ctx = self.ctx();
        self.spawn("files.collections.create", async move {
            let _ = ctx.backend.files_collections_create(name, emoji).await?;
            reload_files_extras(&ctx.backend, &ctx.events).await
        });
    }

    pub(super) fn delete_file_collection(&self, collection_id: String) {
        let ctx = self.ctx();
        self.spawn("files.collections.delete", async move {
            ctx.backend.files_collections_delete(collection_id).await?;
            reload_files_extras(&ctx.backend, &ctx.events).await
        });
    }

    pub(super) fn restore_deleted_file(&self, file_id: String) {
        let ctx = self.ctx();
        self.spawn("files.undelete", async move {
            ctx.backend.files_undelete(file_id.clone()).await?;
            ctx.events.emit(Event::FileRestored { file_id });
            reload_files_extras(&ctx.backend, &ctx.events).await
        });
    }

    pub(super) fn create_channel_canvas(&self, channel: ChannelId) {
        let ctx = self.ctx();
        self.spawn("conversations.canvases.create", async move {
            let canvas_id = ctx.backend.create_canvas(channel.clone()).await?;
            // Refresh the stored conversation so `properties.canvas` lands; if the follow-up
            // refresh fails transiently, still announce `ChannelCanvasCreated` since Slack has
            // already created the canvas.
            let pre_read_state = snapshot_read_state(&ctx, &channel).await;
            match ctx.backend.conversation_info(channel.clone()).await {
                Ok(fresh) => {
                    merge_conversation_preserving_read_state(&ctx, fresh, pre_read_state).await?;
                    ctx.events.emit(Event::Conversations(vec![channel.clone()]));
                }
                Err(e) if e.is_auth_expired() => {
                    ctx.events
                        .emit(Event::ChannelCanvasCreated { channel, canvas_id });
                    return Err(e.into());
                }
                Err(e) => {
                    tracing::warn!(%channel, %canvas_id, %e, "post-create conversation_info failed");
                }
            }
            ctx.events
                .emit(Event::ChannelCanvasCreated { channel, canvas_id });
            Ok(())
        });
    }

    pub(super) fn load_canvas(&self, file_id: String) {
        let ctx = self.ctx();
        self.spawn("files.info(canvas)", async move {
            emit_canvas_html(&ctx.backend, &ctx.events, file_id).await;
            Ok(())
        });
    }

    pub(super) fn create_canvas(
        &self,
        title: String,
        markdown: String,
        channel: Option<ChannelId>,
    ) {
        let ctx = self.ctx();
        self.spawn("canvases.create", async move {
            let created = ctx
                .backend
                .canvases_create(
                    Some(title.clone()),
                    (!markdown.is_empty()).then_some(markdown),
                    channel.clone(),
                )
                .await?;
            ctx.events.emit(Event::CanvasCreated {
                file_id: created.canvas_id,
                title,
                channel,
            });
            Ok(())
        });
    }

    pub(super) fn edit_canvas(&self, file_id: String, op: CanvasEditOp) {
        let ctx = self.ctx();
        self.spawn("canvases.edit", async move {
            ctx.backend.canvases_edit(file_id.clone(), op).await?;
            emit_canvas_html(&ctx.backend, &ctx.events, file_id).await;
            Ok(())
        });
    }

    pub(super) fn delete_canvas(&self, canvas_id: String) {
        let ctx = self.ctx();
        self.spawn("canvases.delete", async move {
            let result = map_canvas_result(
                &ctx.events,
                ctx.backend.canvases_delete(canvas_id.clone()).await,
            );
            ctx.events.emit(Event::CanvasDeleted { canvas_id, result });
            Ok(())
        });
    }

    pub(super) fn set_canvas_access(
        &self,
        canvas_id: String,
        access_level: CanvasAccessLevel,
        channel_ids: Vec<ChannelId>,
        user_ids: Vec<UserId>,
        post_permalink: Option<String>,
    ) {
        let ctx = self.ctx();
        self.spawn("canvases.access.set", async move {
            let summary = access_summary(
                Some(access_level.as_str()),
                channel_ids.len(),
                user_ids.len(),
            );
            let shared = channel_ids.clone();
            let api_res = per_access_side(channel_ids, user_ids, |channels, users| {
                ctx.backend
                    .canvases_access_set(canvas_id.clone(), access_level, channels, users)
            })
            .await;
            let result = map_canvas_result(&ctx.events, api_res.map(drop));
            if result.is_ok() {
                post_permalink_to(&ctx, post_permalink, &shared).await;
            }
            ctx.events.emit(Event::CanvasAccessUpdated {
                canvas_id,
                summary,
                result,
            });
            Ok(())
        });
    }

    pub(super) fn delete_canvas_access(
        &self,
        canvas_id: String,
        channel_ids: Vec<ChannelId>,
        user_ids: Vec<UserId>,
    ) {
        let ctx = self.ctx();
        self.spawn("canvases.access.delete", async move {
            let summary = access_summary(None, channel_ids.len(), user_ids.len());
            let api_res = per_access_side(channel_ids, user_ids, |channels, users| {
                ctx.backend
                    .canvases_access_delete(canvas_id.clone(), channels, users)
            })
            .await;
            let result = map_canvas_result(&ctx.events, api_res.map(drop));
            ctx.events.emit(Event::CanvasAccessUpdated {
                canvas_id,
                summary,
                result,
            });
            Ok(())
        });
    }

    pub(super) fn load_canvas_comments(&self, canvas_id: String) {
        let ctx = self.ctx();
        self.spawn("canvas.comments.list", async move {
            let result = map_canvas_result(
                &ctx.events,
                ctx.backend.canvas_comments_list(canvas_id.clone()).await,
            );
            ctx.events
                .emit(Event::CanvasCommentsLoaded { canvas_id, result });
            Ok(())
        });
    }

    pub(super) fn post_canvas_comment(
        &self,
        canvas_id: String,
        text: String,
        thread_ts: Option<Ts>,
    ) {
        let ctx = self.ctx();
        self.spawn("canvas.comment.post", async move {
            let result = map_canvas_result(
                &ctx.events,
                ctx.backend
                    .canvas_comment_post(canvas_id.clone(), text, thread_ts)
                    .await
                    .map(|_| ()),
            );
            ctx.events
                .emit(Event::CanvasCommentPosted { canvas_id, result });
            Ok(())
        });
    }

    pub(super) fn resolve_canvas_comment(&self, canvas_id: String, thread_ts: Ts, resolved: bool) {
        let ctx = self.ctx();
        let context = if resolved {
            "quip.thread.archive"
        } else {
            "quip.thread.unarchive"
        };
        self.spawn(context, async move {
            let channel_id = crate::api::canvas_comment_channel_id(&canvas_id);
            let res = if resolved {
                ctx.backend
                    .quip_thread_archive(channel_id, thread_ts.clone())
                    .await
            } else {
                ctx.backend
                    .quip_thread_unarchive(channel_id, thread_ts.clone())
                    .await
            };
            let result = map_canvas_result(&ctx.events, res);
            ctx.events.emit(Event::CanvasCommentResolved {
                canvas_id,
                thread_ts,
                resolved,
                result,
            });
            Ok(())
        });
    }

    pub(super) fn resolve_all_canvas_comments(&self, canvas_id: String) {
        let ctx = self.ctx();
        self.spawn("quip.thread.archiveAll", async move {
            let channel_id = crate::api::canvas_comment_channel_id(&canvas_id);
            let result = map_canvas_result(
                &ctx.events,
                ctx.backend.quip_thread_archive_all(channel_id).await,
            );
            ctx.events.emit(Event::CanvasCommentResolved {
                canvas_id,
                thread_ts: Ts::default(),
                resolved: true,
                result,
            });
            Ok(())
        });
    }

    pub(super) fn load_list(&self, file_id: String) {
        let ctx = self.ctx();
        self.spawn("lists.records.list", async move {
            emit_list(&ctx.backend, &ctx.events, file_id).await;
            Ok(())
        });
    }

    pub(super) fn create_list(
        &self,
        name: String,
        description: Option<String>,
        channel: Option<ChannelId>,
    ) {
        let ctx = self.ctx();
        self.spawn("lists.create", async move {
            let file_id = ctx
                .backend
                .lists_create(name.clone(), description, channel)
                .await?;
            ctx.events.emit(Event::ListCreated { file_id, name });
            Ok(())
        });
    }

    pub(super) fn create_list_item(&self, list_id: String, initial_fields: Vec<ListCellInput>) {
        let ctx = self.ctx();
        self.spawn("lists.records.create", async move {
            let _ = ctx
                .backend
                .lists_records_create(list_id.clone(), initial_fields)
                .await?;
            emit_list(&ctx.backend, &ctx.events, list_id).await;
            Ok(())
        });
    }

    pub(super) fn update_list_cell(
        &self,
        list_id: String,
        row_id: String,
        cells: Vec<ListCellInput>,
    ) {
        let ctx = self.ctx();
        self.spawn("lists.cells.update", async move {
            ctx.backend
                .lists_cells_update(list_id.clone(), row_id, cells)
                .await?;
            emit_list(&ctx.backend, &ctx.events, list_id).await;
            Ok(())
        });
    }

    pub(super) fn delete_list_item(&self, list_id: String, row_id: String) {
        let ctx = self.ctx();
        self.spawn("lists.records.delete", async move {
            ctx.backend
                .lists_records_delete(list_id.clone(), row_id)
                .await?;
            emit_list(&ctx.backend, &ctx.events, list_id).await;
            Ok(())
        });
    }

    pub(super) fn add_message_to_list(&self, list_id: String, channel: ChannelId, ts: Ts) {
        let ctx = self.ctx();
        self.spawn("lists.addToList", async move {
            let record_id = ctx
                .backend
                .lists_add_to_list(list_id.clone(), channel, ts)
                .await?;
            ctx.events
                .emit(Event::MessageAddedToList { list_id, record_id });
            Ok(())
        });
    }

    pub(super) fn archive_list_item(&self, list_id: String, row_id: String) {
        let ctx = self.ctx();
        self.spawn("lists.records.archive", async move {
            ctx.backend
                .lists_records_archive(list_id.clone(), row_id)
                .await?;
            emit_list(&ctx.backend, &ctx.events, list_id).await;
            Ok(())
        });
    }

    pub(super) fn set_list_access(
        &self,
        list_id: String,
        access_level: ListAccessLevel,
        channel_ids: Vec<ChannelId>,
        user_ids: Vec<UserId>,
        post_permalink: Option<String>,
    ) {
        let ctx = self.ctx();
        self.spawn("slackLists.access.set", async move {
            let summary = access_summary(
                Some(access_level.as_str()),
                channel_ids.len(),
                user_ids.len(),
            );
            let shared = channel_ids.clone();
            let api_res = per_access_side(channel_ids, user_ids, |channels, users| {
                ctx.backend
                    .lists_access_set(list_id.clone(), access_level, channels, users)
            })
            .await;
            let result = map_list_result(&ctx.events, api_res.map(drop));
            if result.is_ok() {
                post_permalink_to(&ctx, post_permalink, &shared).await;
            }
            ctx.events.emit(Event::ListAccessUpdated {
                list_id,
                summary,
                result,
            });
            Ok(())
        });
    }

    pub(super) fn delete_list_access(
        &self,
        list_id: String,
        channel_ids: Vec<ChannelId>,
        user_ids: Vec<UserId>,
    ) {
        let ctx = self.ctx();
        self.spawn("slackLists.access.delete", async move {
            let summary = access_summary(None, channel_ids.len(), user_ids.len());
            let api_res = per_access_side(channel_ids, user_ids, |channels, users| {
                ctx.backend
                    .lists_access_delete(list_id.clone(), channels, users)
            })
            .await;
            // Slack answers `ok` while reporting the ids it could not update.
            let result = map_list_result(&ctx.events, api_res).and_then(|reports| {
                let channels = reports
                    .iter()
                    .map(|r| r.failed_to_update_channel_ids.len())
                    .sum();
                let users = reports
                    .iter()
                    .map(|r| r.failed_to_update_user_ids.len())
                    .sum();
                access_targets(channels, users).map_or(Ok(()), |targets| {
                    Err(format!("Slack could not revoke access for {targets}."))
                })
            });
            ctx.events.emit(Event::ListAccessUpdated {
                list_id,
                summary,
                result,
            });
            Ok(())
        });
    }

    pub(super) fn fetch_list_record_comments(&self, list_id: String, record_id: String) {
        let ctx = self.ctx();
        self.spawn("lists.getThreadsForRecord", async move {
            let messages = match ctx
                .backend
                .lists_get_threads_for_record(list_id.clone(), record_id.clone())
                .await
            {
                Ok(messages) => messages,
                Err(e) if e.is_auth_expired() => return Err(e.into()),
                Err(e) => {
                    tracing::warn!(%list_id, %record_id, %e, "lists.getThreadsForRecord failed");
                    Vec::new()
                }
            };
            ctx.events.emit(Event::ListRecordComments {
                list_id,
                record_id,
                messages,
            });
            Ok(())
        });
    }

    pub(super) fn load_app_home(&self, channel: ChannelId) {
        let ctx = self.ctx();
        self.spawn("conversations.info(app_home)", async move {
            let home = ctx.backend.load_app_home(channel.clone()).await;
            answer_load(&ctx.events, home.map(Box::new), |home| {
                Event::AppHomeLoaded { channel, home }
            })
        });
    }

    pub(super) fn open_app_home(&self, app_id: String, team_id: String) {
        let ctx = self.ctx();
        self.spawn("apps.home.open", async move {
            if let Some(channel) = ctx.backend.open_app_home(app_id, team_id).await? {
                ctx.events.emit(Event::ConversationOpened(channel));
            }
            Ok(())
        });
    }

    pub(super) fn trip_workflow_trigger(&self, url: String, context: serde_json::Value) {
        let ctx = self.ctx();
        self.spawn("workflows.triggers.trip", async move {
            let resp = ctx
                .backend
                .trip_workflow_trigger(url.clone(), context)
                .await?;
            ctx.events.emit(Event::WorkflowTripped {
                url,
                is_slow_workflow: resp.is_slow_workflow,
                contains_ai_steps: resp.contains_ai_steps,
            });
            Ok(())
        });
    }

    pub(super) fn fetch_workflow_trigger_info(&self, trigger_id: String) {
        let ctx = self.ctx();
        self.spawn("workflows.triggers.info", async move {
            let info = ctx.backend.workflow_trigger_info(trigger_id.clone()).await;
            answer_load(&ctx.events, info.map(Box::new), |info| {
                Event::WorkflowTriggerInfoLoaded { trigger_id, info }
            })
        });
    }

    pub(super) fn submit_modal(
        &self,
        view_id: String,
        hash: Option<String>,
        state_values: serde_json::Value,
    ) {
        let ctx = self.ctx();
        self.spawn("views.submit", async move {
            let outcome = ctx
                .backend
                .views_submit(view_id.clone(), hash, state_values)
                .await;
            answer_load(&ctx.events, outcome, |outcome| Event::ModalSubmitResult {
                view_id,
                outcome,
            })
        });
    }

    pub(super) fn close_modal(
        &self,
        view_id: String,
        root_view_id: Option<String>,
        hash: Option<String>,
    ) {
        let ctx = self.ctx();
        self.spawn("views.close", async move {
            ctx.backend.views_close(view_id, root_view_id, hash).await?;
            Ok(())
        });
    }

    pub(super) fn fetch_call_info(&self, call_id: String) {
        let ctx = self.ctx();
        self.spawn("calls.info", async move {
            let call = ctx.backend.calls_info(call_id.clone()).await;
            answer_load(&ctx.events, call.map(Box::new), |call| {
                Event::CallInfoLoaded { call_id, call }
            })
        });
    }

    pub(super) fn block_suggestions(&self, params: BlockSuggestionsParams) {
        let ctx = self.ctx();
        self.spawn("blocks.suggestions", async move {
            let req = BlockSuggestionsRequest {
                bot: &params.bot,
                app_id: &params.app_id,
                team: &params.team,
                action_id: &params.action_id,
                block_id: &params.block_id,
                value: &params.value,
                container: &params.container,
            };
            match ctx.backend.block_suggestions(req).await {
                Ok(options) => {
                    ctx.events.emit(Event::BlockSuggestions {
                        key: params.key,
                        options,
                    });
                    Ok(())
                }
                Err(err) => {
                    // Always emit an empty suggestions result so UI loading state clears and
                    // users can retry instead of remaining permanently disabled.
                    ctx.events.emit(Event::BlockSuggestions {
                        key: params.key,
                        options: Vec::new(),
                    });
                    Err(err.into())
                }
            }
        });
    }

    pub(super) fn attachment_suggestions(
        &self,
        key: String,
        service_id: BotId,
        payload: api::AttachmentSuggestionPayload,
    ) {
        let ctx = self.ctx();
        self.spawn("chat.attachmentSuggestion", async move {
            match ctx
                .backend
                .attachment_suggestions(service_id, payload)
                .await
            {
                Ok(options) => {
                    ctx.events.emit(Event::BlockSuggestions { key, options });
                    Ok(())
                }
                Err(err) => {
                    ctx.events.emit(Event::BlockSuggestions {
                        key,
                        options: Vec::new(),
                    });
                    Err(err.into())
                }
            }
        });
    }

    pub(super) fn submit_legacy_dialog(&self, dialog_id: String, submission: serde_json::Value) {
        let ctx = self.ctx();
        self.spawn("dialog.submit", async move {
            match ctx
                .backend
                .dialog_submit(dialog_id.clone(), submission)
                .await
            {
                Ok(outcome) => {
                    ctx.events.emit(Event::LegacyDialogSubmitResult {
                        dialog_id,
                        outcome: Ok(outcome),
                    });
                    Ok(())
                }
                Err(err) => {
                    ctx.events.emit(Event::LegacyDialogSubmitResult {
                        dialog_id,
                        outcome: Err(err.to_string()),
                    });
                    Err(err.into())
                }
            }
        });
    }

    pub(super) fn cancel_legacy_dialog(&self, dialog_id: String) {
        let ctx = self.ctx();
        self.spawn("dialog.notifyCancel", async move {
            ctx.backend.dialog_notify_cancel(dialog_id).await?;
            Ok(())
        });
    }

    pub(super) fn legacy_dialog_suggestions(
        &self,
        key: String,
        dialog_id: String,
        name: String,
        value: String,
    ) {
        let ctx = self.ctx();
        self.spawn("dialog.selectSuggestion", async move {
            match ctx
                .backend
                .dialog_select_suggestion(dialog_id, name, value)
                .await
            {
                Ok(options) => {
                    ctx.events.emit(Event::BlockSuggestions { key, options });
                    Ok(())
                }
                Err(err) => {
                    ctx.events.emit(Event::BlockSuggestions {
                        key,
                        options: Vec::new(),
                    });
                    Err(err.into())
                }
            }
        });
    }

    pub(super) fn transcribe_media_file(
        &self,
        file_id: crate::types::FileId,
        local_path: std::path::PathBuf,
        provider: crate::huddle::TranscriptionProvider,
    ) {
        let ctx = self.ctx();
        self.spawn("media.transcribe", async move {
            let ws_check = ctx.workspace.clone();
            let fid_check = file_id.clone();
            if let Ok(Some(existing)) = with_store(&ctx.store, move |s| {
                s.file_transcript(&ws_check, &fid_check)
            })
            .await
                && !existing.text.trim().is_empty()
            {
                ctx.events.emit(Event::FileTranscriptReady {
                    file_id,
                    text: existing.text,
                    cues: existing.cues,
                });
                return Ok(());
            }

            let path_for_task = local_path.clone();
            let transcribed = tokio::task::spawn_blocking(move || {
                crate::huddle::transcribe_media_file_timed(&path_for_task, provider)
            })
            .await;

            match transcribed {
                Ok(Ok(timed)) => {
                    let trimmed = timed.text.trim().to_owned();
                    let cues = timed.cues;
                    let ws_save = ctx.workspace.clone();
                    let fid_save = file_id.clone();
                    let text_save = trimmed.clone();
                    let cues_save = cues.clone();
                    let source = timed.provider.source_tag().to_owned();
                    if let Err(err) = with_store(&ctx.store, move |s| {
                        s.upsert_file_transcript_with_cues(
                            &ws_save, &fid_save, &source, &text_save, &cues_save,
                        )
                    })
                    .await
                    {
                        ctx.events.emit(Event::FileTranscriptFailed {
                            file_id,
                            error: err.to_string(),
                        });
                        return Ok(());
                    }
                    ctx.events.emit(Event::FileTranscriptReady {
                        file_id,
                        text: trimmed,
                        cues,
                    });
                }
                Ok(Err(error)) => {
                    ctx.events
                        .emit(Event::FileTranscriptFailed { file_id, error });
                }
                Err(join_err) => {
                    ctx.events.emit(Event::FileTranscriptFailed {
                        file_id,
                        error: format!("transcription worker failed: {join_err}"),
                    });
                }
            }
            Ok(())
        });
    }
}

/// "2 channel(s) and 1 user(s)": who an access change covers (`None` for nobody).
fn access_targets(channels: usize, users: usize) -> Option<String> {
    match (channels, users) {
        (0, 0) => None,
        (channels, 0) => Some(format!("{channels} channel(s)")),
        (0, users) => Some(format!("{users} user(s)")),
        (channels, users) => Some(format!("{channels} channel(s) and {users} user(s)")),
    }
}

/// The share dialog's line for an access change: a grant of `level`, or a revoke when `None`.
fn access_summary(level: Option<&str>, channels: usize, users: usize) -> String {
    match (level, access_targets(channels, users)) {
        (Some(level), Some(targets)) => format!("Granted {level} access to {targets}"),
        (Some(level), None) => format!("Updated {level} access"),
        (None, Some(targets)) => format!("Revoked access for {targets}"),
        (None, None) => "Revoked access".to_owned(),
    }
}

/// Runs a canvas/List access call once per non-empty side, channels first: Slack takes
/// `channel_ids` XOR `user_ids` per call. Stops at the first failure.
async fn per_access_side<T, Fut>(
    channel_ids: Vec<ChannelId>,
    user_ids: Vec<UserId>,
    mut call: impl FnMut(Vec<ChannelId>, Vec<UserId>) -> Fut,
) -> api::Result<Vec<T>>
where
    Fut: Future<Output = api::Result<T>>,
{
    if channel_ids.is_empty() && user_ids.is_empty() {
        return Err(ApiError::Slack("invalid_parameters".to_owned()));
    }
    let mut answers = Vec::new();
    if !channel_ids.is_empty() {
        answers.push(call(channel_ids, Vec::new()).await?);
    }
    if !user_ids.is_empty() {
        answers.push(call(Vec::new(), user_ids).await?);
    }
    Ok(answers)
}

/// Posts a shared canvas's or List's `permalink` into each channel it was shared with. A failed
/// post is logged (an expired session reported) without failing the share.
async fn post_permalink_to<B: Backend>(
    ctx: &TaskCtx<B>,
    permalink: Option<String>,
    channels: &[ChannelId],
) {
    let Some(url) = permalink.filter(|u| !u.trim().is_empty()) else {
        return;
    };
    for channel in channels {
        if let Err(err) = ctx
            .backend
            .post_message(
                channel.clone(),
                MessageContent::plain(url.clone()),
                None,
                false,
                None,
            )
            .await
        {
            emit_if_auth_expired(&ctx.events, &err);
            tracing::warn!(%channel, %err, "failed to post a shared permalink");
        }
    }
}

fn emit_if_auth_expired(events: &Emitter, err: &ApiError) {
    if let ApiError::AuthExpired(code) = err {
        events.emit(Event::AuthExpired(code.clone()));
    }
}

fn map_canvas_result<T>(events: &Emitter, res: crate::api::Result<T>) -> Result<T, String> {
    match res {
        Ok(value) => Ok(value),
        Err(err) => {
            emit_if_auth_expired(events, &err);
            Err(format_canvas_api_error(&err))
        }
    }
}

async fn emit_canvas_html<B: Backend>(backend: &B, events: &Emitter, file_id: String) {
    match map_canvas_result(
        events,
        backend.fetch_canvas_with_meta(file_id.clone()).await,
    ) {
        Ok((meta, html)) => {
            let title = meta.title.clone();
            events.emit(Event::CanvasLoaded {
                file_id: file_id.clone(),
                title,
                html: Ok(html),
            });
            events.emit(Event::CanvasMetaLoaded { file_id, meta });
        }
        Err(err_msg) => {
            events.emit(Event::CanvasLoaded {
                file_id,
                title: "Canvas".to_owned(),
                html: Err(err_msg),
            });
        }
    }
}

fn map_list_result<T>(events: &Emitter, res: api::Result<T>) -> Result<T, String> {
    match res {
        Ok(value) => Ok(value),
        Err(err) => {
            emit_if_auth_expired(events, &err);
            Err(format_list_api_error(&err))
        }
    }
}

async fn emit_list<B: Backend>(backend: &B, events: &Emitter, file_id: String) {
    match map_list_result(events, backend.fetch_list_with_meta(file_id.clone()).await) {
        Ok((list, meta)) => {
            events.emit(Event::ListLoaded {
                file_id: file_id.clone(),
                list: Ok(Box::new(list)),
            });
            events.emit(Event::ListMetaLoaded {
                file_id,
                meta: Box::new(meta),
            });
        }
        Err(err) => {
            events.emit(Event::ListLoaded {
                file_id,
                list: Err(err),
            });
        }
    }
}

async fn reload_files_extras<B: Backend>(backend: &B, events: &Emitter) -> Result<(), CoreError> {
    let (favorites, collections, deleted) = tokio::join!(
        backend.files_favorites_list(),
        backend.files_collections_list(),
        backend.files_recently_deleted(),
    );
    let mut first_err: Option<ApiError> = None;
    for res in [
        favorites.as_ref().err(),
        collections.as_ref().err(),
        deleted.as_ref().err(),
    ]
    .into_iter()
    .flatten()
    {
        if let ApiError::AuthExpired(code) = res {
            return Err(ApiError::AuthExpired(code.clone()).into());
        }
        if first_err.is_none() {
            first_err = Some(ApiError::Slack(res.to_string()));
        }
    }
    let favorites = favorites.ok();
    let collections = collections.ok();
    let deleted = deleted.ok();
    if favorites.is_some() || collections.is_some() || deleted.is_some() {
        events.emit(Event::FilesExtrasLoaded {
            favorites,
            collections,
            deleted,
        });
    }
    if let Some(err) = first_err {
        return Err(err.into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use wiremock::matchers::{method as http_method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::api::SlackApi;
    use crate::store::Store;

    async fn mock_core() -> (MockServer, Core<SlackApi>, UnboundedReceiver<Event>) {
        let server = MockServer::start().await;
        let api = SlackApi::new(&format!("{}/api/", server.uri()), "xoxc-test", "xoxd-test")
            .expect("api");
        let store = Arc::new(Mutex::new(Store::open_in_memory().expect("store")));
        let (tx, rx) = mpsc::unbounded();
        let (huddle_tx, _huddle_rx) = mpsc::channel(4);
        let core = Core::new(api, store, TeamId::from("T1"), Emitter(tx), huddle_tx).await;
        (server, core, rx)
    }

    async fn mount_post(server: &MockServer, endpoint: &str, body: serde_json::Value) {
        Mock::given(http_method("POST"))
            .and(path(format!("/api/{endpoint}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .expect(1)
            .mount(server)
            .await;
    }

    async fn collect_until(
        rx: &mut UnboundedReceiver<Event>,
        pred: impl Fn(&Event) -> bool,
    ) -> Vec<Event> {
        let mut seen = Vec::new();
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            while let Some(ev) = rx.next().await {
                let done = pred(&ev);
                seen.push(ev);
                if done {
                    break;
                }
            }
        })
        .await
        .expect("timed out waiting for expected Event");
        seen
    }

    #[tokio::test]
    async fn access_helpers_and_per_access_side_ordering_and_short_circuit() {
        assert_eq!(access_targets(0, 0), None);
        assert_eq!(access_targets(2, 0).as_deref(), Some("2 channel(s)"));
        assert_eq!(access_targets(0, 1).as_deref(), Some("1 user(s)"));
        assert_eq!(
            access_targets(2, 3).as_deref(),
            Some("2 channel(s) and 3 user(s)")
        );
        assert_eq!(
            access_summary(Some("write"), 1, 2),
            "Granted write access to 1 channel(s) and 2 user(s)"
        );
        assert_eq!(access_summary(Some("read"), 0, 0), "Updated read access");
        assert_eq!(
            access_summary(None, 1, 0),
            "Revoked access for 1 channel(s)"
        );
        assert_eq!(access_summary(None, 0, 0), "Revoked access");

        // Both sides empty -> invalid_parameters without invoking callback.
        let err = per_access_side(vec![], vec![], |_, _| async { Ok::<(), ApiError>(()) })
            .await
            .expect_err("empty sides must error");
        assert!(matches!(err, ApiError::Slack(ref c) if c == "invalid_parameters"));

        // Both sides non-empty -> channels call runs first, then users call.
        let mut order = Vec::new();
        let res = per_access_side(
            vec![ChannelId::from("C1")],
            vec![UserId::from("U1")],
            |chs, us| {
                order.push((chs.len(), us.len()));
                async { Ok::<usize, ApiError>(1) }
            },
        )
        .await
        .expect("both sides");
        assert_eq!(order, vec![(1, 0), (0, 1)]);
        assert_eq!(res.len(), 2);

        // Failure on channels side short-circuits before users side is called.
        let mut calls = 0;
        let err = per_access_side(
            vec![ChannelId::from("C1")],
            vec![UserId::from("U1")],
            |_, _| {
                calls += 1;
                async { Err::<(), ApiError>(ApiError::Slack("denied".into())) }
            },
        )
        .await
        .expect_err("first side error propagates");
        assert_eq!(calls, 1);
        assert!(matches!(err, ApiError::Slack(ref c) if c == "denied"));
    }

    #[tokio::test]
    async fn collab_commands_preserve_error_invariants_and_partial_revoke_reporting() {
        let (server, core, mut rx) = mock_core().await;

        // 1. search_gifs error STILL emits empty GifResults so UI clears spinner.
        mount_post(
            &server,
            "gif.search",
            serde_json::json!({ "ok": false, "error": "internal_error" }),
        )
        .await;
        core.search_gifs("cats".into());
        let events = collect_until(&mut rx, |e| matches!(e, Event::GifResults { .. })).await;
        assert!(
            events
                .iter()
                .any(|e| matches!(e, Event::GifResults { gifs, .. } if gifs.is_empty()))
        );

        // 2. block_suggestions error STILL emits empty BlockSuggestions.
        mount_post(
            &server,
            "blocks.suggestions",
            serde_json::json!({ "ok": false, "error": "timeout" }),
        )
        .await;
        core.block_suggestions(BlockSuggestionsParams {
            key: "k1".into(),
            bot: BotId::from("B1"),
            app_id: "A1".into(),
            team: TeamId::from("T1"),
            action_id: "act".into(),
            block_id: "blk".into(),
            value: "q".into(),
            container: ActionContainer {
                channel: ChannelId::from("C1"),
                message_ts: Ts::from("1.0"),
                attachment_id: None,
                is_ephemeral: false,
                view_id: None,
            },
        });
        let events = collect_until(&mut rx, |e| matches!(e, Event::BlockSuggestions { .. })).await;
        assert!(events.iter().any(
            |e| matches!(e, Event::BlockSuggestions { key, options } if key == "k1" && options.is_empty())
        ));

        // 3. delete_list_access turns ok:true + failed_to_update_* (both channels & users sides)
        //    into Err(...) on ListAccessUpdated.
        Mock::given(http_method("POST"))
            .and(path("/api/slackLists.access.delete"))
            .and(wiremock::matchers::body_string_contains("channel_ids"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "ok": true,
                "failed_to_update_channel_ids": ["C1"],
                "failed_to_update_user_ids": []
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(http_method("POST"))
            .and(path("/api/slackLists.access.delete"))
            .and(wiremock::matchers::body_string_contains("user_ids"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "ok": true,
                "failed_to_update_channel_ids": [],
                "failed_to_update_user_ids": ["U2"]
            })))
            .expect(1)
            .mount(&server)
            .await;
        core.delete_list_access(
            "F_L1".into(),
            vec![ChannelId::from("C1")],
            vec![UserId::from("U2")],
        );
        let events = collect_until(&mut rx, |e| matches!(e, Event::ListAccessUpdated { .. })).await;
        assert!(events.iter().any(|e| matches!(
            e,
            Event::ListAccessUpdated { result: Err(msg), .. }
                if msg.contains("1 channel(s)") && msg.contains("1 user(s)")
        )));

        // 4. create_channel_canvas still emits ChannelCanvasCreated when follow-up conversations.info fails.
        mount_post(
            &server,
            "conversations.canvases.create",
            serde_json::json!({ "ok": true, "canvas_id": "F_CH_CAN" }),
        )
        .await;
        mount_post(
            &server,
            "conversations.info",
            serde_json::json!({ "ok": false, "error": "internal_error" }),
        )
        .await;
        core.create_channel_canvas(ChannelId::from("C1"));
        let events =
            collect_until(&mut rx, |e| matches!(e, Event::ChannelCanvasCreated { .. })).await;
        assert!(events.iter().any(|e| matches!(
            e,
            Event::ChannelCanvasCreated { canvas_id, .. } if canvas_id == "F_CH_CAN"
        )));

        // 5. reload_files_extras prioritizes AuthExpired over an earlier non-auth error.
        mount_post(
            &server,
            "files.favorites.list",
            serde_json::json!({ "ok": false, "error": "internal_error" }),
        )
        .await;
        mount_post(
            &server,
            "files.collections.list",
            serde_json::json!({ "ok": false, "error": "invalid_auth" }),
        )
        .await;
        mount_post(
            &server,
            "files.recentlyDeleted",
            serde_json::json!({ "ok": true, "files": [] }),
        )
        .await;
        core.load_files_extras();
        let events = collect_until(&mut rx, |e| matches!(e, Event::AuthExpired(_))).await;
        assert!(events.iter().any(|e| matches!(e, Event::AuthExpired(_))));
    }
}
