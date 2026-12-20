use std::ops::RangeInclusive;
use std::time::Duration;

use super::*;
use crate::api::{
    self, ChannelBookmark, ClientCounts, FilesFilter, MessageContent, Page, PinnedItem,
    PostedMessage, UserBoot,
};
use crate::rtm::ConnectionState;
use crate::types::{
    Block, ChannelCanvas, ChannelSection, Conversation, ConversationProperties, DndStatus, File,
    FileId, Message, Presence, RichTextBlock, SectionKind, Team, Ts, User, UserId, UserPresence,
};

/// History page size of the fake.
const PAGE: usize = 2;

fn test_media_tx() -> HuddleMediaSender {
    mpsc::channel(HUDDLE_MEDIA_CHANNEL_CAPACITY).0
}

/// Cloneable factory for injecting `ApiError` failures in `FakeBackend` tests.
#[derive(Clone)]
enum FakeSendError {
    Status(u16, &'static str),
    RateLimited(u64),
    Slack(&'static str),
    AuthExpired(&'static str),
}

impl FakeSendError {
    fn to_api_error(&self) -> ApiError {
        match *self {
            Self::Status(status, body) => ApiError::Status {
                status,
                body: body.to_owned(),
            },
            Self::RateLimited(secs) => ApiError::RateLimited {
                retry_after: Duration::from_secs(secs),
            },
            Self::Slack(code) => ApiError::Slack(code.to_owned()),
            Self::AuthExpired(code) => ApiError::AuthExpired(code.to_owned()),
        }
    }
}

/// In-process stand-in for Slack: a fixed channel history paged by index cursors.
#[derive(Clone, Default)]
pub(crate) struct FakeBackend {
    state: Arc<Mutex<FakeState>>,
}

#[derive(Clone)]
enum FakeHistoryError {
    Slack(String),
    AuthExpired(String),
    Status(u16, String),
}

type PostedAttachmentsCall = (ChannelId, Option<Ts>, bool, Vec<crate::types::Attachment>);
type UploadCall = (
    ChannelId,
    Option<Ts>,
    bool,
    Option<MessageContent>,
    Vec<String>,
);

#[derive(Default)]
struct FakeState {
    history: Vec<Message>,
    history_by_channel: HashMap<ChannelId, Vec<Message>>,
    history_channel_calls: Vec<ChannelId>,
    history_errors: HashMap<ChannelId, FakeHistoryError>,
    calls: Vec<(Option<Ts>, Option<String>)>,
    /// One thread (`conversations.replies`): the root followed by its replies.
    thread: Vec<Message>,
    /// The `subscriptions.thread.getView` answer.
    threads_view: api::ThreadsView,
    /// Sidebar sections served by `channel_sections`; `create_section` appends here.
    sections: Vec<ChannelSection>,
    reply_calls: Vec<(Ts, Option<String>)>,
    /// `search.modules.messages` answers by page (page 1 first), and how many pages Slack says
    /// there are (at least the answers').
    search_pages: Vec<Vec<api::RemoteMessageHit>>,
    search_page_count: usize,
    /// `search.modules.messages` asks: (query, page).
    search_calls: Vec<(String, usize)>,
    /// `subscriptions.thread.add` / `.remove` asks: thread, read cursor, follow.
    subscription_calls: Vec<(Ts, Ts, bool)>,
    /// `admin.roles.entity.listAssignments` answer: the channel's managers.
    managers: Vec<UserId>,
    rate_limited: u32,
    fail_replies: bool,
    /// Every `replies_page` call fails with this Slack error.
    refuse_replies: Option<String>,
    /// `conversations.info` answer; the default echoes the id with `is_archived` set.
    info: Option<Conversation>,
    /// `conversations.info` asks, in order.
    info_calls: Vec<ChannelId>,
    /// Every `conversations.info` call fails with `channel_not_found`.
    fail_info: bool,
    /// `conversations.members` answer for every channel.
    members: Vec<UserId>,
    /// Every `conversations.members` call fails with `channel_not_found`.
    fail_members: bool,
    /// `conversations.members` asks, in order.
    member_calls: Vec<ChannelId>,
    /// `conversations.history` limit-1 asks (DM previews), in order.
    latest_calls: Vec<ChannelId>,
    /// Single-page `conversations.history` asks (`FetchLatestHistory`): (channel, limit).
    recent_calls: Vec<(ChannelId, u32)>,
    /// `conversations.mark` asks, in order.
    mark_calls: Vec<(ChannelId, Ts)>,
    /// `subscriptions.thread.mark` asks, in order.
    thread_mark_calls: Vec<(ChannelId, Ts, Ts)>,
    thread_mark_error: Option<&'static str>,
    /// `chat.postMessage` asks, in order.
    posted_messages: Vec<(ChannelId, String)>,
    /// `chat.postMessage` thread replies: `(channel, thread_ts, text, broadcast)`.
    posted_thread_replies: Vec<(ChannelId, Ts, String, bool)>,
    /// `chat.postMessage` calls carrying attachments: `(channel, thread_ts, broadcast, attachments)`.
    posted_attachments: Vec<PostedAttachmentsCall>,
    /// `chat.update` asks: `(channel, ts, content)`.
    edit_calls: Vec<(ChannelId, Ts, MessageContent)>,
    /// `chat.delete` asks: `(channel, ts)`.
    delete_calls: Vec<(ChannelId, Ts)>,
    /// Optional explicit error overrides for edit / delete / pin / mark_read.
    edit_message_error: Option<FakeSendError>,
    delete_message_error: Option<FakeSendError>,
    pin_error: Option<FakeSendError>,
    mark_read_error: Option<FakeSendError>,
    /// `files.upload` asks: `(channel, thread_ts, broadcast, content, filenames)`.
    upload_calls: Vec<UploadCall>,
    /// Optional explicit error override returned by `post_message`.
    post_message_error: Option<FakeSendError>,
    /// Optional gate blocking `post_message` to test concurrent `FlushOutbox` idempotency.
    post_message_gate: Option<Arc<tokio::sync::Notify>>,
    /// Optional gate blocking `counts` so reconnect tests can deliver live RTM messages before
    /// reconnect prefetch runs.
    counts_gate: Option<Arc<tokio::sync::Notify>>,
    /// `client_msg_id` of every `chat.postMessage` attempt, failed ones included, in order.
    post_message_client_msg_ids: Vec<Option<String>>,
    /// `reactions.add` asks, in order.
    reaction_adds: Vec<(ChannelId, Ts, String)>,
    /// Optional explicit error override returned by `add_reaction`.
    add_reaction_error: Option<FakeSendError>,
    /// Optional explicit error override returned by `remove_reaction`.
    remove_reaction_error: Option<FakeSendError>,
    /// `client.dms` answer.
    dms: Vec<Conversation>,
    /// How often `client.dms` was asked.
    dm_calls: usize,
    /// `users.conversations` answer (ids).
    memberships: Vec<ChannelId>,
    /// How often `users.conversations` was asked.
    membership_calls: usize,
    /// `dnd.info` answers keyed by user; an unconfigured user is never paused.
    dnd: HashMap<UserId, DndStatus>,
    presence: HashMap<UserId, UserPresence>,
    dnd_calls: Vec<UserId>,
    dnd_errors: HashMap<UserId, &'static str>,
    presence_calls: Vec<UserId>,
    presence_errors: HashMap<UserId, &'static str>,
    user_info_calls: Vec<UserId>,
    user_info_errors: HashMap<UserId, &'static str>,
    /// `users.info` answers' organizations by user; others answer without one.
    user_teams: HashMap<UserId, TeamId>,
    /// `users.info` answers' `profile.team` overrides (for testing `effective_team_id`).
    user_profile_teams: HashMap<UserId, TeamId>,
    fail_files_favorites: bool,
    fail_files_collections: bool,
    fail_files_deleted: bool,
    files_info_map: HashMap<String, File>,
    files_info_calls: Vec<String>,
    fail_global_notification_pref: Option<String>,
    fail_user_pref: Option<String>,
    fail_gifs: bool,
    fail_presence: bool,
    leave_calls: Vec<ChannelId>,
    /// `conversations.setTopic` asks: (channel, topic).
    topic_calls: Vec<(ChannelId, String)>,
    /// `conversations.setPurpose` asks: (channel, purpose).
    purpose_calls: Vec<(ChannelId, String)>,
    /// `team.info` answers keyed by team id; an unconfigured team fails.
    teams: HashMap<TeamId, Team>,
    /// `team.info` asks, in order.
    team_info_calls: Vec<TeamId>,
    notification_calls: Vec<(ChannelId, &'static str, &'static str)>,
    /// `pins.list` answer.
    pins: Vec<PinnedItem>,
    /// `bookmarks.list` answer; `bookmarks.add` appends to it.
    bookmarks: Vec<ChannelBookmark>,
    /// `files.list` answer.
    files: Vec<File>,
    bookmark_adds: Vec<(ChannelId, String, String)>,
    /// `pins.add` / `pins.remove` asks: (channel, ts, pinned?).
    pin_calls: Vec<(ChannelId, Ts, bool)>,
    canvas_creations: Vec<ChannelId>,
    snooze_calls: Vec<Option<u32>>,
    /// How long `dnd.setSnooze` takes to answer.
    snooze_delay: Option<Duration>,
    /// `dnd.endSnooze` fails.
    end_snooze_fails: bool,
    /// What `dnd.info` reports for the signed-in user.
    self_dnd: DndStatus,
    scheduled: Vec<api::ScheduledMessage>,
    /// Every tab load (`pins.list`, `bookmarks.list`, `files.list`) fails.
    fail_tab_loads: bool,
    /// The `activity.feed` answer.
    activity: api::ActivityFeed,
    /// `messages.list` bodies by channel.
    activity_bodies: HashMap<ChannelId, Vec<Message>>,
    /// `activity.markRead`/`markUnread` asks: (read?, entries).
    activity_marks: Vec<(bool, Vec<api::ActivityEntry>)>,
    /// `activity.archive` asks, in order.
    activity_archives: Vec<Vec<api::ActivityEntry>>,
    /// `users.channelSections.set` asks: (section id, name, emoji).
    section_renames: Vec<(String, String, String)>,
    /// `users.channelSections.delete` asks, in order.
    section_deletes: Vec<String>,
    /// `users.channelSections.channels.bulkUpdate` asks: (insert, remove).
    section_moves: Vec<SectionMove>,
    /// `stars.add` (true) / `stars.remove` (false) asks.
    starred: Vec<(ChannelId, bool)>,
    /// Fail `stars.add` / `stars.remove`.
    fail_star: bool,
    /// Each `stars.add` takes this long (an earlier write still in flight).
    add_star_delay: Option<Duration>,
    /// `client.counts` answer and call count.
    counts: ClientCounts,
    counts_calls: usize,
    /// Per-channel `recent_history` override; falls back to `history`.
    recent_by_channel: HashMap<ChannelId, Vec<Message>>,
    /// Optional gate awaited inside `recent_history`, and a signal fired when it is entered.
    recent_history_gate: Option<Arc<tokio::sync::Notify>>,
    recent_history_entered_notify: Option<Arc<tokio::sync::Notify>>,
    /// When true, `history_page` and `replies_page` always return the same cursor `"stuck"`.
    stuck_cursor: bool,
    /// Transient `conversations.info` failures (`ApiError::AuthExpired`) per channel.
    fail_info_transient: HashSet<ChannelId>,
    /// `bots.info` responses and call log.
    bots: HashMap<BotId, BotProfile>,
    bot_info_calls: Vec<BotId>,
    bot_info_errors: HashMap<BotId, &'static str>,
    fail_bots: HashSet<BotId>,
    bot_info_gate: Option<Arc<tokio::sync::Notify>>,
    /// When true, remote search / app home / list / files extras return `ApiError::AuthExpired`.
    auth_expired_collab: bool,
    /// When true, `mark_read` succeeds instead of returning `AuthExpired`.
    mark_read_ok: bool,
    /// When true, `mark_all_read` succeeds instead of returning `AuthExpired`.
    mark_all_read_ok: bool,
    mark_all_read_calls: usize,
    /// `reactions.remove` asks, in order.
    reaction_removes: Vec<(ChannelId, Ts, String)>,
    /// Huddle backend hooks & call logs.
    rooms_join_calls: Vec<ChannelId>,
    rooms_join_gate: Option<Arc<tokio::sync::Notify>>,
    rooms_join_response: Option<api::RoomJoinResponse>,
    rooms_get_link_override: Option<String>,
    rooms_notify_calls: Vec<(ChannelId, UserId)>,
    rooms_invite_responses: Vec<(ChannelId, String, String)>,
    rooms_rename_calls: Vec<(String, String)>,
    huddles_bg_calls: Vec<(String, String)>,
    transcription_calls: Vec<(String, bool)>,
    /// Cloud draft hooks & call logs.
    cloud_drafts: Vec<api::CloudDraft>,
    draft_creates: Vec<(ChannelId, Vec<Block>)>,
    draft_updates: Vec<(api::DraftHandle, ChannelId, Vec<Block>)>,
    draft_deletes: Vec<api::DraftHandle>,
    fail_draft_delete: bool,
    /// Every draft write (create, update, delete) fails with this code (see
    /// [`draft_write_failure`]).
    draft_write_error: Option<&'static str>,
    draft_update_error: Option<&'static str>,
    draft_create_gate: Option<Arc<tokio::sync::Notify>>,
    draft_delete_gate: Option<Arc<tokio::sync::Notify>>,
    /// `drafts.list` answers with the drafts as of its call, after waiting here when set (a
    /// list still in flight), and counts its calls.
    drafts_list_gate: Option<Arc<tokio::sync::Notify>>,
    drafts_list_calls: usize,
    /// Saved / Later hooks & call logs.
    saved_by_filter: HashMap<&'static str, Vec<api::SavedItem>>,
    fail_saved_filters: HashSet<&'static str>,
    saved_add_error: Option<String>,
    saved_add_calls: Vec<(ChannelId, Ts, Option<u64>)>,
    saved_update_calls: Vec<SavedUpdateCall>,
    saved_delete_calls: Vec<(ChannelId, Ts)>,
    saved_clear_completed_calls: usize,
    save_file_calls: Vec<(String, Option<u64>)>,
    save_file_error: Option<String>,
    /// Hydrate overrides & partial failure flags.
    user_boot_override: Option<UserBoot>,
    /// Optional pause gate awaited inside `history_page` (for cancellation tests).
    history_page_gate: Option<Arc<tokio::sync::Notify>>,
    /// Optional signal fired when `history_page` is entered (for cancellation tests).
    history_page_entered_notify: Option<Arc<tokio::sync::Notify>>,
    /// Optional oneshot fired when an entered `history_page` future is dropped (e.g. aborted).
    history_page_dropped: Option<tokio::sync::oneshot::Sender<()>>,
    /// Number of `history_page` calls entered so far.
    history_page_entered: usize,
    fail_dms: bool,
    fail_usergroup_create: bool,
    fail_emoji: bool,
    custom_emoji_override: Option<HashMap<String, String>>,
    usergroups: Vec<crate::types::Usergroup>,
    usergroup_disable_calls: Vec<crate::types::UsergroupId>,
    usergroup_enable_calls: Vec<crate::types::UsergroupId>,
    usergroup_users: HashMap<crate::types::UsergroupId, Vec<UserId>>,
    usergroup_users_update_calls: Vec<(crate::types::UsergroupId, Vec<UserId>)>,
    app_commands: Vec<api::AppCommand>,
    fail_activity_feed: bool,
    activity_pages: HashMap<Option<String>, api::ActivityFeed>,
    activity_feed_cursors: Vec<Option<String>>,
    activity_feed_filters: Vec<api::ActivityFeedFilter>,
    activity_feed_gates: std::collections::VecDeque<Arc<tokio::sync::Notify>>,
    messages_list_calls: Vec<Vec<(ChannelId, Vec<Ts>)>>,
    fail_messages_list: bool,
    fail_block_suggestions: bool,
    /// Additional command group hooks & call logs.
    run_command_error: Option<String>,
    run_command_calls: Vec<(ChannelId, String, String, Option<String>)>,
    run_command_response: api::CommandResponse,
    block_action_calls: Vec<(BotId, String, TeamId)>,
    attachment_action_calls: Vec<(BotId, api::AttachmentActionPayload)>,
    rename_channel_calls: Vec<(ChannelId, String)>,
    archive_calls: Vec<ChannelId>,
    unarchive_calls: Vec<ChannelId>,
    delete_channel_calls: Vec<ChannelId>,
    convert_private_calls: Vec<ChannelId>,
    invite_calls: Vec<(ChannelId, Vec<UserId>)>,
    profile_update_response: Option<crate::types::Profile>,
    user_profile_response: Option<crate::types::Profile>,
    team_profile_fields_response: HashMap<String, String>,
    team_profile_field_defs_response: Option<Vec<api::TeamProfileField>>,
    gif_featured_calls: usize,
    gif_search_calls: Vec<String>,
    edge_search_calls: Vec<(TeamId, String)>,
    canvases_create_calls: Vec<(Option<String>, Option<String>, Option<ChannelId>)>,
    canvases_edit_calls: Vec<String>,
    canvases_delete_calls: Vec<String>,
    canvases_delete_error: Option<String>,
    canvases_access_set_calls: Vec<(String, api::CanvasAccessLevel, Vec<ChannelId>, Vec<UserId>)>,
    canvases_access_delete_calls: Vec<(String, Vec<ChannelId>, Vec<UserId>)>,
    canvases_access_error: Option<String>,
    canvas_comments: Vec<api::CanvasCommentThread>,
    canvas_comments_error: Option<String>,
    canvas_comment_posts: Vec<(String, String, Option<Ts>)>,
    quip_archive_calls: Vec<(ChannelId, Ts, bool)>,
    quip_archive_all_calls: Vec<ChannelId>,
    quip_archive_error: Option<String>,
    fail_canvas_html: bool,
    list_data: api::SlackListData,
    list_meta: Option<api::ListMeta>,
    list_create_item_calls: Vec<String>,
    list_access_set_calls: Vec<(String, api::ListAccessLevel, Vec<ChannelId>, Vec<UserId>)>,
    list_access_delete_calls: Vec<(String, Vec<ChannelId>, Vec<UserId>)>,
    list_access_delete_result: api::ListAccessDeleteResult,
    list_access_error: Option<String>,
    list_record_threads: Vec<Message>,
    files_favorites: Vec<String>,
    files_collections: Vec<api::FileCollection>,
    files_deleted: Vec<api::DeletedFile>,
}

/// One `users.channelSections.channels.bulkUpdate` ask: its insert and remove sides.
type SectionMove = (Option<(String, ChannelId)>, Option<(String, ChannelId)>);
/// One `saved.update` ask: channel, ts, mark, and date_due.
type SavedUpdateCall = (ChannelId, Ts, Option<api::SavedMark>, Option<Option<u64>>);

/// The fake's canned sections: stored order is deliberately not display order (L2
/// points at L1), and "Priority" already holds C1.
fn base_sections() -> Vec<ChannelSection> {
    vec![
        ChannelSection {
            id: "L1".to_owned(),
            name: "Channels".to_owned(),
            kind: SectionKind::Channels,
            emoji: String::new(),
            next_id: None,
            channel_ids: Vec::new(),
        },
        ChannelSection {
            id: "L2".to_owned(),
            name: "Priority".to_owned(),
            kind: SectionKind::Standard,
            emoji: "rocket".to_owned(),
            next_id: Some("L1".to_owned()),
            channel_ids: vec![ChannelId::from("C1")],
        },
    ]
}

/// The mutable section `id` in `state`, seeding the canned sections first so writes to
/// them stick (an empty override means "not yet written", so it falls back to base).
fn effective_section<'a>(state: &'a mut FakeState, id: &str) -> &'a mut ChannelSection {
    if state.sections.is_empty() {
        state.sections = base_sections();
    }
    state
        .sections
        .iter_mut()
        .find(|section| section.id == id)
        .expect("the canned sections hold the asked id")
}

impl FakeBackend {
    pub fn with_history(range: RangeInclusive<u32>) -> Self {
        let fake = Self::default();
        fake.push_history(range);
        fake
    }

    /// The `subscriptions.thread.getView` answer.
    pub fn set_threads_view(&self, view: api::ThreadsView) {
        self.state.lock().unwrap().threads_view = view;
    }

    /// The `activity.feed` answer, and the `messages.list` bodies by channel.
    pub fn set_activity(&self, feed: api::ActivityFeed, bodies: HashMap<ChannelId, Vec<Message>>) {
        let mut state = self.state.lock().unwrap();
        state.activity = feed;
        state.activity_bodies = bodies;
    }

    /// `activity.markRead`/`markUnread` asks so far: (read?, entries).
    pub fn activity_marks(&self) -> Vec<(bool, Vec<api::ActivityEntry>)> {
        self.state.lock().unwrap().activity_marks.clone()
    }

    /// `activity.archive` asks so far.
    pub fn activity_archives(&self) -> Vec<Vec<api::ActivityEntry>> {
        self.state.lock().unwrap().activity_archives.clone()
    }

    pub fn push_history(&self, range: RangeInclusive<u32>) {
        self.state
            .lock()
            .unwrap()
            .history
            .extend(range.map(|i| Message {
                ts: Ts::from(format!("{i}.0")),
                text: format!("m{i}"),
                ..Default::default()
            }));
    }

    pub fn set_channel_history(&self, channel: ChannelId, messages: Vec<Message>) {
        self.state
            .lock()
            .unwrap()
            .history_by_channel
            .insert(channel, messages);
    }

    pub fn set_history_slack_error(&self, channel: ChannelId, code: &str) {
        self.state
            .lock()
            .unwrap()
            .history_errors
            .insert(channel, FakeHistoryError::Slack(code.to_owned()));
    }

    pub fn set_history_auth_expired(&self, channel: ChannelId, code: &str) {
        self.state
            .lock()
            .unwrap()
            .history_errors
            .insert(channel, FakeHistoryError::AuthExpired(code.to_owned()));
    }

    pub fn set_history_status_error(&self, channel: ChannelId, status: u16, body: &str) {
        self.state
            .lock()
            .unwrap()
            .history_errors
            .insert(channel, FakeHistoryError::Status(status, body.to_owned()));
    }

    pub fn clear_history_error(&self, channel: &ChannelId) {
        self.state.lock().unwrap().history_errors.remove(channel);
    }

    pub fn history_channel_calls(&self) -> Vec<ChannelId> {
        self.state.lock().unwrap().history_channel_calls.clone()
    }

    /// A thread rooted at `thread_ts` with one reply per item of `range` (reply `i` gets
    /// ts `{thread_ts}.{i}`), served whole or in pages by `replies_page`.
    pub fn push_thread(&self, thread_ts: &str, range: RangeInclusive<u32>) {
        let mut state = self.state.lock().unwrap();
        state.thread.push(Message {
            ts: Ts::from(thread_ts),
            text: format!("root {thread_ts}"),
            ..Default::default()
        });
        state.thread.extend(range.map(|i| Message {
            ts: Ts::from(format!("{thread_ts}.{i}")),
            thread_ts: Some(Ts::from(thread_ts)),
            text: format!("reply {i}"),
            ..Default::default()
        }));
    }

    /// Make every `replies_page` call fail with `invalid_auth`.
    pub fn fail_replies(&self) {
        self.state.lock().unwrap().fail_replies = true;
    }

    /// Make every `replies_page` call fail with the Slack error `code`.
    pub fn refuse_replies(&self, code: &str) {
        self.state.lock().unwrap().refuse_replies = Some(code.to_owned());
    }

    /// The `conversations.info` answer for every channel.
    pub fn set_info(&self, conversation: Conversation) {
        self.state.lock().unwrap().info = Some(conversation);
    }

    /// Make every `conversations.info` call fail with `channel_not_found`.
    pub fn fail_info(&self) {
        self.state.lock().unwrap().fail_info = true;
    }

    /// `conversations.info` asks, in order.
    pub fn info_calls(&self) -> Vec<ChannelId> {
        self.state.lock().unwrap().info_calls.clone()
    }

    /// The `conversations.members` answer for every channel.
    pub fn set_members(&self, members: Vec<UserId>) {
        self.state.lock().unwrap().members = members;
    }

    /// Make every `conversations.members` call fail with `channel_not_found`.
    pub fn fail_members(&self) {
        self.state.lock().unwrap().fail_members = true;
    }

    /// `conversations.members` asks, in order.
    pub fn member_calls(&self) -> Vec<ChannelId> {
        self.state.lock().unwrap().member_calls.clone()
    }

    /// `conversations.history` limit-1 asks (DM previews), in order.
    pub fn latest_calls(&self) -> Vec<ChannelId> {
        self.state.lock().unwrap().latest_calls.clone()
    }

    /// The `client.dms` answer.
    pub fn set_dms(&self, dms: Vec<Conversation>) {
        self.state.lock().unwrap().dms = dms;
    }

    /// How often `client.dms` was asked.
    pub fn dm_calls(&self) -> usize {
        self.state.lock().unwrap().dm_calls
    }

    /// The `users.conversations` answer: the ids of the user's channel memberships.
    pub fn set_memberships(&self, members: Vec<ChannelId>) {
        self.state.lock().unwrap().memberships = members;
    }

    /// How often `users.conversations` was asked.
    pub fn membership_calls(&self) -> usize {
        self.state.lock().unwrap().membership_calls
    }

    /// Pushes one message into the shared history (unfurl attachments included).
    pub fn push_message(&self, message: Message) {
        self.state.lock().unwrap().history.push(message);
    }

    /// The `pins.list` answer.
    pub fn set_pins(&self, pins: Vec<PinnedItem>) {
        self.state.lock().unwrap().pins = pins;
    }

    /// The `bookmarks.list` answer.
    pub fn set_bookmarks(&self, bookmarks: Vec<ChannelBookmark>) {
        self.state.lock().unwrap().bookmarks = bookmarks;
    }

    /// The `files.list` answer.
    pub fn set_files(&self, files: Vec<File>) {
        self.state.lock().unwrap().files = files;
    }

    /// Make every tab load (`pins.list`, `bookmarks.list`, `files.list`) fail.
    pub fn fail_tab_loads(&self) {
        self.state.lock().unwrap().fail_tab_loads = true;
    }

    /// One tab load's answer: `pick`'s list, or a Slack error once `fail_tab_loads`.
    fn tab_load<T: Clone>(&self, pick: impl FnOnce(&FakeState) -> &Vec<T>) -> api::Result<Vec<T>> {
        let state = self.state.lock().unwrap();
        if state.fail_tab_loads {
            return Err(ApiError::Slack("channel_not_found".into()));
        }
        Ok(pick(&state).clone())
    }

    /// The recorded `bookmarks.add` calls.
    pub fn bookmark_adds(&self) -> Vec<(ChannelId, String, String)> {
        self.state.lock().unwrap().bookmark_adds.clone()
    }

    /// The recorded `pins.add` / `pins.remove` calls.
    pub fn pin_calls(&self) -> Vec<(ChannelId, Ts, bool)> {
        self.state.lock().unwrap().pin_calls.clone()
    }

    /// The recorded `conversations.canvases.create` calls.
    pub fn canvas_creations(&self) -> Vec<ChannelId> {
        self.state.lock().unwrap().canvas_creations.clone()
    }

    /// The `dnd.info` answer for `user`.
    pub fn set_dnd(&self, user: UserId, status: DndStatus) {
        self.state.lock().unwrap().dnd.insert(user, status);
    }

    /// The `users.getPresence` answer for `user`.
    pub fn set_presence(&self, user: UserId, presence: UserPresence) {
        self.state.lock().unwrap().presence.insert(user, presence);
    }

    /// Users asked for `dnd.info`, in order.
    pub fn dnd_calls(&self) -> Vec<UserId> {
        self.state.lock().unwrap().dnd_calls.clone()
    }

    /// Users asked for `users.getPresence`, in order.
    pub fn presence_calls(&self) -> Vec<UserId> {
        self.state.lock().unwrap().presence_calls.clone()
    }

    /// Users asked for `users.info`, in order.
    pub fn user_info_calls(&self) -> Vec<UserId> {
        self.state.lock().unwrap().user_info_calls.clone()
    }

    /// Channels left through `conversations.leave`, in order.
    pub fn leave_calls(&self) -> Vec<ChannelId> {
        self.state.lock().unwrap().leave_calls.clone()
    }

    /// `users.channelSections.set` asks so far: (section id, name, emoji).
    pub fn section_renames(&self) -> Vec<(String, String, String)> {
        self.state.lock().unwrap().section_renames.clone()
    }

    /// `users.channelSections.delete` asks so far.
    pub fn section_deletes(&self) -> Vec<String> {
        self.state.lock().unwrap().section_deletes.clone()
    }

    /// `users.channelSections.channels.bulkUpdate` asks so far: (insert, remove).
    pub fn starred(&self) -> Vec<(ChannelId, bool)> {
        self.state.lock().unwrap().starred.clone()
    }

    pub fn section_moves(&self) -> Vec<SectionMove> {
        self.state.lock().unwrap().section_moves.clone()
    }

    /// The recorded `conversations.setTopic` calls.
    pub fn topic_calls(&self) -> Vec<(ChannelId, String)> {
        self.state.lock().unwrap().topic_calls.clone()
    }

    /// The recorded `conversations.setPurpose` calls.
    pub fn purpose_calls(&self) -> Vec<(ChannelId, String)> {
        self.state.lock().unwrap().purpose_calls.clone()
    }

    /// The `team.info` answer for `team` (an unconfigured team still fails).
    pub fn set_team(&self, team: Team) {
        self.state
            .lock()
            .unwrap()
            .teams
            .insert(team.id.clone(), team);
    }

    /// Teams asked for `team.info`, in order.
    pub fn team_info_calls(&self) -> Vec<TeamId> {
        self.state.lock().unwrap().team_info_calls.clone()
    }

    /// The organization `users.info` answers for `user`.
    pub fn set_user_team(&self, user: UserId, team: TeamId) {
        self.state.lock().unwrap().user_teams.insert(user, team);
    }

    /// `users.prefs.setNotifications` writes, in order.
    pub fn notification_calls(&self) -> Vec<(ChannelId, &'static str, &'static str)> {
        self.state.lock().unwrap().notification_calls.clone()
    }

    pub fn messages(&self) -> Vec<Message> {
        self.state.lock().unwrap().history.clone()
    }

    /// `(latest, cursor)` of every history request.
    pub fn calls(&self) -> Vec<(Option<Ts>, Option<String>)> {
        self.state.lock().unwrap().calls.clone()
    }

    /// `(thread_ts, cursor)` of every `conversations.replies` request.
    pub fn reply_calls(&self) -> Vec<(Ts, Option<String>)> {
        self.state.lock().unwrap().reply_calls.clone()
    }

    pub fn clear_calls(&self) {
        self.state.lock().unwrap().calls.clear();
    }

    /// `search.modules.messages` answers by page; Slack claims `page_count` pages in all.
    pub fn set_search(&self, pages: Vec<Vec<api::RemoteMessageHit>>, page_count: usize) {
        let mut state = self.state.lock().unwrap();
        state.search_page_count = page_count.max(pages.len());
        state.search_pages = pages;
    }

    /// `(query, page)` of every `search.modules.messages` request.
    pub fn search_calls(&self) -> Vec<(String, usize)> {
        self.state.lock().unwrap().search_calls.clone()
    }

    pub fn rate_limit_next(&self, n: u32) {
        self.state.lock().unwrap().rate_limited = n;
    }

    pub fn set_stuck_cursor(&self, stuck: bool) {
        self.state.lock().unwrap().stuck_cursor = stuck;
    }

    pub fn fail_info_transient_for(&self, channel: ChannelId) {
        self.state
            .lock()
            .unwrap()
            .fail_info_transient
            .insert(channel);
    }

    pub fn clear_fail_info_transient(&self) {
        self.state.lock().unwrap().fail_info_transient.clear();
    }

    pub fn set_counts(&self, counts: ClientCounts) {
        self.state.lock().unwrap().counts = counts;
    }

    pub fn counts_calls(&self) -> usize {
        self.state.lock().unwrap().counts_calls
    }
}

impl crate::backend::WorkspaceBackend for FakeBackend {
    async fn user_boot(&self) -> api::Result<UserBoot> {
        if let Some(boot) = self.state.lock().unwrap().user_boot_override.clone() {
            return Ok(boot);
        }
        Ok(UserBoot {
            channels: vec![Conversation {
                id: ChannelId::from("C1"),
                ..Default::default()
            }],
            team: Some(Team {
                id: TeamId::from("T1"),
                name: "Acme".into(),
                domain: "acme".into(),
                ..Default::default()
            }),
            prefs: Some(serde_json::json!({"display_real_names": true})),
            ..Default::default()
        })
    }

    async fn counts(&self) -> api::Result<ClientCounts> {
        let gate = self.state.lock().unwrap().counts_gate.clone();
        if let Some(gate) = gate {
            gate.notified().await;
        }
        let mut state = self.state.lock().unwrap();
        state.counts_calls += 1;
        Ok(state.counts.clone())
    }

    async fn users(&self) -> api::Result<Vec<User>> {
        Ok(vec![User {
            id: UserId::from("U1"),
            ..Default::default()
        }])
    }

    async fn channel_sections(&self) -> api::Result<Vec<ChannelSection>> {
        let state = self.state.lock().unwrap();
        Ok(if state.sections.is_empty() {
            base_sections()
        } else {
            state.sections.clone()
        })
    }

    async fn custom_emoji(&self) -> api::Result<HashMap<String, String>> {
        let state = self.state.lock().unwrap();
        if state.fail_emoji {
            return Err(ApiError::Slack("emoji_unavailable".into()));
        }
        if let Some(ref map) = state.custom_emoji_override {
            return Ok(map.clone());
        }
        Ok(HashMap::from([(
            "party".to_owned(),
            "https://emoji.example/party.png".to_owned(),
        )]))
    }

    async fn dm_list(&self) -> api::Result<Vec<Conversation>> {
        let mut state = self.state.lock().unwrap();
        state.dm_calls += 1;
        if state.fail_dms {
            return Err(ApiError::Slack("dms_unavailable".into()));
        }
        Ok(state.dms.clone())
    }

    async fn channel_memberships(&self) -> api::Result<Vec<Conversation>> {
        let mut state = self.state.lock().unwrap();
        state.membership_calls += 1;
        Ok(state
            .memberships
            .iter()
            .map(|id| Conversation {
                id: id.clone(),
                ..Default::default()
            })
            .collect())
    }

    async fn team_info(&self, team: TeamId) -> api::Result<Team> {
        let mut state = self.state.lock().unwrap();
        state.team_info_calls.push(team.clone());
        state
            .teams
            .get(&team)
            .cloned()
            .ok_or_else(|| ApiError::Slack("team_not_found".into()))
    }

    async fn app_commands(&self) -> api::Result<Vec<api::AppCommand>> {
        Ok(self.state.lock().unwrap().app_commands.clone())
    }
}

impl crate::backend::MessagingBackend for FakeBackend {
    async fn history_page(
        &self,
        channel: ChannelId,
        latest: Option<Ts>,
        cursor: Option<String>,
    ) -> api::Result<Page<Message>> {
        struct DropSignal(Option<tokio::sync::oneshot::Sender<()>>);
        impl Drop for DropSignal {
            fn drop(&mut self) {
                if let Some(tx) = self.0.take() {
                    let _ = tx.send(());
                }
            }
        }
        let (gate, entered_notify, _drop_signal) = {
            let mut state = self.state.lock().unwrap();
            state.history_page_entered += 1;
            (
                state.history_page_gate.clone(),
                state.history_page_entered_notify.clone(),
                DropSignal(state.history_page_dropped.take()),
            )
        };
        if let Some(notify) = entered_notify {
            notify.notify_waiters();
        }
        if let Some(gate) = gate {
            gate.notified().await;
        }
        let mut state = self.state.lock().unwrap();
        state.calls.push((latest.clone(), cursor.clone()));
        state.history_channel_calls.push(channel.clone());
        if let Some(err) = state.history_errors.get(&channel).cloned() {
            return match err {
                FakeHistoryError::Slack(code) => Err(ApiError::Slack(code)),
                FakeHistoryError::AuthExpired(code) => Err(ApiError::AuthExpired(code)),
                FakeHistoryError::Status(status, body) => Err(ApiError::Status { status, body }),
            };
        }
        if state.rate_limited > 0 {
            state.rate_limited -= 1;
            return Err(ApiError::RateLimited {
                retry_after: Duration::from_secs(5),
            });
        }
        let source = state
            .history_by_channel
            .get(&channel)
            .unwrap_or(&state.history);
        let mut messages: Vec<Message> = source
            .iter()
            .filter(|m| latest.as_ref().is_none_or(|l| m.ts < *l))
            .cloned()
            .collect();
        messages.sort_by(|a, b| b.ts.cmp(&a.ts));
        if state.stuck_cursor {
            let end = PAGE.min(messages.len());
            return Ok(Page {
                items: messages[..end].to_vec(),
                next_cursor: Some("stuck".to_owned()),
            });
        }
        let start: usize = cursor.map_or(0, |c| c.parse().unwrap());
        let end = (start + PAGE).min(messages.len());
        Ok(Page {
            items: messages[start..end].to_vec(),
            next_cursor: (end < messages.len()).then(|| end.to_string()),
        })
    }

    async fn history_page_after(
        &self,
        channel: ChannelId,
        oldest: Ts,
        cursor: Option<String>,
    ) -> api::Result<Page<Message>> {
        let mut state = self.state.lock().unwrap();
        state.calls.push((Some(oldest.clone()), cursor.clone()));
        state.history_channel_calls.push(channel.clone());
        if let Some(err) = state.history_errors.get(&channel).cloned() {
            return match err {
                FakeHistoryError::Slack(code) => Err(ApiError::Slack(code)),
                FakeHistoryError::AuthExpired(code) => Err(ApiError::AuthExpired(code)),
                FakeHistoryError::Status(status, body) => Err(ApiError::Status { status, body }),
            };
        }
        let source = state
            .history_by_channel
            .get(&channel)
            .unwrap_or(&state.history);
        let mut messages: Vec<Message> = source.iter().filter(|m| m.ts > oldest).cloned().collect();
        messages.sort_by(|a, b| a.ts.cmp(&b.ts));
        let start: usize = cursor.map_or(0, |c| c.parse().unwrap());
        let end = (start + PAGE).min(messages.len());
        let mut items = messages[start..end].to_vec();
        // Match Slack's newest-first wire order inside the returned slice.
        items.reverse();
        Ok(Page {
            items,
            next_cursor: (end < messages.len()).then(|| end.to_string()),
        })
    }

    async fn replies_page(
        &self,
        _channel: ChannelId,
        thread_ts: Ts,
        cursor: Option<String>,
    ) -> api::Result<Page<Message>> {
        let mut state = self.state.lock().unwrap();
        state.reply_calls.push((thread_ts, cursor.clone()));
        if state.fail_replies {
            return Err(ApiError::AuthExpired("invalid_auth".into()));
        }
        if let Some(code) = &state.refuse_replies {
            return Err(ApiError::Slack(code.clone()));
        }
        if state.stuck_cursor {
            let end = PAGE.min(state.thread.len());
            return Ok(Page {
                items: state.thread[..end].to_vec(),
                next_cursor: Some("stuck".to_owned()),
            });
        }
        let start: usize = cursor.map_or(0, |c| c.parse().unwrap());
        let end = (start + PAGE).min(state.thread.len());
        Ok(Page {
            items: state.thread[start..end].to_vec(),
            next_cursor: (end < state.thread.len()).then(|| end.to_string()),
        })
    }

    async fn latest_message(&self, channel: ChannelId) -> api::Result<Option<Message>> {
        let mut state = self.state.lock().unwrap();
        state.latest_calls.push(channel);
        Ok(state.history.iter().max_by(|a, b| a.ts.cmp(&b.ts)).cloned())
    }

    async fn recent_history(&self, channel: ChannelId, limit: u32) -> api::Result<Vec<Message>> {
        let (gate, entered) = {
            let state = self.state.lock().unwrap();
            (
                state.recent_history_gate.clone(),
                state.recent_history_entered_notify.clone(),
            )
        };
        if let Some(notify) = entered {
            notify.notify_waiters();
        }
        if let Some(gate) = gate {
            gate.notified().await;
        }
        let mut state = self.state.lock().unwrap();
        state.recent_calls.push((channel.clone(), limit));
        let mut items = state
            .recent_by_channel
            .get(&channel)
            .cloned()
            .unwrap_or_else(|| state.history.clone());
        items.sort_by(|a, b| b.ts.cmp(&a.ts));
        items.truncate(limit as usize);
        Ok(items)
    }

    async fn post_message(
        &self,
        channel: ChannelId,
        content: MessageContent,
        thread_ts: Option<Ts>,
        broadcast: bool,
        client_msg_id: Option<String>,
    ) -> api::Result<PostedMessage> {
        let gate = self.state.lock().unwrap().post_message_gate.clone();
        if let Some(gate) = gate {
            gate.notified().await;
        }
        {
            let mut state = self.state.lock().unwrap();
            state
                .post_message_client_msg_ids
                .push(client_msg_id.clone());
            if let Some(ref err) = state.post_message_error {
                return Err(err.to_api_error());
            }
            state
                .posted_messages
                .push((channel.clone(), content.text.clone()));
            if let Some(ref root) = thread_ts {
                state.posted_thread_replies.push((
                    channel.clone(),
                    root.clone(),
                    content.text.clone(),
                    broadcast,
                ));
            }
            if !content.attachments.is_empty() {
                state.posted_attachments.push((
                    channel.clone(),
                    thread_ts.clone(),
                    broadcast,
                    content.attachments.clone(),
                ));
            }
        }
        let ts = Ts::from("100.0");
        let message = Message {
            ts: ts.clone(),
            thread_ts,
            text: content.text,
            blocks: content.blocks,
            attachments: content.attachments,
            ..Default::default()
        };
        Ok(PostedMessage {
            channel,
            ts,
            message: Some(message),
            client_msg_id,
        })
    }

    async fn update_message(
        &self,
        channel: ChannelId,
        ts: Ts,
        content: MessageContent,
    ) -> api::Result<PostedMessage> {
        let mut state = self.state.lock().expect("lock fake state");
        if let Some(ref err) = state.edit_message_error {
            return Err(err.to_api_error());
        }
        state.edit_calls.push((channel, ts, content));
        Ok(PostedMessage::default())
    }

    async fn delete_message(&self, channel: ChannelId, ts: Ts) -> api::Result<()> {
        let mut state = self.state.lock().expect("lock fake state");
        if let Some(ref err) = state.delete_message_error {
            return Err(err.to_api_error());
        }
        state.delete_calls.push((channel, ts));
        Ok(())
    }

    async fn add_reaction(&self, ch: ChannelId, ts: Ts, name: String) -> api::Result<()> {
        let mut state = self.state.lock().unwrap();
        if let Some(ref err) = state.add_reaction_error {
            return Err(err.to_api_error());
        }
        state.reaction_adds.push((ch, ts, name));
        Ok(())
    }

    async fn remove_reaction(&self, ch: ChannelId, ts: Ts, name: String) -> api::Result<()> {
        let mut state = self.state.lock().unwrap();
        if let Some(ref err) = state.remove_reaction_error {
            return Err(err.to_api_error());
        }
        state.reaction_removes.push((ch, ts, name));
        Ok(())
    }

    async fn run_command(
        &self,
        channel: ChannelId,
        command: String,
        args: String,
        _thread_ts: Option<Ts>,
        _team: TeamId,
    ) -> api::Result<()> {
        let mut state = self.state.lock().unwrap();
        state.run_command_calls.push((channel, command, args, None));
        if let Some(err) = state.run_command_error.clone() {
            return Err(ApiError::Slack(err));
        }
        Ok(())
    }

    async fn run_command_for_app(
        &self,
        channel: ChannelId,
        command: String,
        args: String,
        _thread_ts: Option<Ts>,
        _team: TeamId,
        app_id: Option<String>,
    ) -> api::Result<api::CommandResponse> {
        let mut state = self.state.lock().unwrap();
        state
            .run_command_calls
            .push((channel, command, args, app_id));
        if let Some(err) = state.run_command_error.clone() {
            return Err(ApiError::Slack(err));
        }
        Ok(state.run_command_response.clone())
    }

    async fn block_action(
        &self,
        bot: BotId,
        app_id: String,
        team: TeamId,
        _action: serde_json::Value,
        _container: api::ActionContainer,
    ) -> api::Result<()> {
        self.state
            .lock()
            .unwrap()
            .block_action_calls
            .push((bot, app_id, team));
        Ok(())
    }

    async fn attachment_action(
        &self,
        service_id: BotId,
        payload: api::AttachmentActionPayload,
    ) -> api::Result<()> {
        self.state
            .lock()
            .unwrap()
            .attachment_action_calls
            .push((service_id, payload));
        Ok(())
    }

    async fn threads_view(&self) -> api::Result<api::ThreadsView> {
        Ok(self.state.lock().unwrap().threads_view.clone())
    }

    async fn activity_feed(
        &self,
        cursor: Option<String>,
        filter: api::ActivityFeedFilter,
    ) -> api::Result<api::ActivityFeed> {
        let gate = {
            let mut state = self.state.lock().unwrap();
            state.activity_feed_cursors.push(cursor.clone());
            state.activity_feed_filters.push(filter);
            state.activity_feed_gates.pop_front()
        };
        if let Some(gate) = gate {
            gate.notified().await;
        }
        let state = self.state.lock().unwrap();
        if state.fail_activity_feed {
            return Err(ApiError::Slack("activity_unavailable".into()));
        }
        if let Some(page) = state.activity_pages.get(&cursor) {
            return Ok(page.clone());
        }
        Ok(state.activity.clone())
    }

    async fn messages_list(
        &self,
        ids: Vec<(ChannelId, Vec<Ts>)>,
    ) -> api::Result<HashMap<ChannelId, Vec<Message>>> {
        let mut state = self.state.lock().unwrap();
        state.messages_list_calls.push(ids.clone());
        if state.fail_messages_list {
            return Err(ApiError::Slack("messages_list_failed".into()));
        }
        Ok(ids
            .into_iter()
            .map(|(channel, stamps)| {
                let messages = state
                    .activity_bodies
                    .get(&channel)
                    .map(|all| {
                        all.iter()
                            .filter(|msg| stamps.contains(&msg.ts))
                            .cloned()
                            .collect()
                    })
                    .unwrap_or_default();
                (channel, messages)
            })
            .collect())
    }

    async fn activity_mark_read(&self, entries: Vec<api::ActivityEntry>) -> api::Result<()> {
        self.state
            .lock()
            .unwrap()
            .activity_marks
            .push((true, entries));
        Ok(())
    }

    async fn activity_mark_unread(&self, entries: Vec<api::ActivityEntry>) -> api::Result<()> {
        self.state
            .lock()
            .unwrap()
            .activity_marks
            .push((false, entries));
        Ok(())
    }

    async fn activity_archive(&self, entries: Vec<api::ActivityEntry>) -> api::Result<()> {
        self.state.lock().unwrap().activity_archives.push(entries);
        Ok(())
    }

    async fn mark_read(&self, channel: ChannelId, ts: Ts) -> api::Result<()> {
        let mut state = self.state.lock().expect("lock fake state");
        state.mark_calls.push((channel, ts));
        if let Some(ref err) = state.mark_read_error {
            return Err(err.to_api_error());
        }
        if state.mark_read_ok {
            Ok(())
        } else {
            Err(ApiError::AuthExpired("invalid_auth".into()))
        }
    }

    async fn mark_thread_read(&self, channel: ChannelId, thread_ts: Ts, ts: Ts) -> api::Result<()> {
        let mut state = self.state.lock().unwrap();
        state.thread_mark_calls.push((channel, thread_ts, ts));
        if let Some(code) = state.thread_mark_error {
            return Err(ApiError::Slack(code.into()));
        }
        Ok(())
    }

    async fn mark_all_read(&self) -> api::Result<()> {
        let mut state = self.state.lock().unwrap();
        state.mark_all_read_calls += 1;
        if state.mark_all_read_ok {
            Ok(())
        } else {
            Err(ApiError::AuthExpired("invalid_auth".into()))
        }
    }

    async fn set_thread_subscribed(
        &self,
        _: ChannelId,
        thread_ts: Ts,
        last_read: Ts,
        subscribed: bool,
    ) -> api::Result<()> {
        let mut state = self.state.lock().unwrap();
        state
            .subscription_calls
            .push((thread_ts, last_read, subscribed));
        Ok(())
    }

    async fn pins(&self, _: ChannelId) -> api::Result<Vec<PinnedItem>> {
        self.tab_load(|state| &state.pins)
    }

    async fn set_pinned(&self, channel: ChannelId, ts: Ts, pinned: bool) -> api::Result<()> {
        let mut state = self.state.lock().expect("lock fake state");
        if let Some(ref err) = state.pin_error {
            return Err(err.to_api_error());
        }
        state.pin_calls.push((channel, ts, pinned));
        Ok(())
    }

    async fn bookmarks(&self, _: ChannelId) -> api::Result<Vec<ChannelBookmark>> {
        self.tab_load(|state| &state.bookmarks)
    }

    async fn add_bookmark(
        &self,
        channel: ChannelId,
        title: String,
        url: String,
    ) -> api::Result<()> {
        let mut state = self.state.lock().unwrap();
        state
            .bookmark_adds
            .push((channel, title.clone(), url.clone()));
        state.bookmarks.push(ChannelBookmark {
            id: "BkNew".to_owned(),
            title,
            link: Some(url),
            kind: Some("link".to_owned()),
            ..Default::default()
        });
        Ok(())
    }

    async fn schedule_message(
        &self,
        channel: ChannelId,
        post_at: u64,
        content: MessageContent,
        thread_ts: Option<Ts>,
    ) -> api::Result<api::ScheduledMessageCreated> {
        let mut state = self.state.lock().unwrap();
        let id = format!("Q{}", state.scheduled.len() + 1);
        state.scheduled.push(api::ScheduledMessage {
            id: id.clone(),
            channel_id: channel.clone(),
            thread_ts,
            post_at,
            date_created: 1_760_000_000,
            text: content.text,
            blocks: content.blocks,
        });
        Ok(api::ScheduledMessageCreated {
            scheduled_message_id: id,
            channel,
            post_at,
        })
    }

    async fn scheduled_messages(&self) -> api::Result<Vec<api::ScheduledMessage>> {
        Ok(self.state.lock().unwrap().scheduled.clone())
    }

    async fn delete_scheduled_message(
        &self,
        _channel: ChannelId,
        scheduled_message_id: String,
    ) -> api::Result<()> {
        self.state
            .lock()
            .unwrap()
            .scheduled
            .retain(|m| m.id != scheduled_message_id);
        Ok(())
    }

    async fn drafts_list(&self) -> api::Result<Vec<api::CloudDraft>> {
        let (gate, drafts) = {
            let mut state = self.state.lock().unwrap();
            state.drafts_list_calls += 1;
            (state.drafts_list_gate.clone(), state.cloud_drafts.clone())
        };
        if let Some(gate) = gate {
            gate.notified().await;
        }
        Ok(drafts)
    }

    async fn drafts_create(
        &self,
        channel: ChannelId,
        blocks: Vec<Block>,
    ) -> api::Result<Option<api::DraftHandle>> {
        self.drafts_create_in_thread(channel, None, blocks).await
    }

    async fn drafts_create_in_thread(
        &self,
        channel: ChannelId,
        thread_ts: Option<Ts>,
        blocks: Vec<Block>,
    ) -> api::Result<Option<api::DraftHandle>> {
        let gate = {
            let mut state = self.state.lock().unwrap();
            state.draft_creates.push((channel.clone(), blocks.clone()));
            state.draft_create_gate.clone()
        };
        if let Some(gate) = gate {
            gate.notified().await;
        }
        let mut state = self.state.lock().unwrap();
        if let Some(code) = state.draft_write_error {
            return Err(draft_write_failure(code));
        }
        let n = state.draft_creates.len();
        let handle = api::DraftHandle {
            id: format!("Dr{n:02}"),
            last_updated_ts: Some(format!("{n}.0000000")),
        };
        state
            .cloud_drafts
            .retain(|d| !(d.channel == channel && d.thread_ts == thread_ts));
        state.cloud_drafts.push(api::CloudDraft {
            id: handle.id.clone(),
            channel,
            thread_ts,
            text: "flattened fallback".into(),
            blocks,
            updated_secs: Some(1_700_000_000 + n as u64),
            last_updated_ts: handle.last_updated_ts.clone(),
        });
        Ok(Some(handle))
    }

    async fn drafts_update(
        &self,
        draft: api::DraftHandle,
        channel: ChannelId,
        blocks: Vec<Block>,
    ) -> api::Result<api::DraftHandle> {
        self.drafts_update_in_thread(draft, channel, None, blocks)
            .await
    }

    async fn drafts_update_in_thread(
        &self,
        draft: api::DraftHandle,
        channel: ChannelId,
        thread_ts: Option<Ts>,
        blocks: Vec<Block>,
    ) -> api::Result<api::DraftHandle> {
        let mut state = self.state.lock().unwrap();
        state
            .draft_updates
            .push((draft.clone(), channel.clone(), blocks.clone()));
        if let Some(code) = state.draft_update_error.or(state.draft_write_error) {
            return Err(draft_write_failure(code));
        }
        let n = state.draft_updates.len();
        let updated = api::DraftHandle {
            last_updated_ts: Some(format!("{n}.5000000")),
            ..draft
        };
        state.cloud_drafts.retain(|d| d.id != updated.id);
        state.cloud_drafts.push(api::CloudDraft {
            id: updated.id.clone(),
            channel,
            thread_ts,
            text: "flattened fallback".into(),
            blocks,
            updated_secs: Some(1_700_000_100 + n as u64),
            last_updated_ts: updated.last_updated_ts.clone(),
        });
        Ok(updated)
    }

    async fn drafts_delete(&self, draft: api::DraftHandle) -> api::Result<()> {
        let gate = {
            let mut state = self.state.lock().unwrap();
            state.draft_deletes.push(draft.clone());
            state.draft_delete_gate.clone()
        };
        if let Some(gate) = gate {
            gate.notified().await;
        }
        let mut state = self.state.lock().unwrap();
        if let Some(code) = state.draft_write_error {
            return Err(draft_write_failure(code));
        }
        if state.fail_draft_delete {
            return Err(ApiError::Slack("draft_delete_failed".into()));
        }
        state.cloud_drafts.retain(|d| d.id != draft.id);
        Ok(())
    }

    async fn saved_list(&self, filter: &'static str) -> api::Result<Vec<api::SavedItem>> {
        let state = self.state.lock().unwrap();
        if state.fail_saved_filters.contains(filter) {
            return Err(ApiError::Slack(format!("saved_{filter}_failed")));
        }
        Ok(state
            .saved_by_filter
            .get(filter)
            .cloned()
            .unwrap_or_default())
    }

    async fn saved_add(
        &self,
        channel: ChannelId,
        ts: Ts,
        date_due: Option<u64>,
    ) -> api::Result<()> {
        let mut state = self.state.lock().unwrap();
        state.saved_add_calls.push((channel, ts, date_due));
        if let Some(err) = state.saved_add_error.clone() {
            return Err(ApiError::Slack(err));
        }
        Ok(())
    }

    async fn saved_update(
        &self,
        channel: ChannelId,
        ts: Ts,
        mark: Option<api::SavedMark>,
        date_due: Option<Option<u64>>,
    ) -> api::Result<()> {
        self.state
            .lock()
            .unwrap()
            .saved_update_calls
            .push((channel, ts, mark, date_due));
        Ok(())
    }

    async fn saved_delete(&self, channel: ChannelId, ts: Ts) -> api::Result<()> {
        self.state
            .lock()
            .unwrap()
            .saved_delete_calls
            .push((channel, ts));
        Ok(())
    }

    async fn saved_clear_completed(&self) -> api::Result<()> {
        self.state.lock().unwrap().saved_clear_completed_calls += 1;
        Ok(())
    }

    async fn save_file(&self, file_id: String, date_due: Option<u64>) -> api::Result<()> {
        let mut state = self.state.lock().unwrap();
        state.save_file_calls.push((file_id, date_due));
        if let Some(err) = state.save_file_error.clone() {
            return Err(ApiError::Slack(err));
        }
        Ok(())
    }
}

impl crate::backend::ChannelsBackend for FakeBackend {
    async fn conversation_info(&self, channel: ChannelId) -> api::Result<Conversation> {
        let mut state = self.state.lock().unwrap();
        state.info_calls.push(channel.clone());
        if state.fail_info_transient.contains(&channel) {
            return Err(ApiError::RateLimited {
                retry_after: Duration::from_secs(1),
            });
        }
        if state.fail_info {
            return Err(ApiError::Slack("channel_not_found".into()));
        }
        let info = state.info.clone();
        Ok(match info {
            Some(mut conversation) => {
                conversation.id = channel;
                conversation
            }
            None => Conversation {
                id: channel,
                is_archived: true,
                ..Default::default()
            },
        })
    }

    async fn conversation_members(&self, channel: ChannelId) -> api::Result<Vec<UserId>> {
        let mut state = self.state.lock().unwrap();
        state.member_calls.push(channel);
        if state.fail_members {
            return Err(ApiError::Slack("channel_not_found".into()));
        }
        Ok(state.members.clone())
    }

    async fn leave_conversation(&self, channel: ChannelId) -> api::Result<()> {
        self.state.lock().unwrap().leave_calls.push(channel);
        Ok(())
    }

    async fn join_conversation(&self, channel: ChannelId) -> api::Result<Conversation> {
        Ok(Conversation {
            id: channel,
            ..Default::default()
        })
    }

    async fn set_topic(&self, channel: ChannelId, topic: String) -> api::Result<Conversation> {
        self.state
            .lock()
            .unwrap()
            .topic_calls
            .push((channel.clone(), topic.clone()));
        Ok(Conversation {
            id: channel,
            topic: Some(crate::types::TopicPurpose {
                value: topic,
                ..Default::default()
            }),
            ..Default::default()
        })
    }

    async fn set_purpose(&self, channel: ChannelId, purpose: String) -> api::Result<Conversation> {
        self.state
            .lock()
            .unwrap()
            .purpose_calls
            .push((channel.clone(), purpose.clone()));
        Ok(Conversation {
            id: channel,
            purpose: Some(crate::types::TopicPurpose {
                value: purpose,
                ..Default::default()
            }),
            ..Default::default()
        })
    }

    async fn channel_managers(&self, _: ChannelId) -> api::Result<Vec<UserId>> {
        Ok(self.state.lock().unwrap().managers.clone())
    }

    async fn open_dm(&self, users: Vec<UserId>) -> api::Result<Conversation> {
        if users.len() > 1 {
            Ok(Conversation {
                id: ChannelId::from("G9"),
                is_mpim: true,
                members: users,
                ..Default::default()
            })
        } else {
            Ok(Conversation {
                id: ChannelId::from("D9"),
                is_im: true,
                user: users.into_iter().next(),
                ..Default::default()
            })
        }
    }

    async fn create_section(&self, name: String) -> api::Result<api::SectionCreated> {
        self.state.lock().unwrap().sections.push(ChannelSection {
            id: "LNEW".to_owned(),
            name,
            kind: SectionKind::Standard,
            emoji: String::new(),
            next_id: None,
            channel_ids: Vec::new(),
        });
        Ok(api::SectionCreated {
            channel_section_id: "LNEW".to_owned(),
        })
    }

    async fn rename_section(
        &self,
        section: String,
        name: String,
        emoji: String,
    ) -> api::Result<()> {
        let mut state = self.state.lock().unwrap();
        state
            .section_renames
            .push((section.clone(), name.clone(), emoji));
        let target = effective_section(&mut state, &section);
        target.name = name;
        Ok(())
    }

    async fn delete_section(&self, section: String) -> api::Result<()> {
        let mut state = self.state.lock().unwrap();
        state.section_deletes.push(section.clone());
        if state.sections.is_empty() {
            state.sections = base_sections();
        }
        state.sections.retain(|known| known.id != section);
        Ok(())
    }

    async fn set_starred(&self, channel: ChannelId, starred: bool) -> api::Result<()> {
        let delay = self
            .state
            .lock()
            .unwrap()
            .add_star_delay
            .filter(|_| starred);
        if let Some(delay) = delay {
            tokio::time::sleep(delay).await;
        }
        let mut state = self.state.lock().unwrap();
        state.starred.push((channel, starred));
        if state.fail_star {
            return Err(ApiError::Slack("not_allowed".into()));
        }
        Ok(())
    }

    async fn move_channel(
        &self,
        insert: Option<(String, ChannelId)>,
        remove: Option<(String, ChannelId)>,
    ) -> api::Result<()> {
        let mut state = self.state.lock().unwrap();
        state.section_moves.push((insert.clone(), remove.clone()));
        if state.sections.is_empty() {
            state.sections = base_sections();
        }
        if let Some((from, channel)) = remove
            && let Some(source) = state.sections.iter_mut().find(|s| s.id == from)
        {
            source.channel_ids.retain(|id| *id != channel);
        }
        if let Some((to, channel)) = insert
            && let Some(target) = state.sections.iter_mut().find(|s| s.id == to)
            && !target.channel_ids.contains(&channel)
        {
            target.channel_ids.push(channel);
        }
        Ok(())
    }

    async fn create_channel(&self, name: String, is_private: bool) -> api::Result<Conversation> {
        Ok(Conversation {
            id: ChannelId::from("CNEW1"),
            name: Some(name),
            is_channel: !is_private,
            is_group: is_private,
            is_private,
            is_member: true,
            ..Default::default()
        })
    }

    async fn rename_channel(&self, channel: ChannelId, name: String) -> api::Result<Conversation> {
        self.state
            .lock()
            .unwrap()
            .rename_channel_calls
            .push((channel.clone(), name.clone()));
        Ok(Conversation {
            id: channel,
            name: Some(name),
            ..Default::default()
        })
    }

    async fn archive_channel(&self, channel: ChannelId) -> api::Result<()> {
        self.state.lock().unwrap().archive_calls.push(channel);
        Ok(())
    }

    async fn unarchive_channel(&self, channel: ChannelId) -> api::Result<()> {
        self.state.lock().unwrap().unarchive_calls.push(channel);
        Ok(())
    }

    async fn delete_channel(&self, channel: ChannelId) -> api::Result<()> {
        self.state
            .lock()
            .unwrap()
            .delete_channel_calls
            .push(channel);
        Ok(())
    }

    async fn convert_channel_to_private(&self, channel: ChannelId) -> api::Result<Conversation> {
        self.state
            .lock()
            .unwrap()
            .convert_private_calls
            .push(channel.clone());
        Ok(Conversation {
            id: channel,
            is_private: true,
            is_group: true,
            ..Default::default()
        })
    }

    async fn invite_to_channel(
        &self,
        channel: ChannelId,
        users: Vec<UserId>,
    ) -> api::Result<Conversation> {
        self.state
            .lock()
            .unwrap()
            .invite_calls
            .push((channel.clone(), users));
        Ok(Conversation {
            id: channel,
            ..Default::default()
        })
    }
}

impl crate::backend::UsersBackend for FakeBackend {
    /// Every id resolves, to a profile named `ext-<id>`.
    async fn user_info(&self, user: UserId) -> api::Result<User> {
        let mut state = self.state.lock().unwrap();
        state.user_info_calls.push(user.clone());
        if let Some(code) = state.user_info_errors.get(&user).copied() {
            return Err(ApiError::Slack(code.into()));
        }
        let profile_team = state.user_profile_teams.get(&user).cloned();
        Ok(User {
            name: format!("ext-{}", user.as_str()),
            team_id: state.user_teams.get(&user).cloned(),
            profile: slackless_types::Profile {
                team: profile_team,
                ..Default::default()
            },
            id: user,
            ..Default::default()
        })
    }

    async fn bot_info(&self, bot: BotId) -> api::Result<BotProfile> {
        let gate = {
            let mut state = self.state.lock().unwrap();
            state.bot_info_calls.push(bot.clone());
            state.bot_info_gate.clone()
        };
        if let Some(gate) = gate {
            gate.notified().await;
        }
        let state = self.state.lock().unwrap();
        if let Some(code) = state.bot_info_errors.get(&bot).copied() {
            return Err(ApiError::Slack(code.into()));
        }
        if state.fail_bots.contains(&bot) {
            return Err(ApiError::Slack("missing_scope".into()));
        }
        Ok(state.bots.get(&bot).cloned().unwrap_or(BotProfile {
            id: bot.clone(),
            name: format!("bot-{}", bot.as_str()),
            ..Default::default()
        }))
    }

    async fn user_presence(&self, user: UserId) -> api::Result<UserPresence> {
        let mut state = self.state.lock().unwrap();
        state.presence_calls.push(user.clone());
        if let Some(code) = state.presence_errors.get(&user).copied() {
            return Err(ApiError::Slack(code.into()));
        }
        if state.fail_presence {
            return Err(ApiError::Slack("internal_error".into()));
        }
        Ok(state.presence.get(&user).cloned().unwrap_or(UserPresence {
            presence: Presence::Away,
            online: None,
            auto_away: None,
            manual_away: None,
            connection_count: None,
            last_activity: None,
        }))
    }

    async fn update_profile(
        &self,
        _update: api::ProfileUpdate,
    ) -> api::Result<slackless_types::Profile> {
        Ok(self
            .state
            .lock()
            .unwrap()
            .profile_update_response
            .clone()
            .unwrap_or_default())
    }

    async fn user_profile(&self, _user: UserId) -> api::Result<slackless_types::Profile> {
        Ok(self
            .state
            .lock()
            .unwrap()
            .user_profile_response
            .clone()
            .unwrap_or_default())
    }

    async fn team_profile_fields(&self) -> api::Result<HashMap<String, String>> {
        Ok(self
            .state
            .lock()
            .unwrap()
            .team_profile_fields_response
            .clone())
    }

    async fn team_profile_field_defs(&self) -> api::Result<Vec<api::TeamProfileField>> {
        let state = self.state.lock().unwrap();
        if let Some(defs) = state.team_profile_field_defs_response.clone() {
            return Ok(defs);
        }
        Ok(state
            .team_profile_fields_response
            .iter()
            .map(|(id, label)| api::TeamProfileField {
                id: id.clone(),
                label: label.clone(),
                field_name: None,
                is_hidden: false,
                is_locked: false,
                lock_reason: None,
            })
            .collect())
    }

    async fn set_notification_pref(
        &self,
        channel: ChannelId,
        name: &'static str,
        value: &'static str,
    ) -> api::Result<()> {
        let mut state = self.state.lock().unwrap();
        state.notification_calls.push((channel, name, value));
        Ok(())
    }

    async fn set_global_notification_pref(
        &self,
        _name: String,
        _value: String,
        _sync: bool,
    ) -> api::Result<()> {
        if let Some(err) = self
            .state
            .lock()
            .expect("lock fake state")
            .fail_global_notification_pref
            .clone()
        {
            return Err(ApiError::Slack(err));
        }
        Ok(())
    }

    async fn set_user_pref(&self, _name: String, _value: String) -> api::Result<()> {
        if let Some(err) = self
            .state
            .lock()
            .expect("lock fake state")
            .fail_user_pref
            .clone()
        {
            return Err(ApiError::Slack(err));
        }
        Ok(())
    }

    async fn dnd_info(&self, user: UserId) -> api::Result<DndStatus> {
        let mut state = self.state.lock().unwrap();
        state.dnd_calls.push(user.clone());
        if let Some(code) = state.dnd_errors.get(&user).copied() {
            return Err(ApiError::Slack(code.into()));
        }
        Ok(state.dnd.get(&user).cloned().unwrap_or_default())
    }

    async fn self_dnd_info(&self) -> api::Result<DndStatus> {
        Ok(self.state.lock().unwrap().self_dnd.clone())
    }

    async fn set_dnd_snooze(&self, minutes: u32) -> api::Result<DndStatus> {
        let delay = self.state.lock().unwrap().snooze_delay;
        if let Some(delay) = delay {
            tokio::time::sleep(delay).await;
        }
        self.state.lock().unwrap().snooze_calls.push(Some(minutes));
        Ok(DndStatus {
            snooze_enabled: true,
            snooze_endtime: Some(minutes as i64 * 60),
            ..Default::default()
        })
    }

    async fn end_dnd_snooze(&self) -> api::Result<DndStatus> {
        let mut state = self.state.lock().unwrap();
        state.snooze_calls.push(None);
        if state.end_snooze_fails {
            return Err(ApiError::Slack("snooze_not_active".to_owned()));
        }
        drop(state);
        Ok(DndStatus {
            snooze_enabled: false,
            ..Default::default()
        })
    }

    async fn usergroups(&self) -> api::Result<Vec<crate::types::Usergroup>> {
        Ok(self.state.lock().unwrap().usergroups.clone())
    }

    async fn create_usergroup(
        &self,
        name: String,
        handle: String,
        description: String,
        _channels: Vec<ChannelId>,
    ) -> api::Result<crate::types::Usergroup> {
        let mut state = self.state.lock().unwrap();
        if state.fail_usergroup_create {
            return Err(ApiError::Slack("name_already_exists".into()));
        }
        let ug = crate::types::Usergroup {
            id: crate::types::UsergroupId::from(format!("S_NEW_{}", state.usergroups.len() + 1)),
            name,
            handle,
            description: Some(description),
            ..Default::default()
        };
        state.usergroups.push(ug.clone());
        Ok(ug)
    }

    async fn disable_usergroup(
        &self,
        usergroup: crate::types::UsergroupId,
    ) -> api::Result<crate::types::Usergroup> {
        let mut state = self.state.lock().unwrap();
        state.usergroup_disable_calls.push(usergroup.clone());
        state.usergroups.retain(|g| g.id != usergroup);
        Ok(crate::types::Usergroup {
            id: usergroup,
            date_delete: 1_700_000_000,
            ..Default::default()
        })
    }

    async fn enable_usergroup(
        &self,
        usergroup: crate::types::UsergroupId,
    ) -> api::Result<crate::types::Usergroup> {
        let mut state = self.state.lock().unwrap();
        state.usergroup_enable_calls.push(usergroup.clone());
        let ug = crate::types::Usergroup {
            id: usergroup.clone(),
            name: "Engineering".to_owned(),
            handle: "eng".to_owned(),
            ..Default::default()
        };
        if !state.usergroups.iter().any(|g| g.id == usergroup) {
            state.usergroups.push(ug.clone());
        }
        Ok(ug)
    }

    async fn usergroup_users(
        &self,
        usergroup: crate::types::UsergroupId,
    ) -> api::Result<Vec<UserId>> {
        Ok(self
            .state
            .lock()
            .unwrap()
            .usergroup_users
            .get(&usergroup)
            .cloned()
            .unwrap_or_default())
    }

    async fn update_usergroup_users(
        &self,
        usergroup: crate::types::UsergroupId,
        users: Vec<UserId>,
    ) -> api::Result<crate::types::Usergroup> {
        let mut state = self.state.lock().unwrap();
        state
            .usergroup_users_update_calls
            .push((usergroup.clone(), users.clone()));
        let count = users.len() as u32;
        state.usergroup_users.insert(usergroup.clone(), users);
        if let Some(existing) = state.usergroups.iter_mut().find(|g| g.id == usergroup) {
            existing.user_count = Some(count);
            return Ok(existing.clone());
        }
        Ok(crate::types::Usergroup {
            id: usergroup,
            user_count: Some(count),
            ..Default::default()
        })
    }
}

impl crate::backend::FilesBackend for FakeBackend {
    async fn files(&self, _: FilesFilter) -> api::Result<Vec<File>> {
        self.tab_load(|state| &state.files)
    }

    async fn upload_files(
        &self,
        channel: ChannelId,
        thread_ts: Option<Ts>,
        content: Option<MessageContent>,
        files: Vec<api::UploadFile>,
    ) -> api::Result<Vec<File>> {
        self.upload_files_with_broadcast(channel, thread_ts, false, content, files)
            .await
    }

    async fn upload_files_with_broadcast(
        &self,
        channel: ChannelId,
        thread_ts: Option<Ts>,
        broadcast: bool,
        content: Option<MessageContent>,
        files: Vec<api::UploadFile>,
    ) -> api::Result<Vec<File>> {
        let names = files.iter().map(|f| f.filename.clone()).collect();
        self.state
            .lock()
            .expect("lock fake state")
            .upload_calls
            .push((channel, thread_ts, broadcast, content, names));
        Ok(files
            .into_iter()
            .enumerate()
            .map(|(i, f)| File {
                id: crate::types::FileId::from(format!("FUP{i}")),
                name: Some(f.filename),
                size: Some(f.bytes.len() as i64),
                ..Default::default()
            })
            .collect())
    }

    async fn files_favorites_list(&self) -> api::Result<Vec<String>> {
        let state = self.state.lock().unwrap();
        if state.auth_expired_collab {
            return Err(ApiError::AuthExpired("token_revoked".into()));
        }
        if state.fail_files_favorites {
            return Err(ApiError::Slack("internal_error".into()));
        }
        Ok(state.files_favorites.clone())
    }

    async fn files_collections_list(&self) -> api::Result<Vec<api::FileCollection>> {
        let state = self.state.lock().expect("lock fake state");
        if state.auth_expired_collab {
            return Err(ApiError::AuthExpired("token_revoked".into()));
        }
        if state.fail_files_collections {
            return Err(ApiError::Slack("collections_failed".into()));
        }
        Ok(state.files_collections.clone())
    }

    async fn files_recently_deleted(&self) -> api::Result<Vec<api::DeletedFile>> {
        let state = self.state.lock().expect("lock fake state");
        if state.auth_expired_collab {
            return Err(ApiError::AuthExpired("token_revoked".into()));
        }
        if state.fail_files_deleted {
            return Err(ApiError::Slack("deleted_failed".into()));
        }
        Ok(state.files_deleted.clone())
    }

    async fn files_info(&self, file_id: String) -> api::Result<File> {
        let mut state = self.state.lock().expect("lock fake state");
        state.files_info_calls.push(file_id.clone());
        if state.auth_expired_collab {
            return Err(ApiError::AuthExpired("token_revoked".into()));
        }
        state
            .files_info_map
            .get(&file_id)
            .cloned()
            .ok_or_else(|| ApiError::Slack("file_not_found".into()))
    }
}

impl crate::backend::CollabBackend for FakeBackend {
    async fn block_suggestions(
        &self,
        _req: api::BlockSuggestionsRequest<'_>,
    ) -> api::Result<Vec<(String, String)>> {
        if self.state.lock().unwrap().fail_block_suggestions {
            return Err(ApiError::Slack("suggestions_failed".into()));
        }
        Ok(vec![("Option A".to_owned(), "a".to_owned())])
    }

    async fn edge_search(
        &self,
        team_id: TeamId,
        query: String,
    ) -> api::Result<api::EdgeSearchResults> {
        let mut state = self.state.lock().unwrap();
        state.edge_search_calls.push((team_id, query));
        if state.auth_expired_collab {
            return Err(ApiError::AuthExpired("token_revoked".into()));
        }
        Ok(api::EdgeSearchResults {
            users: vec![User {
                id: UserId::from("U9"),
                name: "bob".into(),
                ..Default::default()
            }],
            channels: Vec::new(),
        })
    }

    async fn search_remote_messages(
        &self,
        query: String,
        _sort: api::SearchSort,
        page: usize,
        _only_my_channels: bool,
    ) -> api::Result<api::RemoteMessagePage> {
        let mut state = self.state.lock().unwrap();
        if state.auth_expired_collab {
            return Err(ApiError::AuthExpired("token_revoked".into()));
        }
        state.search_calls.push((query, page));
        Ok(api::RemoteMessagePage {
            hits: state
                .search_pages
                .get(page.saturating_sub(1))
                .cloned()
                .unwrap_or_default(),
            page,
            page_count: state.search_page_count,
            ..Default::default()
        })
    }

    async fn search_remote_files(
        &self,
        _query: String,
        _sort: api::SearchSort,
        page: usize,
    ) -> api::Result<api::RemoteFilePage> {
        if self.state.lock().unwrap().auth_expired_collab {
            return Err(ApiError::AuthExpired("token_revoked".into()));
        }
        Ok(api::RemoteFilePage {
            page,
            ..Default::default()
        })
    }

    async fn gif_featured(&self, _limit: u32) -> api::Result<Vec<api::GifItem>> {
        self.state.lock().unwrap().gif_featured_calls += 1;
        Ok(vec![api::GifItem {
            id: "g1".into(),
            title: "featured".into(),
            still_url: "https://gif.example/1s.gif".into(),
            preview_url: "https://gif.example/1p.gif".into(),
            url: "https://gif.example/1".into(),
        }])
    }

    async fn gif_search(&self, query: String, _limit: u32) -> api::Result<Vec<api::GifItem>> {
        let mut state = self.state.lock().unwrap();
        state.gif_search_calls.push(query);
        if state.fail_gifs {
            return Err(ApiError::Slack("gif_backend_down".into()));
        }
        Ok(vec![api::GifItem {
            id: "g2".into(),
            title: "cats".into(),
            still_url: "https://gif.example/2s.gif".into(),
            preview_url: "https://gif.example/2p.gif".into(),
            url: "https://gif.example/2".into(),
        }])
    }

    async fn create_canvas(&self, channel: ChannelId) -> api::Result<String> {
        self.state.lock().unwrap().canvas_creations.push(channel);
        Ok("F07NEW".to_owned())
    }

    async fn fetch_canvas_html(&self, _file_id: String) -> api::Result<(String, String)> {
        if self.state.lock().unwrap().fail_canvas_html {
            return Err(ApiError::Slack("canvas_not_found".into()));
        }
        Ok((
            "Sample canvas".to_owned(),
            "<h1>Sample canvas</h1><p>Hello</p>".to_owned(),
        ))
    }

    async fn canvases_create(
        &self,
        title: Option<String>,
        markdown: Option<String>,
        channel: Option<ChannelId>,
    ) -> api::Result<api::CanvasCreated> {
        self.state
            .lock()
            .unwrap()
            .canvases_create_calls
            .push((title, markdown, channel));
        Ok(api::CanvasCreated {
            canvas_id: "FCANVAS1".to_owned(),
        })
    }

    async fn canvases_edit(&self, file_id: String, _op: api::CanvasEditOp) -> api::Result<()> {
        self.state.lock().unwrap().canvases_edit_calls.push(file_id);
        Ok(())
    }

    async fn canvases_delete(&self, canvas_id: String) -> api::Result<()> {
        let mut state = self.state.lock().unwrap();
        state.canvases_delete_calls.push(canvas_id);
        if let Some(err) = state.canvases_delete_error.clone() {
            return Err(ApiError::Slack(err));
        }
        Ok(())
    }

    async fn canvases_access_set(
        &self,
        canvas_id: String,
        access_level: api::CanvasAccessLevel,
        channel_ids: Vec<ChannelId>,
        user_ids: Vec<UserId>,
    ) -> api::Result<()> {
        let mut state = self.state.lock().unwrap();
        state
            .canvases_access_set_calls
            .push((canvas_id, access_level, channel_ids, user_ids));
        if let Some(err) = state.canvases_access_error.clone() {
            return Err(ApiError::Slack(err));
        }
        Ok(())
    }

    async fn canvases_access_delete(
        &self,
        canvas_id: String,
        channel_ids: Vec<ChannelId>,
        user_ids: Vec<UserId>,
    ) -> api::Result<()> {
        let mut state = self.state.lock().unwrap();
        state
            .canvases_access_delete_calls
            .push((canvas_id, channel_ids, user_ids));
        if let Some(err) = state.canvases_access_error.clone() {
            return Err(ApiError::Slack(err));
        }
        Ok(())
    }

    async fn canvas_comments_list(
        &self,
        _canvas_id: String,
    ) -> api::Result<Vec<api::CanvasCommentThread>> {
        let state = self.state.lock().unwrap();
        if let Some(err) = state.canvas_comments_error.clone() {
            return Err(ApiError::Slack(err));
        }
        Ok(state.canvas_comments.clone())
    }

    async fn canvas_comment_post(
        &self,
        canvas_id: String,
        text: String,
        thread_ts: Option<Ts>,
    ) -> api::Result<PostedMessage> {
        let mut state = self.state.lock().unwrap();
        state
            .canvas_comment_posts
            .push((canvas_id, text, thread_ts));
        if let Some(err) = state.canvas_comments_error.clone() {
            return Err(ApiError::Slack(err));
        }
        Ok(PostedMessage::default())
    }

    async fn quip_thread_archive(&self, channel_id: ChannelId, thread_ts: Ts) -> api::Result<()> {
        let mut state = self.state.lock().unwrap();
        state.quip_archive_calls.push((channel_id, thread_ts, true));
        if let Some(err) = state.quip_archive_error.clone() {
            return Err(ApiError::Slack(err));
        }
        Ok(())
    }

    async fn quip_thread_unarchive(&self, channel_id: ChannelId, thread_ts: Ts) -> api::Result<()> {
        let mut state = self.state.lock().unwrap();
        state
            .quip_archive_calls
            .push((channel_id, thread_ts, false));
        if let Some(err) = state.quip_archive_error.clone() {
            return Err(ApiError::Slack(err));
        }
        Ok(())
    }

    async fn quip_thread_archive_all(&self, channel_id: ChannelId) -> api::Result<()> {
        let mut state = self.state.lock().unwrap();
        state.quip_archive_all_calls.push(channel_id);
        if let Some(err) = state.quip_archive_error.clone() {
            return Err(ApiError::Slack(err));
        }
        Ok(())
    }

    async fn fetch_list(&self, _file_id: String) -> api::Result<api::SlackListData> {
        let state = self.state.lock().unwrap();
        if state.auth_expired_collab {
            return Err(ApiError::AuthExpired("token_revoked".into()));
        }
        Ok(state.list_data.clone())
    }

    async fn fetch_list_with_meta(
        &self,
        file_id: String,
    ) -> api::Result<(api::SlackListData, api::ListMeta)> {
        let state = self.state.lock().unwrap();
        if state.auth_expired_collab {
            return Err(ApiError::AuthExpired("token_revoked".into()));
        }
        let meta = state.list_meta.clone().unwrap_or_else(|| api::ListMeta {
            file_id: file_id.clone(),
            title: state.list_data.title.clone(),
            editable: true,
            comment_channel_id: api::list_comment_channel_id(&file_id),
            ..Default::default()
        });
        Ok((state.list_data.clone(), meta))
    }

    async fn lists_access_set(
        &self,
        list_id: String,
        access_level: api::ListAccessLevel,
        channel_ids: Vec<ChannelId>,
        user_ids: Vec<UserId>,
    ) -> api::Result<()> {
        let mut state = self.state.lock().unwrap();
        state
            .list_access_set_calls
            .push((list_id, access_level, channel_ids, user_ids));
        if let Some(err) = state.list_access_error.clone() {
            return Err(ApiError::Slack(err));
        }
        Ok(())
    }

    async fn lists_access_delete(
        &self,
        list_id: String,
        channel_ids: Vec<ChannelId>,
        user_ids: Vec<UserId>,
    ) -> api::Result<api::ListAccessDeleteResult> {
        let mut state = self.state.lock().unwrap();
        state
            .list_access_delete_calls
            .push((list_id, channel_ids, user_ids));
        if let Some(err) = state.list_access_error.clone() {
            return Err(ApiError::Slack(err));
        }
        Ok(state.list_access_delete_result.clone())
    }

    async fn lists_records_create(
        &self,
        list_id: String,
        _initial_fields: Vec<api::ListCellInput>,
    ) -> api::Result<api::SlackListRow> {
        self.state
            .lock()
            .unwrap()
            .list_create_item_calls
            .push(list_id);
        Ok(api::SlackListRow::default())
    }

    async fn lists_get_threads_for_record(
        &self,
        _list_id: String,
        _record_id: String,
    ) -> api::Result<Vec<Message>> {
        let state = self.state.lock().unwrap();
        if state.auth_expired_collab {
            return Err(ApiError::AuthExpired("token_revoked".into()));
        }
        Ok(state.list_record_threads.clone())
    }

    async fn load_app_home(&self, _channel: ChannelId) -> api::Result<api::AppHomeResponse> {
        if self.state.lock().unwrap().auth_expired_collab {
            return Err(ApiError::AuthExpired("token_revoked".into()));
        }
        Ok(api::AppHomeResponse::default())
    }
}

impl crate::backend::HuddleBackend for FakeBackend {
    async fn huddle_backgrounds(&self) -> api::Result<Vec<api::HuddleBackground>> {
        Ok(vec![api::HuddleBackground {
            id: "GRADIENT_03".into(),
            name: "Midnight".into(),
            ..Default::default()
        }])
    }
    async fn rooms_join(&self, channel: ChannelId) -> api::Result<api::RoomJoinResponse> {
        let (gate, response) = {
            let mut state = self.state.lock().unwrap();
            state.rooms_join_calls.push(channel);
            (
                state.rooms_join_gate.clone(),
                state.rooms_join_response.clone(),
            )
        };
        if let Some(gate) = gate {
            gate.notified().await;
        }
        response.ok_or_else(|| ApiError::UnsupportedHuddleBackend("huddles unavailable".to_owned()))
    }

    async fn rooms_notify_member(&self, channel: ChannelId, user: UserId) -> api::Result<()> {
        self.state
            .lock()
            .unwrap()
            .rooms_notify_calls
            .push((channel, user));
        Ok(())
    }

    async fn rooms_get_link(&self, workspace: TeamId, channel: ChannelId) -> api::Result<String> {
        if let Some(url) = self.state.lock().unwrap().rooms_get_link_override.clone() {
            return Ok(url);
        }
        Ok(crate::types::net::huddle_fallback_url(
            workspace.as_str(),
            channel.as_str(),
        ))
    }

    async fn rooms_rename(&self, room_id: String, name: String) -> api::Result<()> {
        self.state
            .lock()
            .unwrap()
            .rooms_rename_calls
            .push((room_id, name));
        Ok(())
    }

    async fn rooms_start_transcription(&self, call_id: String) -> api::Result<()> {
        self.state
            .lock()
            .unwrap()
            .transcription_calls
            .push((call_id, true));
        Ok(())
    }

    async fn rooms_stop_transcription(&self, call_id: String) -> api::Result<()> {
        self.state
            .lock()
            .unwrap()
            .transcription_calls
            .push((call_id, false));
        Ok(())
    }

    async fn rooms_invite_response(
        &self,
        channel: ChannelId,
        room_id: String,
        response: String,
    ) -> api::Result<()> {
        self.state
            .lock()
            .unwrap()
            .rooms_invite_responses
            .push((channel, room_id, response));
        Ok(())
    }

    async fn huddles_update_background(
        &self,
        huddle_id: String,
        background_id: String,
    ) -> api::Result<()> {
        self.state
            .lock()
            .unwrap()
            .huddles_bg_calls
            .push((huddle_id, background_id));
        Ok(())
    }
}

/// The error a fake draft write fails with: an expired session for `invalid_auth`, else a
/// Slack error.
fn draft_write_failure(code: &str) -> ApiError {
    if code == "invalid_auth" {
        ApiError::AuthExpired(code.into())
    } else {
        ApiError::Slack(code.into())
    }
}

pub(crate) fn fake_core_parts() -> (SharedStore, Emitter, UnboundedReceiver<Event>) {
    let (tx, rx) = mpsc::unbounded();
    (
        Arc::new(Mutex::new(Store::open_in_memory().unwrap())),
        Emitter(tx),
        rx,
    )
}

fn c1() -> ChannelId {
    ChannelId::from("C1")
}

async fn next(rx: &mut UnboundedReceiver<Event>) -> Event {
    tokio::time::timeout(Duration::from_secs(5), rx.next())
        .await
        .expect("event within 5s")
        .expect("event stream open")
}

#[tokio::test]
async fn tab_loads_fetch_their_data_and_emit_it() {
    let fake = FakeBackend::default();
    fake.set_pins(vec![PinnedItem {
        kind: Some("message".to_owned()),
        message: Some(Message {
            ts: Ts::from("9.0"),
            text: "pinned".into(),
            ..Default::default()
        }),
        ..Default::default()
    }]);
    fake.set_bookmarks(vec![ChannelBookmark {
        id: "Bk1".to_owned(),
        title: "Runbook".to_owned(),
        link: Some("https://acme.test/runbook".to_owned()),
        kind: Some("link".to_owned()),
        ..Default::default()
    }]);
    fake.set_files(vec![File {
        id: FileId::from("F1"),
        name: Some("spec.pdf".to_owned()),
        ..Default::default()
    }]);
    let (store, events, mut rx) = fake_core_parts();
    let mut core = Core::new(
        fake,
        Arc::clone(&store),
        TeamId::from("T1"),
        events,
        test_media_tx(),
    )
    .await;

    core.handle(Command::Messaging(MessagingCommand::LoadPins(c1())))
        .await;
    let Event::PinsLoaded { channel, pins } = next(&mut rx).await else {
        panic!("expected pins");
    };
    assert_eq!(channel, c1());
    let pins = pins.expect("pins load");
    assert_eq!(
        pins[0].message.as_ref().map(|m| m.text.as_str()),
        Some("pinned")
    );

    core.handle(Command::Messaging(MessagingCommand::LoadBookmarks(c1())))
        .await;
    let Event::BookmarksLoaded { channel, bookmarks } = next(&mut rx).await else {
        panic!("expected bookmarks");
    };
    let bookmarks = bookmarks.expect("bookmarks load");
    assert_eq!((channel, bookmarks.len()), (c1(), 1));
    assert_eq!(bookmarks[0].title, "Runbook");

    core.handle(Command::Collab(CollabCommand::LoadFiles(
        FilesFilter::channel(c1()),
    )))
    .await;
    let Event::FilesLoaded { filter, files } = next(&mut rx).await else {
        panic!("expected files");
    };
    let files = files.expect("files load");
    assert_eq!(filter, FilesFilter::channel(c1()));
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].id.as_str(), "F1");

    // A workspace-wide load (the Files view) keeps its filter on the answer too.
    core.handle(Command::Collab(CollabCommand::LoadFiles(
        FilesFilter::workspace(),
    )))
    .await;
    let Event::FilesLoaded { filter, files } = next(&mut rx).await else {
        panic!("expected workspace files");
    };
    assert_eq!(filter, FilesFilter::workspace());
    assert_eq!(files.expect("files load").len(), 1);
}

#[tokio::test]
async fn failed_tab_load_answers_the_tab_with_the_error_and_reports_it() {
    let fake = FakeBackend::default();
    fake.fail_tab_loads();
    let (store, events, mut rx) = fake_core_parts();
    let mut core = Core::new(
        fake,
        Arc::clone(&store),
        TeamId::from("T1"),
        events,
        test_media_tx(),
    )
    .await;

    core.handle(Command::Collab(CollabCommand::LoadFiles(
        FilesFilter::channel(c1()),
    )))
    .await;

    let Event::FilesLoaded { filter, files } = next(&mut rx).await else {
        panic!("a failed load still answers its tab");
    };
    assert_eq!(filter, FilesFilter::channel(c1()));
    assert!(
        files.is_err_and(|error| error.contains("channel_not_found")),
        "the tab gets Slack's error instead of loading forever"
    );
    assert!(
        matches!(next(&mut rx).await, Event::Error(error) if error.starts_with("files.list")),
        "the failure is reported as usual"
    );
}

#[tokio::test]
async fn add_bookmark_adds_then_refetches_the_list() {
    let fake = FakeBackend::default();
    let (store, events, mut rx) = fake_core_parts();
    let mut core = Core::new(
        fake.clone(),
        Arc::clone(&store),
        TeamId::from("T1"),
        events,
        test_media_tx(),
    )
    .await;

    core.handle(Command::Messaging(MessagingCommand::AddBookmark {
        channel: c1(),
        title: "Roadmap".into(),
        url: "https://acme.test/roadmap".into(),
    }))
    .await;

    let Event::BookmarksLoaded { channel, bookmarks } = next(&mut rx).await else {
        panic!("expected the refreshed list");
    };
    assert_eq!(channel, c1());
    let bookmarks = bookmarks.expect("the refreshed list");
    assert_eq!(
        bookmarks.last().map(|b| b.title.as_str()),
        Some("Roadmap"),
        "the refreshed list carries the added bookmark"
    );
    assert_eq!(
        fake.bookmark_adds(),
        vec![(
            c1(),
            "Roadmap".to_owned(),
            "https://acme.test/roadmap".to_owned()
        )]
    );
}

#[tokio::test]
async fn set_pinned_calls_the_pin_method_then_refetches_the_list() {
    let fake = FakeBackend::default();
    let (store, events, mut rx) = fake_core_parts();
    let mut core = Core::new(
        fake.clone(),
        Arc::clone(&store),
        TeamId::from("T1"),
        events,
        test_media_tx(),
    )
    .await;
    let ts = Ts::from("1508197641.000151");

    core.handle(Command::Messaging(MessagingCommand::SetPinned {
        channel: c1(),
        ts: ts.clone(),
        pinned: true,
    }))
    .await;

    let Event::PinsLoaded { channel, pins } = next(&mut rx).await else {
        panic!("expected the refreshed list");
    };
    assert_eq!(channel, c1());
    assert!(pins.is_ok(), "the refreshed list lands");
    assert_eq!(fake.pin_calls(), vec![(c1(), ts, true)]);
}

/// Do-not-disturb writes reach Slack in the order they were sent, each answered in that order
/// (a failed one with no status), and a read sent after them reports what they left: a slow
/// `dnd.setSnooze` followed by a `dnd.endSnooze` must not have the end land first and be undone
/// by the set.
#[tokio::test(start_paused = true)]
async fn dnd_writes_reach_slack_in_the_order_sent() {
    let fake = FakeBackend::default();
    {
        let mut state = fake.state.lock().unwrap();
        state.snooze_delay = Some(Duration::from_secs(1));
        state.end_snooze_fails = true;
    }
    let (store, events, mut rx) = fake_core_parts();
    let mut core = Core::new(
        fake.clone(),
        store,
        TeamId::from("T1"),
        events,
        test_media_tx(),
    )
    .await;

    core.handle(Command::Workspace(WorkspaceCommand::SetDndSnooze {
        minutes: 30,
    }))
    .await;
    core.handle(Command::Workspace(WorkspaceCommand::EndDndSnooze))
        .await;
    core.handle(Command::Workspace(WorkspaceCommand::ReadDnd))
        .await;
    let mut reports = Vec::new();
    while reports.len() < 3 {
        match next(&mut rx).await {
            Event::SelfDndAnswered(Ok(status)) => {
                reports.push(format!("answer {}", status.snooze_enabled));
            }
            Event::SelfDndAnswered(Err(error)) => reports.push(format!("refused {error}")),
            Event::SelfDndRead(_) => reports.push("read".to_owned()),
            Event::Error(error) => reports.push(format!("toast {error}")),
            _ => {}
        }
    }
    assert_eq!(
        reports,
        ["answer true", "refused snooze_not_active", "read"],
        "Slack's answers and the read, in order"
    );
    assert_eq!(
        fake.state.lock().unwrap().snooze_calls,
        [Some(30), None],
        "what Slack applied, in order"
    );
}

#[tokio::test]
async fn dnd_snooze_and_scheduled_messages_commands_emit_updates() {
    let fake = FakeBackend::default();
    let (store, events, mut rx) = fake_core_parts();
    let mut core = Core::new(
        fake.clone(),
        store,
        TeamId::from("T1"),
        events,
        test_media_tx(),
    )
    .await;

    core.handle(Command::Workspace(WorkspaceCommand::SetDndSnooze {
        minutes: 30,
    }))
    .await;
    let Event::SelfDndAnswered(Ok(status)) = next(&mut rx).await else {
        panic!("expected SelfDndAnswered");
    };
    assert!(status.snooze_enabled);

    core.handle(Command::Workspace(WorkspaceCommand::EndDndSnooze))
        .await;
    let Event::SelfDndAnswered(Ok(status)) = next(&mut rx).await else {
        panic!("expected SelfDndAnswered");
    };
    assert!(!status.snooze_enabled);

    core.handle(Command::Messaging(MessagingCommand::ScheduleMessage {
        channel: c1(),
        post_at: 1_760_010_000,
        content: MessageContent::plain("later"),
        thread_ts: None,
    }))
    .await;
    let Event::MessageScheduled {
        channel,
        scheduled_message_id,
        post_at,
    } = next(&mut rx).await
    else {
        panic!("expected MessageScheduled");
    };
    assert_eq!(channel, c1());
    assert_eq!(post_at, 1_760_010_000);
    let Event::ScheduledMessagesLoaded(Ok(list)) = next(&mut rx).await else {
        panic!("expected ScheduledMessagesLoaded");
    };
    assert_eq!(list.len(), 1);

    core.handle(Command::Messaging(
        MessagingCommand::DeleteScheduledMessage {
            channel: c1(),
            scheduled_message_id,
        },
    ))
    .await;
    let Event::ScheduledMessagesLoaded(Ok(list)) = next(&mut rx).await else {
        panic!("expected refreshed empty ScheduledMessagesLoaded");
    };
    assert!(list.is_empty());
}

#[tokio::test]
async fn create_channel_canvas_refreshes_the_conversation_and_announces_the_id() {
    let fake = FakeBackend::default();
    // The post-create `conversations.info` refresh carries the new canvas.
    fake.set_info(Conversation {
        properties: Some(ConversationProperties {
            canvas: Some(ChannelCanvas {
                file_id: Some(FileId::from("F07NEW")),
                ..Default::default()
            }),
            ..Default::default()
        }),
        ..Default::default()
    });
    let (store, events, mut rx) = fake_core_parts();
    let mut core = Core::new(
        fake.clone(),
        Arc::clone(&store),
        TeamId::from("T1"),
        events,
        test_media_tx(),
    )
    .await;
    let ws = TeamId::from("T1");
    store
        .lock()
        .unwrap()
        .upsert_conversation(
            &ws,
            &Conversation {
                id: c1(),
                name: Some("general".into()),
                ..Default::default()
            },
        )
        .unwrap();

    core.handle(Command::Collab(CollabCommand::CreateChannelCanvas(c1())))
        .await;

    assert_eq!(next(&mut rx).await, Event::Conversations(vec![c1()]));
    assert_eq!(
        next(&mut rx).await,
        Event::ChannelCanvasCreated {
            channel: c1(),
            canvas_id: "F07NEW".to_owned(),
        }
    );
    assert_eq!(fake.canvas_creations(), vec![c1()]);
    let stored = store.lock().unwrap().conversation(&ws, &c1()).unwrap();
    let stored = stored.expect("the conversation stays stored");
    assert_eq!(
        stored
            .properties
            .and_then(|p| p.canvas)
            .and_then(|c| c.file_id),
        Some(FileId::from("F07NEW")),
        "the canvas id lands in the stored properties"
    );
    assert_eq!(
        stored.name.as_deref(),
        Some("general"),
        "merge keeps other fields"
    );
}

#[tokio::test]
async fn hydrate_fills_conversations() {
    let (store, events, mut rx) = fake_core_parts();
    let core = Core::new(
        FakeBackend::default(),
        Arc::clone(&store),
        TeamId::from("T1"),
        events,
        test_media_tx(),
    )
    .await;
    core.hydrate().await;
    assert_eq!(next(&mut rx).await, Event::Conversations(vec![c1()]));
    assert_eq!(
        next(&mut rx).await,
        Event::UsersChanged(vec![UserId::from("U1")])
    );
    assert!(matches!(next(&mut rx).await, Event::Counts(_)));
    assert_eq!(next(&mut rx).await, Event::SidebarChanged);
    let store = store.lock().unwrap();
    let ws = TeamId::from("T1");
    assert_eq!(store.users(&ws).unwrap().len(), 1);
    assert_eq!(store.team(&ws).unwrap().unwrap().name, "Acme");
    let sections = store.sections(&ws).unwrap();
    let ids: Vec<_> = sections.iter().map(|s| s.id.as_str()).collect();
    assert_eq!(ids, ["L2", "L1"], "sections come back in display order");
    assert_eq!(
        store.prefs(&ws).unwrap(),
        Some(serde_json::json!({"display_real_names": true}))
    );
    assert_eq!(
        store.custom_emoji(&ws).unwrap(),
        vec![(
            "party".to_owned(),
            "https://emoji.example/party.png".to_owned()
        )]
    );
}

#[tokio::test]
async fn commands_update_the_store_and_report_back() {
    let (store, events, mut rx) = fake_core_parts();
    let mut core = Core::new(
        FakeBackend::default(),
        Arc::clone(&store),
        TeamId::from("T1"),
        events,
        test_media_tx(),
    )
    .await;

    core.handle(Command::Messaging(MessagingCommand::SendMessage {
        channel: c1(),
        content: MessageContent::plain("hi there"),
        thread_ts: None,
        broadcast: false,
    }))
    .await;
    assert_eq!(next(&mut rx).await, Event::StoreChanged { channel: c1() });
    let history = store
        .lock()
        .unwrap()
        .channel_history(&TeamId::from("T1"), &c1(), None, 10)
        .unwrap();
    assert_eq!(history[0].message.text, "hi there");

    core.handle(Command::Messaging(MessagingCommand::MarkRead {
        channel: c1(),
        ts: Ts::from("1.0"),
    }))
    .await;
    assert_eq!(
        next(&mut rx).await,
        Event::AuthExpired("invalid_auth".into())
    );
}

#[tokio::test]
async fn open_thread_fetches_the_full_thread_into_the_store() {
    let fake = FakeBackend::default();
    fake.push_history(1..=5);
    fake.push_thread("5.0", 1..=3);
    let (store, events, mut rx) = fake_core_parts();
    let mut core = Core::new(
        fake.clone(),
        Arc::clone(&store),
        TeamId::from("T1"),
        events,
        test_media_tx(),
    )
    .await;

    core.handle(Command::Messaging(MessagingCommand::OpenThread {
        channel: c1(),
        thread_ts: Ts::from("5.0"),
    }))
    .await;
    // Root + 3 replies at PAGE messages per page: two committed, announced pages.
    assert_eq!(next(&mut rx).await, Event::StoreChanged { channel: c1() });
    assert_eq!(next(&mut rx).await, Event::StoreChanged { channel: c1() });

    let thread = store
        .lock()
        .unwrap()
        .thread_replies(&TeamId::from("T1"), &c1(), &Ts::from("5.0"))
        .unwrap();
    let ts: Vec<_> = thread.iter().map(|m| m.message.ts.0.clone()).collect();
    assert_eq!(ts, ["5.0", "5.0.1", "5.0.2", "5.0.3"]);
    assert_eq!(
        fake.reply_calls(),
        vec![(Ts::from("5.0"), None), (Ts::from("5.0"), Some("2".into())),]
    );
}

#[tokio::test]
async fn following_a_thread_tells_slack_then_rereads_the_thread() {
    let fake = FakeBackend::default();
    fake.push_thread("5.0", 1..=1);
    let (store, events, mut rx) = fake_core_parts();
    let mut core = Core::new(
        fake.clone(),
        Arc::clone(&store),
        TeamId::from("T1"),
        events,
        test_media_tx(),
    )
    .await;

    core.handle(Command::Messaging(MessagingCommand::SetThreadSubscribed {
        channel: c1(),
        thread_ts: Ts::from("5.0"),
        last_read: Ts::from("5.0.1"),
        subscribed: true,
    }))
    .await;
    // The re-read commits the thread, which is what refreshes the root's follow flag.
    assert_eq!(next(&mut rx).await, Event::StoreChanged { channel: c1() });
    assert_eq!(
        fake.state.lock().unwrap().subscription_calls,
        vec![(Ts::from("5.0"), Ts::from("5.0.1"), true)]
    );
    assert_eq!(fake.reply_calls(), vec![(Ts::from("5.0"), None)]);
}

#[tokio::test]
async fn mark_thread_read_posts_thread_cursor() {
    let fake = FakeBackend::default();
    let (store, events, mut rx) = fake_core_parts();
    let mut core = Core::new(
        fake.clone(),
        Arc::clone(&store),
        TeamId::from("T1"),
        events,
        test_media_tx(),
    )
    .await;

    core.handle(Command::Messaging(MessagingCommand::MarkThreadRead {
        channel: c1(),
        thread_ts: Ts::from("5.0"),
        ts: Ts::from("5.0.3"),
    }))
    .await;
    // Flush the spawned task by following with a synchronous-event command.
    core.handle(Command::Channel(ChannelCommand::FetchChannelManagers {
        channel: c1(),
    }))
    .await;
    let _ = next(&mut rx).await;

    assert_eq!(
        fake.state.lock().unwrap().thread_mark_calls,
        vec![(c1(), Ts::from("5.0"), Ts::from("5.0.3"))]
    );
}

#[tokio::test]
async fn fetching_channel_managers_announces_them() {
    let fake = FakeBackend::default();
    fake.state.lock().unwrap().managers = vec![UserId::from("U9")];
    let (store, events, mut rx) = fake_core_parts();
    let mut core = Core::new(
        fake,
        Arc::clone(&store),
        TeamId::from("T1"),
        events,
        test_media_tx(),
    )
    .await;

    core.handle(Command::Channel(ChannelCommand::FetchChannelManagers {
        channel: c1(),
    }))
    .await;
    assert_eq!(
        next(&mut rx).await,
        Event::ChannelManagers {
            channel: c1(),
            users: vec![UserId::from("U9")],
        }
    );
}

#[tokio::test]
async fn open_thread_reports_api_failures() {
    let fake = FakeBackend::default();
    fake.fail_replies();
    let (store, events, mut rx) = fake_core_parts();
    let mut core = Core::new(
        fake,
        Arc::clone(&store),
        TeamId::from("T1"),
        events,
        test_media_tx(),
    )
    .await;

    core.handle(Command::Messaging(MessagingCommand::OpenThread {
        channel: c1(),
        thread_ts: Ts::from("5.0"),
    }))
    .await;
    assert_eq!(
        next(&mut rx).await,
        Event::AuthExpired("invalid_auth".into())
    );
}

#[tokio::test]
async fn loop_applies_socket_events_in_order_and_stops_on_shutdown() {
    let (store, events, mut rx) = fake_core_parts();
    store
        .lock()
        .unwrap()
        .upsert_conversation(
            &TeamId::from("T1"),
            &Conversation {
                id: c1(),
                name: Some("general".into()),
                is_channel: true,
                ..Default::default()
            },
        )
        .unwrap();
    let core = Core::new(
        FakeBackend::default(),
        Arc::clone(&store),
        TeamId::from("T1"),
        events,
        test_media_tx(),
    )
    .await;
    let (command_tx, command_rx) = mpsc::unbounded();
    let (rtm_tx, rtm_rx) = tokio::sync::mpsc::channel(8);
    let task = tokio::spawn(run(core, command_rx, Some(rtm_rx)));

    rtm_tx
        .send(RtmEvent::State(ConnectionState::Connecting))
        .await
        .unwrap();
    let message: SlackEvent = serde_json::from_str(
        r#"{"type":"message","channel":"C1","user":"U1","text":"live","ts":"5.0"}"#,
    )
    .unwrap();
    rtm_tx.send(RtmEvent::Event(message)).await.unwrap();
    let archived: SlackEvent =
        serde_json::from_str(r#"{"type":"channel_archive","channel":"C1"}"#).unwrap();
    rtm_tx.send(RtmEvent::Event(archived)).await.unwrap();
    drop(rtm_tx);

    assert_eq!(
        next(&mut rx).await,
        Event::Connection(ConnectionState::Connecting)
    );
    assert_eq!(next(&mut rx).await, Event::StoreChanged { channel: c1() });
    // The live post also goes out as itself, for notifications.
    assert!(matches!(
        next(&mut rx).await,
        Event::MessagePosted { channel, message } if channel == c1() && message.text == "live"
    ));
    assert_eq!(next(&mut rx).await, Event::Conversations(vec![c1()]));

    // The socket stream ended; commands are still served.
    command_tx
        .unbounded_send(Command::Channel(ChannelCommand::OpenConversation(c1())))
        .unwrap();
    // Opening also spawns the open-time `conversations.info` merge, so its
    // `ConversationInfo` event may interleave with the backfill's `StoreChanged`.
    loop {
        match next(&mut rx).await {
            Event::StoreChanged { channel: c } if c == c1() => break,
            Event::ConversationInfo { .. } | Event::StoreChanged { .. } => {}
            other => panic!("unexpected event after open: {other:?}"),
        }
    }
    command_tx.unbounded_send(Command::Shutdown).unwrap();
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn open_conversation_merges_member_count_without_clobbering_stored_fields() {
    let fake = FakeBackend::default();
    fake.set_info(Conversation {
        num_members: Some(42),
        ..Default::default()
    });
    // 42 members with no stored profiles: all of them humans, so the count survives the
    // human-only re-count.
    fake.set_members((1..=42).map(|i| UserId::from(format!("U{i}"))).collect());
    let (store, events, mut rx) = fake_core_parts();
    let mut core = Core::new(
        fake,
        Arc::clone(&store),
        TeamId::from("T1"),
        events,
        test_media_tx(),
    )
    .await;
    let ws = TeamId::from("T1");
    // Stored from `client.userBoot`: no member count, but richer unread and name state.
    store
        .lock()
        .unwrap()
        .upsert_conversation(
            &ws,
            &Conversation {
                id: c1(),
                name: Some("general".into()),
                is_channel: true,
                unread_count_display: Some(7),
                ..Default::default()
            },
        )
        .unwrap();

    core.handle(Command::Channel(ChannelCommand::OpenConversation(c1())))
        .await;

    loop {
        match next(&mut rx).await {
            Event::ConversationInfo {
                channel,
                num_members,
                ..
            } if channel == c1() => {
                assert_eq!(num_members, Some(42), "the event carries the count");
                break;
            }
            Event::StoreChanged { .. } => {}
            other => panic!("unexpected event after open: {other:?}"),
        }
    }
    let stored = store.lock().unwrap().conversation(&ws, &c1()).unwrap();
    let stored = stored.expect("the conversation stays stored");
    assert_eq!(stored.num_members, Some(42), "member count lands from info");
    assert_eq!(stored.unread_count_display, Some(7), "boot fields survive");
    assert_eq!(stored.name.as_deref(), Some("general"));
}

#[tokio::test]
async fn open_conversation_counts_humans_and_apps_for_the_header() {
    let fake = FakeBackend::default();
    // Slack's raw count (17) includes apps and deactivated people; the header must not.
    fake.set_info(Conversation {
        num_members: Some(17),
        ..Default::default()
    });
    fake.set_members(vec![
        UserId::from("U1"),
        UserId::from("UBOT"),
        UserId::from("UGONE"),
        UserId::from("USLACKBOT"),
        UserId::from("UEXT"),
    ]);
    let (store, events, mut rx) = fake_core_parts();
    let ws = TeamId::from("T1");
    {
        let store = &mut *store.lock().unwrap();
        for (id, is_bot, deleted) in [
            ("U1", false, false),
            ("UBOT", true, false),
            ("UGONE", true, true),
        ] {
            store
                .upsert_user(
                    &ws,
                    &User {
                        id: UserId::from(id),
                        is_bot,
                        deleted,
                        ..Default::default()
                    },
                )
                .unwrap();
        }
    }
    let mut core = Core::new(
        fake.clone(),
        Arc::clone(&store),
        ws.clone(),
        events,
        test_media_tx(),
    )
    .await;

    core.handle(Command::Channel(ChannelCommand::OpenConversation(c1())))
        .await;

    loop {
        match next(&mut rx).await {
            Event::ConversationInfo {
                channel,
                num_members,
                num_apps,
                members,
            } if channel == c1() => {
                assert_eq!(
                    num_members,
                    Some(2),
                    "U1 and the unknown UEXT are the humans"
                );
                assert_eq!(
                    num_apps,
                    Some(1),
                    "the live bot; UGONE is deactivated and USLACKBOT built-in"
                );
                assert_eq!(members.len(), 5, "the member id list rides along");
                break;
            }
            Event::StoreChanged { .. } => {}
            other => panic!("unexpected event after open: {other:?}"),
        }
    }
    assert_eq!(fake.member_calls(), vec![c1()]);
    let stored = store
        .lock()
        .unwrap()
        .conversation(&ws, &c1())
        .unwrap()
        .expect("the conversation stays stored");
    assert_eq!(
        stored.num_members,
        Some(2),
        "the human count lands in the stored conversation"
    );
}

#[tokio::test]
async fn open_conversation_falls_back_to_infos_count_when_members_fail() {
    let fake = FakeBackend::default();
    fake.set_info(Conversation {
        num_members: Some(17),
        ..Default::default()
    });
    fake.fail_members();
    let (store, events, mut rx) = fake_core_parts();
    let mut core = Core::new(
        fake.clone(),
        Arc::clone(&store),
        TeamId::from("T1"),
        events,
        test_media_tx(),
    )
    .await;

    core.handle(Command::Channel(ChannelCommand::OpenConversation(c1())))
        .await;

    loop {
        match next(&mut rx).await {
            Event::ConversationInfo {
                channel,
                num_members,
                num_apps,
                members,
            } if channel == c1() => {
                assert_eq!(num_members, Some(17), "the raw count stands in");
                assert_eq!(num_apps, None, "no member list, no app count");
                assert!(members.is_empty(), "no member list, no ids either");
                break;
            }
            Event::StoreChanged { .. } => {}
            other => panic!("unexpected event after open: {other:?}"),
        }
    }
    assert_eq!(fake.member_calls(), vec![c1()]);
}

#[tokio::test]
async fn open_conversation_of_connect_channel_resolves_the_connected_teams() {
    let fake = FakeBackend::default();
    fake.set_info(Conversation {
        is_ext_shared: true,
        num_members: Some(5),
        ..Default::default()
    });
    let members = vec![
        UserId::from("U1"),
        UserId::from("UEXT1"),
        UserId::from("UEXT2"),
    ];
    fake.set_members(members.clone());
    fake.set_team(Team {
        id: TeamId::from("T0EXT"),
        name: "Klarna".into(),
        domain: "klarna".into(),
        ..Default::default()
    });
    let (store, events, mut rx) = fake_core_parts();
    let ws = TeamId::from("T1");
    {
        let store = &mut *store.lock().unwrap();
        store
            .upsert_conversation(
                &ws,
                &Conversation {
                    id: c1(),
                    is_channel: true,
                    ..Default::default()
                },
            )
            .unwrap();
        for (id, team) in [("U1", "T1"), ("UEXT1", "T0EXT"), ("UEXT2", "T0EXT")] {
            store
                .upsert_user(
                    &ws,
                    &User {
                        id: UserId::from(id),
                        team_id: Some(TeamId::from(team)),
                        ..Default::default()
                    },
                )
                .unwrap();
        }
    }
    let mut core = Core::new(
        fake.clone(),
        Arc::clone(&store),
        ws.clone(),
        events,
        test_media_tx(),
    )
    .await;

    core.handle(Command::Channel(ChannelCommand::OpenConversation(c1())))
        .await;

    let mut announced = Vec::new();
    loop {
        match next(&mut rx).await {
            Event::SidebarChanged => break,
            Event::ConversationInfo { members, .. } => announced = members,
            Event::StoreChanged { .. } | Event::Conversations(_) => {}
            other => panic!("unexpected event after open: {other:?}"),
        }
    }
    assert_eq!(announced, members, "the member ids ride the announcement");
    assert_eq!(fake.team_info_calls(), vec![TeamId::from("T0EXT")]);
    let teams = store.lock().unwrap().teams(&ws).unwrap();
    assert_eq!(
        teams
            .iter()
            .map(|team| team.name.as_str())
            .collect::<Vec<_>>(),
        ["Klarna"],
        "the connected org's record lands beside the workspace's own"
    );
}

#[tokio::test]
async fn set_topic_and_purpose_merge_into_the_stored_conversation() {
    let fake = FakeBackend::default();
    let (store, events, mut rx) = fake_core_parts();
    let ws = TeamId::from("T1");
    store
        .lock()
        .unwrap()
        .upsert_conversation(
            &ws,
            &Conversation {
                id: c1(),
                name: Some("general".into()),
                is_channel: true,
                ..Default::default()
            },
        )
        .unwrap();
    let mut core = Core::new(
        fake.clone(),
        Arc::clone(&store),
        ws.clone(),
        events,
        test_media_tx(),
    )
    .await;

    core.handle(Command::Channel(ChannelCommand::SetChannelTopic {
        channel: c1(),
        topic: "Ship it".into(),
    }))
    .await;
    assert_eq!(next(&mut rx).await, Event::Conversations(vec![c1()]));
    core.handle(Command::Channel(ChannelCommand::SetChannelPurpose {
        channel: c1(),
        purpose: "Deploys at 14:00".into(),
    }))
    .await;
    assert_eq!(next(&mut rx).await, Event::Conversations(vec![c1()]));
    let stored = store
        .lock()
        .unwrap()
        .conversation(&ws, &c1())
        .unwrap()
        .expect("the conversation stays stored");
    assert_eq!(
        stored.topic.as_ref().map(|t| t.value.as_str()),
        Some("Ship it")
    );
    assert_eq!(
        stored.purpose.as_ref().map(|p| p.value.as_str()),
        Some("Deploys at 14:00")
    );
    assert_eq!(fake.topic_calls(), vec![(c1(), "Ship it".to_owned())]);
    assert_eq!(
        fake.purpose_calls(),
        vec![(c1(), "Deploys at 14:00".to_owned())]
    );
}

#[tokio::test]
async fn hydrate_backfills_previews_only_for_dms_without_stored_messages() {
    let fake = FakeBackend::with_history(1..=3);
    let (store, events, mut rx) = fake_core_parts();
    let ws = TeamId::from("T1");
    let (dm1, dm2) = (ChannelId::from("D1"), ChannelId::from("D2"));
    {
        let store = &mut *store.lock().unwrap();
        for id in [&dm1, &dm2] {
            store
                .upsert_conversation(
                    &ws,
                    &Conversation {
                        id: id.clone(),
                        is_im: true,
                        is_open: true,
                        ..Default::default()
                    },
                )
                .unwrap();
        }
        store
            .upsert_message(
                &ws,
                &dm1,
                &Message {
                    ts: Ts::from("1700000000.000100"),
                    text: "already stored".into(),
                    ..Default::default()
                },
            )
            .unwrap();
    }
    let mut core = Core::new(
        fake.clone(),
        Arc::clone(&store),
        ws.clone(),
        events,
        test_media_tx(),
    )
    .await;
    core.hydrate().await;

    // The preview lands for the message-less DM through the message-store write path.
    loop {
        match next(&mut rx).await {
            Event::StoreChanged { channel } if channel == dm2 => break,
            Event::Conversations(_)
            | Event::UsersChanged(_)
            | Event::Counts(_)
            | Event::SidebarChanged
            | Event::ActivityView { .. }
            | Event::SavedLoaded(_)
            | Event::AppCommands(_) => {}
            other => panic!("unexpected hydrate event: {other:?}"),
        }
    }
    assert_eq!(
        fake.latest_calls(),
        vec![dm2.clone()],
        "only the DM with nothing stored is asked; dm1 and the C1 channel are skipped"
    );
    let latest = store
        .lock()
        .unwrap()
        .latest_messages(&ws, &[dm1.clone(), dm2.clone()])
        .unwrap();
    assert_eq!(
        latest[&dm2].message.text, "m3",
        "the newest message previews"
    );
    assert_eq!(latest[&dm1].message.text, "already stored");
    assert!(
        fake.calls().is_empty(),
        "the preview never walks full history pages"
    );
    assert!(
        !core.backfills.contains_key(&dm2),
        "no backfill was started"
    );

    // Opening the DM still walks the full history from the newest page: one stored
    // preview message neither satisfies nor completes it.
    core.handle(Command::Channel(ChannelCommand::OpenConversation(
        dm2.clone(),
    )))
    .await;
    // Two pages at two per page: the walk is over once all three messages landed.
    loop {
        match next(&mut rx).await {
            Event::StoreChanged { channel } if channel == dm2 => {
                let stored = store
                    .lock()
                    .unwrap()
                    .channel_history(&ws, &dm2, None, 10)
                    .unwrap()
                    .len();
                if stored == 3 {
                    break;
                }
            }
            Event::StoreChanged { .. }
            | Event::ConversationInfo { .. }
            | Event::Conversations(_) => {}
            other => panic!("unexpected event after open: {other:?}"),
        }
    }
    let calls = fake.calls();
    assert_eq!(
        calls.first(),
        Some(&(None, None)),
        "the walk starts at the newest page"
    );
    assert_eq!(
        calls.len(),
        2,
        "1..=3 at 2 per page: a full walk, not a limit-1 fetch"
    );
    let history = store
        .lock()
        .unwrap()
        .channel_history(&ws, &dm2, None, 10)
        .unwrap();
    assert_eq!(history.len(), 3, "the whole history is stored");
}

#[tokio::test]
async fn hydrate_lists_dms_and_previews_only_open_conversations() {
    let fake = FakeBackend::default();
    fake.push_history(1..=2);
    // A group DM too new for `client.userBoot`'s capped channel list, plus a closed DM.
    fake.set_dms(vec![
        Conversation {
            id: ChannelId::from("M1"),
            name: Some("mpdm-fredrik--linus--jakob-1".into()),
            is_mpim: true,
            is_open: true,
            ..Default::default()
        },
        Conversation {
            id: ChannelId::from("D3"),
            is_im: true,
            is_open: false,
            user: Some(UserId::from("U9")),
            ..Default::default()
        },
    ]);
    let (store, events, mut rx) = fake_core_parts();
    let ws = TeamId::from("T1");
    // A closed group DM that is stored: listed by neither Slack nor this preview fetch.
    store
        .lock()
        .unwrap()
        .upsert_conversation(
            &ws,
            &Conversation {
                id: ChannelId::from("M2"),
                is_mpim: true,
                ..Default::default()
            },
        )
        .unwrap();
    let core = Core::new(
        fake.clone(),
        Arc::clone(&store),
        ws.clone(),
        events,
        test_media_tx(),
    )
    .await;
    core.hydrate().await;

    loop {
        match next(&mut rx).await {
            Event::StoreChanged { channel } if channel == ChannelId::from("M1") => break,
            Event::Conversations(_)
            | Event::UsersChanged(_)
            | Event::Counts(_)
            | Event::SidebarChanged
            | Event::ActivityView { .. }
            | Event::SavedLoaded(_)
            | Event::AppCommands(_) => {}
            other => panic!("unexpected hydrate event: {other:?}"),
        }
    }
    assert_eq!(fake.dm_calls(), 1);
    assert_eq!(
        fake.latest_calls(),
        vec![ChannelId::from("M1")],
        "only the open group DM is asked; the closed DM and the closed stored one are skipped"
    );
    let asked = [
        ChannelId::from("M1"),
        ChannelId::from("D3"),
        ChannelId::from("M2"),
    ];
    let latest = store.lock().unwrap().latest_messages(&ws, &asked).unwrap();
    assert!(latest.contains_key(&asked[0]), "the new group DM previews");
    assert!(!latest.contains_key(&asked[1]) && !latest.contains_key(&asked[2]));
    let m1 = store
        .lock()
        .unwrap()
        .conversation(&ws, &asked[0])
        .unwrap()
        .expect("the group DM userBoot never delivered lands in the store");
    assert_eq!(m1.name.as_deref(), Some("mpdm-fredrik--linus--jakob-1"));
    assert!(m1.is_open);
    assert!(
        store
            .lock()
            .unwrap()
            .conversation(&ws, &asked[1])
            .unwrap()
            .is_some(),
        "closed DMs are still stored for naming"
    );
}

#[tokio::test]
async fn hydrate_records_channel_memberships_from_users_conversations() {
    let fake = FakeBackend::default();
    // userBoot delivers C1 (its channel objects omit `is_member`); the externally hosted
    // Slack Connect channel and a previously-left one only exist in the store.
    fake.set_memberships(vec![c1(), ChannelId::from("CEXT")]);
    let (store, events, mut rx) = fake_core_parts();
    let ws = TeamId::from("T1");
    {
        let store = &mut *store.lock().unwrap();
        store
            .upsert_conversation(
                &ws,
                &Conversation {
                    id: ChannelId::from("CEXT"),
                    name: Some("partner_support_klarna".into()),
                    is_channel: true,
                    is_ext_shared: true,
                    ..Default::default()
                },
            )
            .unwrap();
        store
            .upsert_conversation(
                &ws,
                &Conversation {
                    id: ChannelId::from("CLEFT"),
                    name: Some("avarda-checkout".into()),
                    is_channel: true,
                    is_member: true,
                    is_ext_shared: true,
                    ..Default::default()
                },
            )
            .unwrap();
        store
            .upsert_conversation(
                &ws,
                &Conversation {
                    id: ChannelId::from("M1"),
                    is_mpim: true,
                    is_member: true,
                    ..Default::default()
                },
            )
            .unwrap();
    }
    let core = Core::new(
        fake.clone(),
        Arc::clone(&store),
        ws.clone(),
        events,
        test_media_tx(),
    )
    .await;
    core.hydrate().await;

    async fn run_to_sidebar(rx: &mut UnboundedReceiver<Event>) -> Vec<ChannelId> {
        let mut conversations = Vec::new();
        loop {
            match next(rx).await {
                Event::SidebarChanged => break conversations,
                Event::Conversations(ids) => conversations.extend(ids),
                Event::UsersChanged(_)
                | Event::Counts(_)
                | Event::ActivityView { .. }
                | Event::SavedLoaded(_)
                | Event::AppCommands(_) => {}
                other => panic!("unexpected hydrate event: {other:?}"),
            }
        }
    }
    let mut announced = run_to_sidebar(&mut rx).await;
    let mut sorted = std::mem::take(&mut announced);
    sorted.sort();
    sorted.dedup();
    assert_eq!(
        sorted,
        vec![c1(), ChannelId::from("CEXT"), ChannelId::from("CLEFT")],
        "exactly the flipped channels are announced"
    );
    let stored = |id: &str| {
        store
            .lock()
            .unwrap()
            .conversation(&ws, &ChannelId::from(id))
            .unwrap()
            .unwrap_or_else(|| panic!("{id} stored"))
    };
    assert!(stored("C1").is_member, "boot's omitted flag filled in");
    assert!(
        stored("CEXT").is_member,
        "the externally hosted channel counts"
    );
    assert!(!stored("CLEFT").is_member, "left channels drop out");
    assert!(stored("M1").is_member, "group DM rows are never touched");
    assert_eq!(fake.membership_calls(), 1);

    // A re-hydrate replays userBoot before syncing memberships again. The boot upsert
    // preserves stored flags now, so they never dip and the second membership sync
    // flips nothing.
    core.hydrate().await;
    let announced_again = run_to_sidebar(&mut rx).await;
    assert_eq!(
        announced_again,
        vec![c1()],
        "boot still announces its rows; no membership flips a second time"
    );
    assert_eq!(fake.membership_calls(), 2);
    assert!(
        stored("C1").is_member,
        "the boot overwrite is re-synced after it"
    );
    assert!(stored("CEXT").is_member);
    assert!(!stored("CLEFT").is_member);
}

#[tokio::test]
async fn set_notify_level_writes_slack_prefs_then_mirrors_them() {
    let fake = FakeBackend::default();
    let (store, events, mut rx) = fake_core_parts();
    let ws = TeamId::from("T1");
    let mut core = Core::new(
        fake.clone(),
        Arc::clone(&store),
        ws.clone(),
        events,
        test_media_tx(),
    )
    .await;

    core.handle(Command::Channel(ChannelCommand::SetNotifyLevel {
        channel: c1(),
        level: crate::NotifyLevel::Mentions,
    }))
    .await;
    assert_eq!(next(&mut rx).await, Event::SidebarChanged);
    assert_eq!(
        fake.notification_calls(),
        vec![(c1(), "muted", "false"), (c1(), "desktop", "mention")]
    );
    let prefs = store
        .lock()
        .unwrap()
        .prefs(&ws)
        .unwrap()
        .expect("prefs stored");
    assert_eq!(
        crate::notify_levels(&prefs).get(&c1()),
        Some(&crate::NotifyLevel::Mentions)
    );
}

#[tokio::test]
async fn leave_conversation_stores_it_as_left_once_slack_confirms() {
    let fake = FakeBackend::default();
    let (store, events, mut rx) = fake_core_parts();
    let ws = TeamId::from("T1");
    store
        .lock()
        .unwrap()
        .upsert_conversation(
            &ws,
            &Conversation {
                id: c1(),
                is_member: true,
                ..Default::default()
            },
        )
        .unwrap();
    let mut core = Core::new(
        fake.clone(),
        Arc::clone(&store),
        ws.clone(),
        events,
        test_media_tx(),
    )
    .await;

    core.handle(Command::Channel(ChannelCommand::LeaveConversation(c1())))
        .await;
    assert_eq!(next(&mut rx).await, Event::Conversations(vec![c1()]));
    let stored = store.lock().unwrap().conversation(&ws, &c1()).unwrap();
    assert!(!stored.expect("stays stored").is_member, "stored as left");
    assert_eq!(fake.leave_calls(), vec![c1()]);
}

#[tokio::test]
async fn join_conversation_stores_it_as_joined_once_slack_confirms() {
    let fake = FakeBackend::default();
    let (store, events, mut rx) = fake_core_parts();
    let ws = TeamId::from("T1");
    let mut core = Core::new(
        fake,
        Arc::clone(&store),
        ws.clone(),
        events,
        test_media_tx(),
    )
    .await;

    core.handle(Command::Channel(ChannelCommand::JoinConversation(c1())))
        .await;
    assert_eq!(next(&mut rx).await, Event::Conversations(vec![c1()]));
    let stored = store.lock().unwrap().conversation(&ws, &c1()).unwrap();
    assert!(stored.expect("stored").is_member, "stored as joined");
}

#[tokio::test]
async fn resolve_users_stores_each_missing_profile_once() {
    let fake = FakeBackend::default();
    let (store, events, mut rx) = fake_core_parts();
    let mut core = Core::new(
        fake.clone(),
        Arc::clone(&store),
        TeamId::from("T1"),
        events,
        test_media_tx(),
    )
    .await;
    let ext = UserId::from("U9");

    core.handle(Command::Workspace(WorkspaceCommand::ResolveUsers(vec![
        ext.clone(),
        ext.clone(),
    ])))
    .await;
    assert_eq!(next(&mut rx).await, Event::UsersChanged(vec![ext.clone()]));
    let users = store.lock().unwrap().users(&TeamId::from("T1")).unwrap();
    let names: Vec<&str> = users.iter().map(|user| user.name.as_str()).collect();
    assert_eq!(names, ["ext-U9"], "the profile lands in the store");

    // Asked once per session: a repeat never reaches `users.info` again.
    core.handle(Command::Workspace(WorkspaceCommand::ResolveUsers(vec![
        ext.clone(),
    ])))
    .await;
    assert_eq!(fake.user_info_calls(), vec![ext]);
}

#[tokio::test]
async fn resolve_users_skips_profiles_the_store_already_has() {
    let fake = FakeBackend::default();
    let (store, events, mut rx) = fake_core_parts();
    let ws = TeamId::from("T1");
    // A full record already in the store (a login-time snapshot): passing its id again -
    // a member list names everyone - asks for nothing.
    store
        .lock()
        .unwrap()
        .upsert_user(
            &ws,
            &User {
                id: UserId::from("U1"),
                name: "stored".into(),
                ..Default::default()
            },
        )
        .unwrap();
    let mut core = Core::new(
        fake.clone(),
        Arc::clone(&store),
        ws,
        events,
        test_media_tx(),
    )
    .await;

    let ext = UserId::from("U9");
    core.handle(Command::Workspace(WorkspaceCommand::ResolveUsers(vec![
        UserId::from("U1"),
        ext.clone(),
    ])))
    .await;
    assert_eq!(next(&mut rx).await, Event::UsersChanged(vec![ext.clone()]));
    assert_eq!(
        fake.user_info_calls(),
        vec![ext],
        "only the unknown id is asked"
    );
}

#[tokio::test]
async fn resolve_users_learns_the_organizations_of_the_people_found() {
    let fake = FakeBackend::default();
    let ext = UserId::from("UEXT");
    fake.set_user_team(ext.clone(), TeamId::from("T0EXT"));
    fake.set_team(Team {
        id: TeamId::from("T0EXT"),
        name: "Klarna".into(),
        ..Default::default()
    });
    let (store, events, mut rx) = fake_core_parts();
    let ws = TeamId::from("T1");
    let mut core = Core::new(
        fake.clone(),
        Arc::clone(&store),
        ws.clone(),
        events,
        test_media_tx(),
    )
    .await;

    // The external person's profile lands first, then their organization's record, so a
    // Slack Connect channel can name it on its first visit.
    core.handle(Command::Workspace(WorkspaceCommand::ResolveUsers(vec![
        ext.clone(),
    ])))
    .await;
    assert_eq!(next(&mut rx).await, Event::UsersChanged(vec![ext]));
    assert_eq!(next(&mut rx).await, Event::SidebarChanged);
    assert_eq!(fake.team_info_calls(), vec![TeamId::from("T0EXT")]);
    let names: Vec<String> = store
        .lock()
        .unwrap()
        .teams(&ws)
        .unwrap()
        .into_iter()
        .map(|team| team.name)
        .collect();
    assert_eq!(names, ["Klarna"]);
}

#[tokio::test]
async fn open_conversation_announces_an_empty_member_list_when_info_fails() {
    let fake = FakeBackend::default();
    fake.fail_info();
    let (store, events, mut rx) = fake_core_parts();
    let mut core = Core::new(
        fake.clone(),
        Arc::clone(&store),
        TeamId::from("T1"),
        events,
        test_media_tx(),
    )
    .await;

    core.handle(Command::Channel(ChannelCommand::OpenConversation(c1())))
        .await;

    loop {
        match next(&mut rx).await {
            Event::ConversationInfo {
                channel,
                num_members,
                num_apps,
                members,
            } if channel == c1() => {
                assert_eq!((num_members, num_apps), (None, None), "nothing is known");
                assert!(
                    members.is_empty(),
                    "front-ends stop waiting on a member list"
                );
                break;
            }
            Event::StoreChanged { .. } | Event::Error(_) => {}
            other => panic!("unexpected event after open: {other:?}"),
        }
    }
    assert!(
        fake.member_calls().is_empty(),
        "no member list without the channel's info"
    );
}

#[tokio::test]
async fn open_dm_fetches_peer_dnd_and_presence_once_each() {
    let fake = FakeBackend::default();
    fake.set_dnd(
        UserId::from("U2"),
        DndStatus {
            dnd_enabled: true,
            next_dnd_start_ts: Some(0),
            next_dnd_end_ts: Some(i64::MAX),
            ..Default::default()
        },
    );
    fake.set_presence(
        UserId::from("U2"),
        UserPresence {
            presence: Presence::Active,
            online: Some(true),
            auto_away: None,
            manual_away: None,
            connection_count: None,
            last_activity: None,
        },
    );
    let (store, events, mut rx) = fake_core_parts();
    let mut core = Core::new(
        fake.clone(),
        Arc::clone(&store),
        TeamId::from("T1"),
        events,
        test_media_tx(),
    )
    .await;
    let ws = TeamId::from("T1");
    let dm = ChannelId::from("D1");
    store
        .lock()
        .unwrap()
        .upsert_conversation(
            &ws,
            &Conversation {
                id: dm.clone(),
                is_im: true,
                is_open: true,
                user: Some(UserId::from("U2")),
                ..Default::default()
            },
        )
        .unwrap();

    core.handle(Command::Channel(ChannelCommand::OpenConversation(
        dm.clone(),
    )))
    .await;
    let (mut dnd, mut presence) = (false, false);
    for _ in 0..8 {
        match next(&mut rx).await {
            Event::DndPaused { user, paused } => {
                assert_eq!(user.as_str(), "U2");
                assert!(paused, "inside the enabled window");
                dnd = true;
            }
            Event::Presence { users, presence: p } => {
                assert_eq!(users, vec![UserId::from("U2")]);
                assert_eq!(p, Presence::Active);
                presence = true;
            }
            Event::StoreChanged { .. }
            | Event::Conversations(_)
            | Event::ConversationInfo { .. } => {}
            other => panic!("unexpected event after open: {other:?}"),
        }
        if dnd && presence {
            break;
        }
    }
    assert!(dnd && presence, "both peer states arrive");

    // Re-opening re-checks DND (transient by design) but never re-polls a presence the
    // websocket subscription already covers.
    core.handle(Command::Channel(ChannelCommand::OpenConversation(dm)))
        .await;
    loop {
        match next(&mut rx).await {
            Event::DndPaused { paused, .. } if paused => break,
            Event::StoreChanged { .. }
            | Event::Conversations(_)
            | Event::ConversationInfo { .. } => {}
            other => panic!("unexpected event after reopen: {other:?}"),
        }
    }
    assert_eq!(fake.presence_calls(), vec![UserId::from("U2")]);
    assert_eq!(fake.dnd_calls().len(), 2, "dnd re-fetched per open");
}

#[tokio::test]
async fn fetch_threads_emits_the_view() {
    let fake = FakeBackend::default();
    fake.set_threads_view(api::ThreadsView {
        total_unread_replies: 2,
        threads: vec![api::ThreadSubscription {
            root: Message {
                ts: Ts::from("5.0"),
                text: "root".into(),
                ..Default::default()
            },
            latest_replies: vec![Message {
                ts: Ts::from("5.0.1"),
                text: "reply".into(),
                ..Default::default()
            }],
            unread_replies: Vec::new(),
        }],
        ..Default::default()
    });
    let (store, events, mut rx) = fake_core_parts();
    let mut core = Core::new(
        fake,
        Arc::clone(&store),
        TeamId::from("T1"),
        events,
        test_media_tx(),
    )
    .await;

    core.handle(Command::Messaging(MessagingCommand::FetchThreads))
        .await;

    let Event::ThreadsView(view) = next(&mut rx).await else {
        panic!("expected the threads view");
    };
    assert_eq!(view.total_unread_replies, 2);
    assert_eq!(view.threads[0].root.ts.as_str(), "5.0");
    assert_eq!(view.threads[0].latest_replies[0].text, "reply");
}

#[tokio::test]
async fn fetch_activity_hydrates_rows_and_marks_route() {
    let fake = FakeBackend::default();
    let feed = api::ActivityFeed {
        items: vec![
            api::ActivityItem {
                kind: api::ActivityKind::Mention,
                unread: true,
                feed_ts: Ts::from("9.1"),
                key: "at_user-C1-9.1".into(),
                channel: ChannelId::from("C1"),
                ts: Ts::from("9.1"),
                actor: Some(UserId::from("U2")),
                ..Default::default()
            },
            api::ActivityItem {
                kind: api::ActivityKind::Dm,
                feed_ts: Ts::from("8.1"),
                key: "dm-D2".into(),
                channel: ChannelId::from("D2"),
                ts: Ts::from("8.1"),
                message: Some(Message {
                    ts: Ts::from("8.1"),
                    text: "inline".into(),
                    ..Default::default()
                }),
                ..Default::default()
            },
            api::ActivityItem {
                kind: api::ActivityKind::Thread,
                feed_ts: Ts::from("7.2"),
                key: "thread_v2-C1-7.0".into(),
                channel: ChannelId::from("C1"),
                thread_ts: Some(Ts::from("7.0")),
                ts: Ts::from("7.2"),
                ..Default::default()
            },
            // Duplicate mention targeting the same (C1, 9.1) to prove hydrate_messages_batch
            // deduplicates requested timestamps per channel.
            api::ActivityItem {
                kind: api::ActivityKind::Reaction,
                feed_ts: Ts::from("9.5"),
                key: "message_reaction-C1-9.1".into(),
                channel: ChannelId::from("C1"),
                ts: Ts::from("9.1"),
                actor: Some(UserId::from("U3")),
                ..Default::default()
            },
            // Bundled DM whose inline fallback latest_message (ts 6.9) differs from feed_ts (6.1)
            // and carried a stale thread_ts: hydrate_activity must request (D3, 6.1) and
            // overwrite actor and thread_ts from the hit.
            api::ActivityItem {
                kind: api::ActivityKind::Dm,
                feed_ts: Ts::from("6.1"),
                key: "dm-D3".into(),
                channel: ChannelId::from("D3"),
                thread_ts: Some(Ts::from("6.0")),
                ts: Ts::from("6.1"),
                actor: Some(UserId::from("UME")),
                message: Some(Message {
                    ts: Ts::from("6.9"),
                    thread_ts: Some(Ts::from("6.0")),
                    user: Some(UserId::from("UME")),
                    text: "my own later reply".into(),
                    ..Default::default()
                }),
                ..Default::default()
            },
            // Bundled channel row whose fallback latest_message was yours (UME, no thread_ts),
            // while the real message at feed_ts (5.1) is a bot/integration message with user: None
            // and a thread_ts: hydrate_activity must clear actor to None and overwrite thread_ts.
            api::ActivityItem {
                kind: api::ActivityKind::Channel,
                feed_ts: Ts::from("5.1"),
                key: "channel-C4".into(),
                channel: ChannelId::from("C4"),
                thread_ts: None,
                ts: Ts::from("5.1"),
                actor: Some(UserId::from("UME")),
                message: Some(Message {
                    ts: Ts::from("5.9"),
                    user: Some(UserId::from("UME")),
                    text: "my later message".into(),
                    ..Default::default()
                }),
                ..Default::default()
            },
        ],
        next_cursor: None,
    };
    let mut bodies = HashMap::new();
    bodies.insert(
        ChannelId::from("C1"),
        vec![
            Message {
                ts: Ts::from("9.1"),
                text: "hydrated <@U1>".into(),
                ..Default::default()
            },
            Message {
                ts: Ts::from("7.0"),
                user: Some(UserId::from("U1")),
                text: "thread root".into(),
                reply_users: vec![
                    UserId::from("U1"),
                    UserId::from("U2"),
                    UserId::from("U3"),
                    UserId::from("U4"),
                ],
                reply_users_count: Some(9),
                ..Default::default()
            },
            Message {
                ts: Ts::from("7.2"),
                thread_ts: Some(Ts::from("7.0")),
                user: Some(UserId::from("U2")),
                text: "latest reply".into(),
                ..Default::default()
            },
        ],
    );
    bodies.insert(
        ChannelId::from("D3"),
        vec![Message {
            ts: Ts::from("6.1"),
            // A thread parent names itself as its thread: it is not a reply.
            thread_ts: Some(Ts::from("6.1")),
            user: Some(UserId::from("UOTHER")),
            text: "hydrated dm at feed_ts".into(),
            ..Default::default()
        }],
    );
    bodies.insert(
        ChannelId::from("C4"),
        vec![Message {
            ts: Ts::from("5.1"),
            thread_ts: Some(Ts::from("5.0")),
            user: None,
            username: Some("Deploy Bot".into()),
            text: "bot deployed".into(),
            ..Default::default()
        }],
    );
    fake.set_activity(feed, bodies);
    let (store, events, mut rx) = fake_core_parts();
    let mut core = Core::new(
        fake.clone(),
        Arc::clone(&store),
        TeamId::from("T1"),
        events,
        test_media_tx(),
    )
    .await;

    // Without bodies (the boot fetch): the ref row stays empty, the inline one keeps its
    // body, and the badge state still lands.
    core.handle(Command::Messaging(MessagingCommand::FetchActivity {
        with_bodies: false,
        cursor: None,
        filter: api::ActivityFeedFilter::default(),
    }))
    .await;
    let Event::ActivityView {
        feed, cursor: None, ..
    } = next(&mut rx).await
    else {
        panic!("expected the activity view");
    };
    let feed = feed.expect("the fake feed answers");
    assert!(feed.items[0].message.is_none());
    assert_eq!(feed.items[1].message.as_ref().unwrap().text, "inline");
    assert!(feed.items[2].message.is_none());
    assert!(feed.items[2].reply_users.is_empty());

    // With bodies (the view opened): the ref row is hydrated by (channel, ts), and a thread row
    // also hydrates its root message so `reply_users` is populated for the "+N" badge.
    core.handle(Command::Messaging(MessagingCommand::FetchActivity {
        with_bodies: true,
        cursor: None,
        filter: api::ActivityFeedFilter::default(),
    }))
    .await;
    let Event::ActivityView {
        feed, cursor: None, ..
    } = next(&mut rx).await
    else {
        panic!("expected the hydrated activity view");
    };
    let feed = feed.expect("the fake feed answers");
    assert_eq!(
        feed.items[0].message.as_ref().unwrap().text,
        "hydrated <@U1>"
    );
    // A mention row keeps the author the feed named when the fetched message names no user.
    assert_eq!(feed.items[0].actor, Some(UserId::from("U2")));
    assert_eq!(feed.items[2].message.as_ref().unwrap().text, "latest reply");
    assert_eq!(
        feed.items[2].reply_users,
        vec![
            UserId::from("U1"),
            UserId::from("U2"),
            UserId::from("U3"),
            UserId::from("U4"),
        ]
    );
    // Reaction row preserves its reactor even when the hydrated target message has user: None.
    assert_eq!(feed.items[3].actor, Some(UserId::from("U3")));
    // Bundled DM with stale inline fallback (ts 6.9, thread_ts 6.0) was hydrated to feed_ts (6.1),
    // overwriting author and clearing stale thread_ts to None.
    assert_eq!(feed.items[4].message.as_ref().unwrap().ts, Ts::from("6.1"));
    assert_eq!(
        feed.items[4].message.as_ref().unwrap().text,
        "hydrated dm at feed_ts"
    );
    assert_eq!(feed.items[4].actor, Some(UserId::from("UOTHER")));
    assert_eq!(feed.items[4].thread_ts, None);
    // Bundled channel row hydrated to a bot/integration message (user: None, thread_ts: Some(5.0))
    // clears the fallback UME actor to None and overwrites thread_ts from the hit.
    assert_eq!(feed.items[5].message.as_ref().unwrap().ts, Ts::from("5.1"));
    assert_eq!(feed.items[5].actor, None);
    assert_eq!(feed.items[5].thread_ts, Some(Ts::from("5.0")));
    // Verify the exact deduplicated timestamps requested from messages.list (including root 7.0
    // and deduplicating C1/9.1 across the mention and reaction rows, while omitting inline D2/8.1).
    let calls = fake.state.lock().unwrap().messages_list_calls.clone();
    assert_eq!(calls.len(), 1);
    let mut asked: HashMap<ChannelId, Vec<Ts>> = calls[0].iter().cloned().collect();
    assert_eq!(
        asked.remove(&ChannelId::from("C1")),
        Some(vec![Ts::from("9.1"), Ts::from("7.2"), Ts::from("7.0")]),
        "messages.list must request deduplicated C1 timestamps including thread root 7.0"
    );
    assert_eq!(
        asked.remove(&ChannelId::from("D3")),
        Some(vec![Ts::from("6.1")]),
        "messages.list must request feed_ts for bundled row whose fallback message.ts differs"
    );
    assert_eq!(
        asked.remove(&ChannelId::from("C4")),
        Some(vec![Ts::from("5.1")]),
        "messages.list must request feed_ts for bundled channel row"
    );
    assert!(
        asked.is_empty(),
        "inline row whose message.ts == item.ts (D2/8.1) must not be requested: {asked:?}"
    );

    core.handle(Command::Messaging(MessagingCommand::MarkActivity {
        entries: vec![feed.items[0].entry()],
        read: true,
    }))
    .await;
    // The mark runs detached; a further fetch's event (same single-threaded runtime,
    // FIFO polling) only lands after the earlier spawn completed.
    core.handle(Command::Messaging(MessagingCommand::FetchActivity {
        with_bodies: false,
        cursor: None,
        filter: api::ActivityFeedFilter::default(),
    }))
    .await;
    assert!(matches!(
        next(&mut rx).await,
        Event::ActivityView {
            feed: Ok(_),
            cursor: None,
            ..
        }
    ));
    let marks = core.backend.activity_marks();
    assert_eq!(marks.len(), 1);
    assert!(marks[0].0);
    assert_eq!(marks[0].1[0].kind, "at_user");

    core.handle(Command::Messaging(MessagingCommand::ArchiveActivity {
        entries: vec![feed.items[0].entry()],
    }))
    .await;
    core.handle(Command::Messaging(MessagingCommand::FetchActivity {
        with_bodies: false,
        cursor: None,
        filter: api::ActivityFeedFilter::default(),
    }))
    .await;
    assert!(matches!(
        next(&mut rx).await,
        Event::ActivityView {
            feed: Ok(_),
            cursor: None,
            ..
        }
    ));
    let archived = core.backend.activity_archives();
    assert_eq!(archived.len(), 1);
    assert_eq!(archived[0][0].kind, "at_user");
    assert_eq!(archived[0][0].key, "at_user-C1-9.1");
}

#[tokio::test]
async fn boot_activity_fetch_never_overwrites_the_hydrated_page_one() {
    let fake = FakeBackend::default();
    let feed = api::ActivityFeed {
        items: vec![api::ActivityItem {
            kind: api::ActivityKind::Mention,
            unread: true,
            feed_ts: Ts::from("9.1"),
            key: "at_user-C1-9.1".into(),
            channel: ChannelId::from("C1"),
            ts: Ts::from("9.1"),
            actor: Some(UserId::from("U2")),
            ..Default::default()
        }],
        next_cursor: None,
    };
    let mut bodies = HashMap::new();
    bodies.insert(
        ChannelId::from("C1"),
        vec![Message {
            ts: Ts::from("9.1"),
            user: Some(UserId::from("U2")),
            text: "hydrated body".into(),
            ..Default::default()
        }],
    );
    fake.set_activity(feed, bodies);
    let (store, events, mut rx) = fake_core_parts();
    let mut core = Core::new(
        fake.clone(),
        Arc::clone(&store),
        TeamId::from("T1"),
        events,
        test_media_tx(),
    )
    .await;

    // The Activity view opens: its hydrated page one lands.
    core.handle(Command::Messaging(MessagingCommand::FetchActivity {
        with_bodies: true,
        cursor: None,
        filter: api::ActivityFeedFilter::default(),
    }))
    .await;
    let Event::ActivityView {
        feed, cursor: None, ..
    } = next(&mut rx).await
    else {
        panic!("expected the hydrated activity view");
    };
    assert_eq!(
        feed.expect("the fake feed answers").items[0]
            .message
            .as_ref()
            .map(|m| m.text.as_str()),
        Some("hydrated body")
    );

    // Boot hydration now runs its own bodyless page-one fetch (the one that feeds the badges):
    // it must stay quiet instead of replacing the hydrated rows the view already holds.
    core.hydrate().await;
    wait_until("the boot activity fetch finished", || {
        core.tasks.inner.lock().unwrap().handles.is_empty()
    })
    .await;
    assert_eq!(
        fake.state.lock().unwrap().activity_feed_cursors,
        vec![None, None],
        "both the view's and the boot's page-one fetch must have run"
    );
    let late_views = std::iter::from_fn(|| rx.try_recv().ok())
        .filter(|event| matches!(event, Event::ActivityView { .. }))
        .count();
    assert_eq!(
        late_views, 0,
        "a late bodyless boot fetch must not emit over the hydrated page one"
    );
}

#[tokio::test]
async fn a_stale_page_one_answer_never_replaces_a_newer_filter_page() {
    let fake = FakeBackend::default();
    let feed = api::ActivityFeed {
        items: vec![api::ActivityItem {
            kind: api::ActivityKind::Mention,
            unread: true,
            feed_ts: Ts::from("9.1"),
            key: "at_user-C1-9.1".into(),
            channel: ChannelId::from("C1"),
            ts: Ts::from("9.1"),
            ..Default::default()
        }],
        next_cursor: None,
    };
    fake.set_activity(feed, HashMap::new());
    let (store, events, mut rx) = fake_core_parts();
    let mut core = Core::new(
        fake.clone(),
        Arc::clone(&store),
        TeamId::from("T1"),
        events,
        test_media_tx(),
    )
    .await;

    // The unfiltered page one starts first and is held at the gate.
    let gate = Arc::new(tokio::sync::Notify::new());
    fake.state
        .lock()
        .unwrap()
        .activity_feed_gates
        .push_back(Arc::clone(&gate));
    core.handle(Command::Messaging(MessagingCommand::FetchActivity {
        with_bodies: true,
        cursor: None,
        filter: api::ActivityFeedFilter::default(),
    }))
    .await;
    wait_until("the unfiltered page one reached the gate", || {
        fake.state.lock().unwrap().activity_feed_cursors.len() == 1
    })
    .await;

    // Checking "Cleared items" asks for a filtered page one; its answer lands first.
    let cleared = api::ActivityFeedFilter {
        archive_only: true,
        ..api::ActivityFeedFilter::default()
    };
    core.handle(Command::Messaging(MessagingCommand::FetchActivity {
        with_bodies: true,
        cursor: None,
        filter: cleared.clone(),
    }))
    .await;
    let Event::ActivityView {
        cursor: None,
        filter,
        ..
    } = next(&mut rx).await
    else {
        panic!("expected the filtered activity page");
    };
    assert_eq!(filter, cleared);

    // The older unfiltered answer now arrives: it must be dropped, not replace the filtered rows.
    gate.notify_one();
    wait_until("both page-one fetches finished", || {
        core.tasks.inner.lock().unwrap().handles.is_empty()
    })
    .await;
    assert_eq!(
        fake.state.lock().unwrap().activity_feed_filters,
        vec![api::ActivityFeedFilter::default(), cleared],
        "both page-one fetches must have run, unfiltered first"
    );
    let late_views = std::iter::from_fn(|| rx.try_recv().ok())
        .filter(|event| matches!(event, Event::ActivityView { .. }))
        .count();
    assert_eq!(
        late_views, 0,
        "the superseded page one must not emit over the newer filtered page"
    );
}

#[tokio::test]
async fn fetch_activity_forwards_filter_and_boot_uses_default() {
    let fake = FakeBackend::default();
    let (store, events, mut rx) = fake_core_parts();
    let mut core = Core::new(
        fake.clone(),
        Arc::clone(&store),
        TeamId::from("T1"),
        events,
        test_media_tx(),
    )
    .await;

    // Boot hydration issues activity_feed with ActivityFeedFilter::default().
    core.hydrate().await;
    loop {
        if let Event::ActivityView { filter, .. } = next(&mut rx).await {
            assert_eq!(filter, api::ActivityFeedFilter::default());
            break;
        }
    }
    assert_eq!(
        fake.state.lock().unwrap().activity_feed_filters,
        vec![api::ActivityFeedFilter::default()],
        "boot fetch must use ActivityFeedFilter::default()"
    );

    // Explicit FetchActivity commands forward their filter to backend.activity_feed.
    let cases = [
        api::ActivityFeedFilter {
            archive_only: true,
            ..api::ActivityFeedFilter::default()
        },
        api::ActivityFeedFilter {
            channel_ids: vec![ChannelId::from("C001")],
            ..api::ActivityFeedFilter::default()
        },
        api::ActivityFeedFilter {
            channel_section_ids: vec!["L001".to_owned()],
            ..api::ActivityFeedFilter::default()
        },
        api::ActivityFeedFilter {
            archive_only: true,
            channel_ids: vec![ChannelId::from("C002")],
            channel_section_ids: vec!["L002".to_owned()],
        },
    ];
    for expected in cases {
        fake.state.lock().unwrap().activity_feed_filters.clear();
        core.handle(Command::Messaging(MessagingCommand::FetchActivity {
            with_bodies: true,
            cursor: Some("cursor_p2".to_owned()),
            filter: expected.clone(),
        }))
        .await;
        loop {
            if let Event::ActivityView { filter, .. } = next(&mut rx).await {
                assert_eq!(filter, expected);
                break;
            }
        }
        assert_eq!(
            fake.state.lock().unwrap().activity_feed_filters,
            vec![expected],
            "FetchActivity must forward filter to backend.activity_feed"
        );
    }
}

#[tokio::test]
async fn fetch_activity_cursor_marks_continuation_and_hydrates_bodies() {
    let fake = FakeBackend::default();
    let page1 = api::ActivityFeed {
        items: vec![api::ActivityItem {
            kind: api::ActivityKind::Mention,
            unread: true,
            feed_ts: Ts::from("200.0"),
            key: "at_user-C1-200.0".into(),
            channel: c1(),
            ts: Ts::from("200.0"),
            ..Default::default()
        }],
        next_cursor: Some("cursor_p2".into()),
    };
    let page2 = api::ActivityFeed {
        items: vec![api::ActivityItem {
            kind: api::ActivityKind::Mention,
            unread: false,
            feed_ts: Ts::from("100.0"),
            key: "at_user-C1-100.0".into(),
            channel: c1(),
            ts: Ts::from("100.0"),
            ..Default::default()
        }],
        next_cursor: None,
    };
    {
        let mut state = fake.state.lock().unwrap();
        state.activity_pages.insert(None, page1);
        state.activity_pages.insert(Some("cursor_p2".into()), page2);
        state.activity_bodies.insert(
            c1(),
            vec![
                Message {
                    ts: Ts::from("200.0"),
                    text: "body page one".into(),
                    ..Default::default()
                },
                Message {
                    ts: Ts::from("100.0"),
                    text: "body page two".into(),
                    ..Default::default()
                },
            ],
        );
    }
    let (store, events, mut rx) = fake_core_parts();
    let mut core = Core::new(
        fake.clone(),
        Arc::clone(&store),
        TeamId::from("T1"),
        events,
        test_media_tx(),
    )
    .await;

    struct Case {
        name: &'static str,
        cursor: Option<&'static str>,
        with_bodies: bool,
        fail: bool,
        expected_backend_cursor: Option<&'static str>,
        expected_event_cursor: Option<&'static str>,
        expected_key: Option<&'static str>,
        expected_body: Option<&'static str>,
        expected_next_cursor: Option<&'static str>,
    }
    let cases = [
        Case {
            name: "page one (None cursor) echoes None cursor and hydrates",
            cursor: None,
            with_bodies: true,
            fail: false,
            expected_backend_cursor: None,
            expected_event_cursor: None,
            expected_key: Some("at_user-C1-200.0"),
            expected_body: Some("body page one"),
            expected_next_cursor: Some("cursor_p2"),
        },
        Case {
            name: "empty cursor is treated as page one (None)",
            cursor: Some(""),
            with_bodies: false,
            fail: false,
            expected_backend_cursor: None,
            expected_event_cursor: None,
            expected_key: Some("at_user-C1-200.0"),
            expected_body: None,
            expected_next_cursor: Some("cursor_p2"),
        },
        Case {
            name: "continuation cursor passes to backend, echoes cursor, and hydrates bodies",
            cursor: Some("cursor_p2"),
            with_bodies: true,
            fail: false,
            expected_backend_cursor: Some("cursor_p2"),
            expected_event_cursor: Some("cursor_p2"),
            expected_key: Some("at_user-C1-100.0"),
            expected_body: Some("body page two"),
            expected_next_cursor: None,
        },
        Case {
            name: "continuation error still echoes requested cursor",
            cursor: Some("cursor_p2"),
            with_bodies: true,
            fail: true,
            expected_backend_cursor: Some("cursor_p2"),
            expected_event_cursor: Some("cursor_p2"),
            expected_key: None,
            expected_body: None,
            expected_next_cursor: None,
        },
    ];

    for case in &cases {
        fake.state.lock().unwrap().fail_activity_feed = case.fail;
        fake.state.lock().unwrap().activity_feed_cursors.clear();
        core.handle(Command::Messaging(MessagingCommand::FetchActivity {
            with_bodies: case.with_bodies,
            cursor: case.cursor.map(str::to_owned),
            filter: api::ActivityFeedFilter::default(),
        }))
        .await;
        let (feed, event_cursor, event_filter) = loop {
            if let Event::ActivityView {
                feed,
                cursor,
                filter,
            } = next(&mut rx).await
            {
                break (feed, cursor, filter);
            }
        };
        assert_eq!(
            event_filter,
            api::ActivityFeedFilter::default(),
            "event filter: {}",
            case.name
        );
        assert_eq!(
            fake.state.lock().unwrap().activity_feed_cursors,
            vec![case.expected_backend_cursor.map(str::to_owned)],
            "backend cursor: {}",
            case.name
        );
        assert_eq!(
            event_cursor.as_deref(),
            case.expected_event_cursor,
            "event cursor: {}",
            case.name
        );
        if case.fail {
            assert!(feed.is_err(), "expected Err: {}", case.name);
        } else {
            let feed = feed.expect("expected Ok feed");
            assert_eq!(
                feed.items.first().map(|i| i.key.as_str()),
                case.expected_key,
                "item key: {}",
                case.name
            );
            assert_eq!(
                feed.items
                    .first()
                    .and_then(|i| i.message.as_ref())
                    .map(|m| m.text.as_str()),
                case.expected_body,
                "hydrated body: {}",
                case.name
            );
            assert_eq!(
                feed.next_cursor.as_deref(),
                case.expected_next_cursor,
                "next_cursor: {}",
                case.name
            );
        }
    }
}

#[tokio::test]
async fn open_dm_stores_and_announces_the_conversation() {
    let (store, events, mut rx) = fake_core_parts();
    let mut core = Core::new(
        FakeBackend::default(),
        Arc::clone(&store),
        TeamId::from("T1"),
        events,
        test_media_tx(),
    )
    .await;

    core.handle(Command::Channel(ChannelCommand::OpenDm {
        users: vec![UserId::from("U2")],
    }))
    .await;

    assert_eq!(
        next(&mut rx).await,
        Event::Conversations(vec![ChannelId::from("D9")])
    );
    assert_eq!(
        next(&mut rx).await,
        Event::ConversationOpened(ChannelId::from("D9"))
    );
    let stored = store
        .lock()
        .unwrap()
        .conversation(&TeamId::from("T1"), &ChannelId::from("D9"))
        .unwrap()
        .expect("the DM lands in the store");
    assert_eq!(stored.user, Some(UserId::from("U2")));
    assert!(
        stored.is_open,
        "opening a DM must mark it open so sidebar and fixtures keep it visible"
    );
}

#[tokio::test]
async fn open_dm_reopens_previously_closed_dm_in_store() {
    let (store, events, mut rx) = fake_core_parts();
    store
        .lock()
        .unwrap()
        .upsert_conversation(
            &TeamId::from("T1"),
            &Conversation {
                id: ChannelId::from("D9"),
                is_im: true,
                is_open: false,
                user: Some(UserId::from("U2")),
                ..Default::default()
            },
        )
        .unwrap();

    let mut core = Core::new(
        FakeBackend::default(),
        Arc::clone(&store),
        TeamId::from("T1"),
        events,
        test_media_tx(),
    )
    .await;

    core.handle(Command::Channel(ChannelCommand::OpenDm {
        users: vec![UserId::from("U2")],
    }))
    .await;

    assert_eq!(
        next(&mut rx).await,
        Event::Conversations(vec![ChannelId::from("D9")])
    );
    assert_eq!(
        next(&mut rx).await,
        Event::ConversationOpened(ChannelId::from("D9"))
    );
    let stored = store
        .lock()
        .unwrap()
        .conversation(&TeamId::from("T1"), &ChannelId::from("D9"))
        .unwrap()
        .expect("reopened DM remains in the store");
    assert_eq!(stored.user, Some(UserId::from("U2")));
    assert!(
        stored.is_open,
        "reopening a previously closed DM must flip is_open to true"
    );
}

#[tokio::test]
async fn open_group_dm_stores_mpim_conversation() {
    let (store, events, mut rx) = fake_core_parts();
    let mut core = Core::new(
        FakeBackend::default(),
        Arc::clone(&store),
        TeamId::from("T1"),
        events,
        test_media_tx(),
    )
    .await;

    core.handle(Command::Channel(ChannelCommand::OpenDm {
        users: vec![UserId::from("U2"), UserId::from("U3")],
    }))
    .await;

    assert_eq!(
        next(&mut rx).await,
        Event::Conversations(vec![ChannelId::from("G9")])
    );
    assert_eq!(
        next(&mut rx).await,
        Event::ConversationOpened(ChannelId::from("G9"))
    );
    let stored = store
        .lock()
        .unwrap()
        .conversation(&TeamId::from("T1"), &ChannelId::from("G9"))
        .unwrap()
        .expect("the group DM lands in the store");
    assert!(stored.is_mpim);
    assert_eq!(stored.members, vec![UserId::from("U2"), UserId::from("U3")]);
}

#[tokio::test]
async fn create_section_reloads_the_stored_sections() {
    let (store, events, mut rx) = fake_core_parts();
    let mut core = Core::new(
        FakeBackend::default(),
        Arc::clone(&store),
        TeamId::from("T1"),
        events,
        test_media_tx(),
    )
    .await;

    core.handle(Command::Channel(ChannelCommand::CreateSection {
        name: "Quiet".into(),
    }))
    .await;

    assert_eq!(next(&mut rx).await, Event::SidebarChanged);
    let sections = store.lock().unwrap().sections(&TeamId::from("T1")).unwrap();
    assert!(
        sections
            .iter()
            .any(|section| section.id == "LNEW" && section.name == "Quiet"),
        "the created section is back from the section re-read"
    );
}

#[tokio::test]
async fn rename_section_resends_the_stored_emoji_and_reloads() {
    let fake = FakeBackend::default();
    let (store, events, mut rx) = fake_core_parts();
    store
        .lock()
        .unwrap()
        .replace_sections(&TeamId::from("T1"), &base_sections())
        .unwrap();
    let mut core = Core::new(
        fake.clone(),
        Arc::clone(&store),
        TeamId::from("T1"),
        events,
        test_media_tx(),
    )
    .await;

    core.handle(Command::Channel(ChannelCommand::RenameSection {
        section: "L2".into(),
        name: "Roadmap".into(),
    }))
    .await;

    assert_eq!(next(&mut rx).await, Event::SidebarChanged);
    // `.set` clears every omitted key, so the stored emoji rides along with the name.
    assert_eq!(
        fake.section_renames(),
        vec![("L2".to_owned(), "Roadmap".to_owned(), "rocket".to_owned())]
    );
    let sections = store.lock().unwrap().sections(&TeamId::from("T1")).unwrap();
    let renamed = sections.iter().find(|section| section.id == "L2").unwrap();
    assert_eq!(
        (renamed.name.as_str(), renamed.emoji.as_str()),
        ("Roadmap", "rocket")
    );
}

#[tokio::test]
async fn delete_section_removes_it_and_reloads() {
    let fake = FakeBackend::default();
    let (store, events, mut rx) = fake_core_parts();
    let mut core = Core::new(
        fake.clone(),
        Arc::clone(&store),
        TeamId::from("T1"),
        events,
        test_media_tx(),
    )
    .await;

    core.handle(Command::Channel(ChannelCommand::DeleteSection {
        section: "L2".into(),
    }))
    .await;

    assert_eq!(next(&mut rx).await, Event::SidebarChanged);
    assert_eq!(fake.section_deletes(), vec!["L2".to_owned()]);
    let sections = store.lock().unwrap().sections(&TeamId::from("T1")).unwrap();
    assert!(sections.iter().all(|section| section.id != "L2"));
}

#[tokio::test]
async fn move_channel_sends_the_remove_side_and_reloads() {
    let fake = FakeBackend::default();
    let (store, events, mut rx) = fake_core_parts();
    store
        .lock()
        .unwrap()
        .replace_sections(&TeamId::from("T1"), &base_sections())
        .unwrap();
    let mut core = Core::new(
        fake.clone(),
        Arc::clone(&store),
        TeamId::from("T1"),
        events,
        test_media_tx(),
    )
    .await;

    // Out of the custom section, back to the Channels bucket: a remove only.
    core.handle(Command::Channel(ChannelCommand::MoveChannel {
        channel: c1(),
        from: Some("L2".into()),
        to: None,
    }))
    .await;
    assert_eq!(next(&mut rx).await, Event::SidebarChanged);
    assert_eq!(
        fake.section_moves(),
        vec![(None, Some(("L2".to_owned(), c1())))]
    );
    let sections = store.lock().unwrap().sections(&TeamId::from("T1")).unwrap();
    assert!(
        sections
            .iter()
            .find(|section| section.id == "L2")
            .unwrap()
            .channel_ids
            .is_empty(),
        "the re-read no longer lists the channel in the section"
    );

    // Into a custom section: an insert only ("Priority" lost C1 above).
    core.handle(Command::Channel(ChannelCommand::MoveChannel {
        channel: c1(),
        from: None,
        to: Some("L2".into()),
    }))
    .await;
    assert_eq!(next(&mut rx).await, Event::SidebarChanged);
    assert_eq!(
        fake.section_moves(),
        vec![
            (None, Some(("L2".to_owned(), c1()))),
            (Some(("L2".to_owned(), c1())), None),
        ]
    );
}

/// Starring goes through `stars.add` / `stars.remove`, never a section move (Slack refuses
/// moves into its Starred section), and the sidebar re-reads Slack's sections after each.
#[tokio::test]
async fn starring_a_conversation_stars_it_and_rereads_the_sections() {
    let fake = FakeBackend::default();
    let (store, events, mut rx) = fake_core_parts();
    let mut core = Core::new(
        fake.clone(),
        Arc::clone(&store),
        TeamId::from("T1"),
        events,
        test_media_tx(),
    )
    .await;
    for starred in [true, false] {
        core.handle(Command::Channel(ChannelCommand::SetStarred {
            channel: c1(),
            starred,
        }))
        .await;
        assert_eq!(next(&mut rx).await, Event::SidebarChanged);
        let settled = Event::StarSettled {
            channel: c1(),
            starred,
        };
        assert_eq!(next(&mut rx).await, settled);
    }
    assert_eq!(fake.starred(), vec![(c1(), true), (c1(), false)]);
    assert!(fake.section_moves().is_empty());

    // A refused star still re-reads the sections and settles, so the sidebar drops its
    // optimistic star.
    fake.state.lock().unwrap().fail_star = true;
    core.handle(Command::Channel(ChannelCommand::SetStarred {
        channel: c1(),
        starred: true,
    }))
    .await;
    assert_eq!(next(&mut rx).await, Event::SidebarChanged);
    let settled = Event::StarSettled {
        channel: c1(),
        starred: true,
    };
    assert_eq!(next(&mut rx).await, settled);
}

/// A star, an unstar and a section move reach Slack in the order clicked even when an earlier
/// one is slow, so the last click wins; each star says when Slack has answered it.
#[tokio::test(start_paused = true)]
async fn star_and_section_writes_reach_slack_in_the_order_sent() {
    let fake = FakeBackend::default();
    fake.state.lock().unwrap().add_star_delay = Some(Duration::from_secs(1));
    let (store, events, mut rx) = fake_core_parts();
    let mut core = Core::new(
        fake.clone(),
        store,
        TeamId::from("T1"),
        events,
        test_media_tx(),
    )
    .await;
    for command in [
        ChannelCommand::SetStarred {
            channel: c1(),
            starred: true,
        },
        ChannelCommand::SetStarred {
            channel: c1(),
            starred: false,
        },
        ChannelCommand::MoveChannel {
            channel: c1(),
            from: None,
            to: Some("S_WORK".to_owned()),
        },
    ] {
        core.handle(Command::Channel(command)).await;
    }
    let mut seen = Vec::new();
    while seen.len() < 5 {
        match next(&mut rx).await {
            Event::SidebarChanged => seen.push("sections"),
            Event::StarSettled { channel, starred } => {
                assert_eq!(channel, c1());
                seen.push(if starred { "starred" } else { "unstarred" });
            }
            _ => {}
        }
    }
    assert_eq!(
        seen,
        ["sections", "starred", "sections", "unstarred", "sections"]
    );
    assert_eq!(fake.starred(), vec![(c1(), true), (c1(), false)]);
    assert_eq!(fake.section_moves().len(), 1);
}

#[tokio::test]
async fn create_section_with_channel_moves_the_channel_into_it() {
    let fake = FakeBackend::default();
    let (store, events, mut rx) = fake_core_parts();
    store
        .lock()
        .unwrap()
        .replace_sections(&TeamId::from("T1"), &base_sections())
        .unwrap();
    let mut core = Core::new(
        fake.clone(),
        Arc::clone(&store),
        TeamId::from("T1"),
        events,
        test_media_tx(),
    )
    .await;

    core.handle(Command::Channel(ChannelCommand::CreateSectionWithChannel {
        name: "Quiet".into(),
        channel: c1(),
    }))
    .await;

    assert_eq!(next(&mut rx).await, Event::SidebarChanged);
    // The channel sat in "Priority": the move carries a remove beside the insert.
    assert_eq!(
        fake.section_moves(),
        vec![(
            Some(("LNEW".to_owned(), c1())),
            Some(("L2".to_owned(), c1()))
        )]
    );
    let sections = store.lock().unwrap().sections(&TeamId::from("T1")).unwrap();
    let fresh = sections
        .iter()
        .find(|section| section.id == "LNEW")
        .unwrap();
    assert_eq!(fresh.channel_ids, vec![c1()]);
}

#[tokio::test]
async fn fetch_latest_history_stores_one_page_without_marking_read() {
    let fake = FakeBackend::with_history(1..=60);
    let (store, events, mut rx) = fake_core_parts();
    let mut core = Core::new(
        fake.clone(),
        Arc::clone(&store),
        TeamId::from("T1"),
        events,
        test_media_tx(),
    )
    .await;

    core.handle(Command::Channel(ChannelCommand::FetchLatestHistory(c1())))
        .await;

    assert_eq!(next(&mut rx).await, Event::StoreChanged { channel: c1() });
    let state = fake.state.lock().unwrap();
    assert_eq!(state.recent_calls, vec![(c1(), 50)]);
    assert!(state.mark_calls.is_empty());
    assert!(state.calls.is_empty(), "no multi-page backfill walk");
    drop(state);

    let stored = store
        .lock()
        .unwrap()
        .channel_history(&TeamId::from("T1"), &c1(), None, 100)
        .unwrap();
    assert_eq!(stored.len(), 50);
}

#[tokio::test]
async fn fetch_history_until_outcomes_detached_window_and_newer_paging_have_no_hole() {
    // 20 messages spaced 100s apart (PAGE = 2 -> 10 pages total); channel created at msg-0.
    let all: Vec<Message> = (0..20_i64)
        .map(|i| Message {
            ts: Ts::from(format!("{}.000100", 1_700_000_000 + i * 100)),
            text: format!("msg-{i}"),
            ..Default::default()
        })
        .collect();
    let created = 1_700_000_000_i64;

    #[derive(Clone, Copy)]
    enum Expect {
        ContiguousReached,
        DetachedReached { target_ix: usize },
        DetachedStart { first_ix: usize },
        Failed,
    }

    // (case, since, inject_error, expect)
    let cases = [
        (
            "contiguous walk within 5 pages reaches target in SQLite",
            1_700_001_400, // msg-14 (2 pages back)
            None,
            Expect::ContiguousReached,
        ),
        (
            "far-back target beyond 5 pages returns detached window with no SQLite hole",
            1_700_000_200, // msg-2 (8 pages back)
            None,
            Expect::DetachedReached { target_ix: 2 },
        ),
        (
            "Jump::Beginning (since=0) beyond 5 pages anchors at channel creation with Start",
            0,
            None,
            Expect::DetachedStart { first_ix: 0 },
        ),
        (
            "since before channel creation anchors at channel creation with Start",
            created - 50_000,
            None,
            Expect::DetachedStart { first_ix: 0 },
        ),
        (
            "backend error emits Failed outcome",
            1_700_000_200,
            Some("channel_not_found"),
            Expect::Failed,
        ),
    ];

    for (case, since, inject_error, expect) in cases {
        let fake = FakeBackend::default();
        fake.set_channel_history(c1(), all.clone());
        if let Some(code) = inject_error {
            fake.state
                .lock()
                .unwrap()
                .history_errors
                .insert(c1(), FakeHistoryError::Slack(code.to_owned()));
        }
        let (store, events, mut rx) = fake_core_parts();
        {
            let mut s = store.lock().unwrap();
            s.upsert_conversation(
                &TeamId::from("T1"),
                &Conversation {
                    id: c1(),
                    created: Some(created),
                    ..Default::default()
                },
            )
            .unwrap();
            s.upsert_history_page(&TeamId::from("T1"), &c1(), &all[18..20], 1_700_005_000)
                .unwrap();
        }
        let mut core = Core::new(
            fake,
            Arc::clone(&store),
            TeamId::from("T1"),
            events,
            test_media_tx(),
        )
        .await;

        core.handle(Command::Channel(ChannelCommand::FetchHistoryUntil {
            channel: c1(),
            since,
        }))
        .await;

        let ev = loop {
            let ev = next(&mut rx).await;
            if matches!(ev, Event::HistoryRangeLoaded { .. }) {
                break ev;
            }
        };
        let Event::HistoryRangeLoaded {
            channel,
            since: ev_since,
            outcome,
            detached,
        } = ev
        else {
            unreachable!();
        };
        assert_eq!(channel, c1(), "{case}");
        assert_eq!(ev_since, since, "{case}");
        // Completed jump task must remove its `history_jumps` entry.
        tokio::task::yield_now().await;
        assert!(
            core.history_jumps.lock().unwrap().is_empty(),
            "{case}: completed jump must be removed from history_jumps"
        );

        let stored: Vec<Ts> = store
            .lock()
            .unwrap()
            .channel_history(&TeamId::from("T1"), &c1(), None, 100)
            .unwrap()
            .into_iter()
            .map(|r| r.message.ts)
            .collect();

        match expect {
            Expect::ContiguousReached => {
                assert_eq!(outcome, HistoryRangeOutcome::Reached, "{case}");
                assert!(
                    detached.is_none(),
                    "{case}: contiguous walk is not detached"
                );
                assert_eq!(
                    stored,
                    all[14..20].iter().map(|m| m.ts.clone()).collect::<Vec<_>>(),
                    "{case}: SQLite holds contiguous pages"
                );
            }
            Expect::DetachedReached { target_ix } => {
                assert_eq!(outcome, HistoryRangeOutcome::Reached, "{case}");
                // SQLite holds ONLY the tail + 5 contiguous pages (msg-8..msg-19) — never a hole!
                assert_eq!(
                    stored,
                    all[8..20].iter().map(|m| m.ts.clone()).collect::<Vec<_>>(),
                    "{case}: SQLite must NOT contain a disconnected far-back island"
                );
                let mut window = detached.expect("{case}: must return detached window");
                assert!(
                    window.iter().any(|m| m.ts == all[target_ix].ts),
                    "{case}: detached window must contain target"
                );
                // Page NEWER via `FetchHistoryAfter` until meeting SQLite's contiguous tail (`msg-8`),
                // proving EVERY message between target and tail is reachable in order with zero holes,
                // and that the connecting page persists contiguously and reports `connected_to_store`.
                let mut saw_connected = None;
                while window.last().unwrap().ts < stored[0] {
                    let after = window.last().unwrap().ts.clone();
                    core.handle(Command::Channel(ChannelCommand::FetchHistoryAfter {
                        channel: c1(),
                        after: after.clone(),
                        generation: 7,
                    }))
                    .await;
                    let Event::HistoryNewerLoaded {
                        generation,
                        messages,
                        connected_to_store,
                        error,
                        ..
                    } = next(&mut rx).await
                    else {
                        panic!("{case}: expected HistoryNewerLoaded");
                    };
                    assert_eq!(generation, 7, "{case}: generation must echo");
                    assert!(error.is_none(), "{case}: unexpected error {error:?}");
                    assert!(!messages.is_empty(), "{case}: newer page must advance");
                    if connected_to_store.is_some() {
                        saw_connected = connected_to_store;
                    }
                    window.extend(messages);
                }
                assert!(
                    saw_connected.is_some(),
                    "{case}: reaching SQLite floor must report connected_to_store"
                );
                // Verify SQLite remained one contiguous run after connecting page persisted.
                let stored_after_connect: Vec<Ts> = store
                    .lock()
                    .unwrap()
                    .channel_history(&TeamId::from("T1"), &c1(), None, 100)
                    .unwrap()
                    .into_iter()
                    .map(|r| r.message.ts)
                    .collect();
                let start_idx = all
                    .iter()
                    .position(|m| m.ts == stored_after_connect[0])
                    .expect("first stored row in all");
                assert_eq!(
                    stored_after_connect,
                    all[start_idx..20]
                        .iter()
                        .map(|m| m.ts.clone())
                        .collect::<Vec<_>>(),
                    "{case}: SQLite must remain one contiguous run after connecting page"
                );
                // Page OLDER from window's top (`msg-1`) via `FetchHistoryBefore` to reach `msg-0`.
                let before = window[0].ts.clone();
                core.handle(Command::Channel(ChannelCommand::FetchHistoryBefore {
                    channel: c1(),
                    before,
                    generation: 7,
                }))
                .await;
                let Event::HistoryOlderLoaded {
                    generation,
                    messages: older,
                    error,
                    ..
                } = next(&mut rx).await
                else {
                    panic!("{case}: expected HistoryOlderLoaded");
                };
                assert_eq!(generation, 7);
                assert!(error.is_none());
                let mut full: Vec<Ts> = older.into_iter().map(|m| m.ts).collect();
                full.extend(window.into_iter().map(|m| m.ts));
                let cut = full.last().unwrap().clone();
                full.extend(stored.into_iter().filter(|ts| *ts > cut));
                assert_eq!(
                    full,
                    all[0..20].iter().map(|m| m.ts.clone()).collect::<Vec<_>>(),
                    "{case}: scrolling older and newer from detached window reaches every message in order with no hole"
                );

                // Second jump from a Remote window (e.g. Beginning, since=0) must seed from
                // SQLite's own oldest contiguous row and keep SQLite one contiguous run.
                core.handle(Command::Channel(ChannelCommand::FetchHistoryUntil {
                    channel: c1(),
                    since: 0,
                }))
                .await;
                let _ = loop {
                    let ev = next(&mut rx).await;
                    if matches!(ev, Event::HistoryRangeLoaded { .. }) {
                        break ev;
                    }
                };
                let stored_after_second: Vec<Ts> = store
                    .lock()
                    .unwrap()
                    .channel_history(&TeamId::from("T1"), &c1(), None, 100)
                    .unwrap()
                    .into_iter()
                    .map(|r| r.message.ts)
                    .collect();
                let start2 = all
                    .iter()
                    .position(|m| m.ts == stored_after_second[0])
                    .expect("first stored row in all");
                assert_eq!(
                    stored_after_second,
                    all[start2..20]
                        .iter()
                        .map(|m| m.ts.clone())
                        .collect::<Vec<_>>(),
                    "{case}: second jump must keep SQLite strictly contiguous with zero islands"
                );
            }
            Expect::DetachedStart { first_ix } => {
                assert_eq!(outcome, HistoryRangeOutcome::Start, "{case}");
                let window = detached.expect("{case}: anchored window at channel creation");
                assert_eq!(
                    window[0].ts, all[first_ix].ts,
                    "{case}: must anchor at channel creation"
                );
            }
            Expect::Failed => {
                assert!(
                    matches!(
                        outcome,
                        HistoryRangeOutcome::Failed {
                            ref message,
                            network: false,
                        } if message.contains("channel_not_found")
                    ),
                    "{case}: expected non-network Failed outcome, got {outcome:?}"
                );
                assert!(detached.is_none(), "{case}");
            }
        }
    }
}

#[tokio::test]
async fn fetch_history_until_abort_stops_spending_requests() {
    let all: Vec<Message> = (0..20_i64)
        .map(|i| Message {
            ts: Ts::from(format!("{}.000100", 1_700_000_000 + i * 100)),
            text: format!("msg-{i}"),
            ..Default::default()
        })
        .collect();
    for (case, cancel_via_close) in [
        ("CancelHistoryJump aborts in-flight jump", false),
        ("CloseConversation aborts in-flight jump", true),
    ] {
        let gate = Arc::new(tokio::sync::Notify::new());
        let entered = Arc::new(tokio::sync::Notify::new());
        let (dropped_tx, dropped_rx) = tokio::sync::oneshot::channel();
        let fake = FakeBackend::default();
        fake.set_channel_history(c1(), all.clone());
        {
            let mut st = fake.state.lock().unwrap();
            st.history_page_gate = Some(Arc::clone(&gate));
            st.history_page_entered_notify = Some(Arc::clone(&entered));
            st.history_page_dropped = Some(dropped_tx);
        }
        let (store, events, _rx) = fake_core_parts();
        store
            .lock()
            .unwrap()
            .upsert_history_page(&TeamId::from("T1"), &c1(), &all[18..20], 1_700_005_000)
            .unwrap();
        let mut core = Core::new(
            fake.clone(),
            Arc::clone(&store),
            TeamId::from("T1"),
            events,
            test_media_tx(),
        )
        .await;

        let entered_fut = entered.notified();
        tokio::pin!(entered_fut);
        entered_fut.as_mut().enable();
        core.handle(Command::Channel(ChannelCommand::FetchHistoryUntil {
            channel: c1(),
            since: 1_700_000_200,
        }))
        .await;
        // Wait deterministically for the spawned jump to enter page 1 and park on the gate.
        tokio::time::timeout(Duration::from_secs(2), entered_fut)
            .await
            .expect("jump must enter page 1");
        assert_eq!(
            fake.state.lock().unwrap().history_page_entered,
            1,
            "{case}: jump must have entered page 1"
        );
        // Cancel before releasing the gate and await the positive drop signal of the aborted task.
        if cancel_via_close {
            core.handle(Command::Channel(ChannelCommand::CloseConversation(c1())))
                .await;
        } else {
            core.handle(Command::Channel(ChannelCommand::CancelHistoryJump(c1())))
                .await;
        }
        tokio::time::timeout(Duration::from_secs(2), dropped_rx)
            .await
            .expect("aborted jump future must drop")
            .expect("drop signal must fire");
        fake.state.lock().unwrap().history_page_gate = None;
        gate.notify_waiters();

        let state = fake.state.lock().unwrap();
        assert_eq!(
            state.calls.len(),
            0,
            "{case}: aborted jump must not complete page 1 or request pages 2..5"
        );
        assert!(
            core.history_jumps.lock().unwrap().is_empty(),
            "{case}: cancelled jump entry must be removed"
        );
    }

    // Closing `core.tasks` (`shutdown`) causes `tasks.spawn` to return `None` and drop the
    // future synchronously; `fetch_history_until` must have released `history_jumps` before
    // spawning so `HistoryJumpGuard::drop` does not deadlock on the same std::sync::Mutex.
    let fake = FakeBackend::default();
    let (store, events, _rx) = fake_core_parts();
    let mut core = Core::new(fake, store, TeamId::from("T1"), events, test_media_tx()).await;
    core.shutdown().await;
    tokio::time::timeout(
        Duration::from_secs(2),
        core.handle(Command::Channel(ChannelCommand::FetchHistoryUntil {
            channel: c1(),
            since: 0,
        })),
    )
    .await
    .expect("fetch_history_until after shutdown must not deadlock");
    assert!(
        core.history_jumps.lock().unwrap().is_empty(),
        "failed spawn after shutdown must leave history_jumps empty"
    );
}

#[tokio::test]
async fn contiguous_floor_blocks_islands_tombstones_and_offline_gaps_across_core_paging() {
    let base = 1_700_000_000_i64;
    let mk = |i: i64| Message {
        ts: Ts::from(format!("{}.000100", base + i * 10)),
        user: Some(UserId::from("U1")),
        text: format!("msg-{i}"),
        ..Default::default()
    };
    let all: Vec<Message> = (0..12_i64).map(mk).collect();

    enum Setup {
        ThreadRootIsland,
        StrayTombstone,
        OfflineGap,
    }
    let cases = [
        ("old thread root island", Setup::ThreadRootIsland),
        ("stray tombstone below tail", Setup::StrayTombstone),
        ("offline gap between tail pages", Setup::OfflineGap),
    ];

    for (label, setup) in cases {
        let fake = FakeBackend::default();
        fake.set_channel_history(c1(), all.clone());
        let (store, events, mut rx) = fake_core_parts();
        {
            let mut s = store.lock().unwrap();
            match setup {
                Setup::ThreadRootIsland => {
                    // Old thread root at index 0, then live tail at 9..12 -> F = all[9].ts.
                    s.upsert_replies_page(&TeamId::from("T1"), &c1(), &all[0..1], base + 100)
                        .unwrap();
                    s.upsert_history_page(&TeamId::from("T1"), &c1(), &all[9..12], base + 500)
                        .unwrap();
                }
                Setup::StrayTombstone => {
                    s.record_deletion(
                        &TeamId::from("T1"),
                        &c1(),
                        &all[0].ts,
                        Some(&Ts::from(format!("{}.000200", base + 5))),
                        None,
                    )
                    .unwrap();
                    s.upsert_history_page(&TeamId::from("T1"), &c1(), &all[9..12], base + 500)
                        .unwrap();
                }
                Setup::OfflineGap => {
                    s.upsert_history_page(&TeamId::from("T1"), &c1(), &all[0..2], base + 100)
                        .unwrap();
                    s.upsert_history_page(&TeamId::from("T1"), &c1(), &all[9..12], base + 500)
                        .unwrap();
                }
            }
            assert_eq!(
                s.history_floor(&TeamId::from("T1"), &c1()).unwrap(),
                Some(all[9].ts.clone()),
                "{label}: floor must be all[9].ts"
            );
        }
        let mut core = Core::new(
            fake.clone(),
            Arc::clone(&store),
            TeamId::from("T1"),
            events,
            test_media_tx(),
        )
        .await;

        // 1. FetchHistoryAfter from a remote window reaching index 0..3 MUST NOT report
        //    `connected_to_store` on the island/tombstone/old-gap below F=9.
        core.handle(Command::Channel(ChannelCommand::FetchHistoryAfter {
            channel: c1(),
            after: Ts::from(format!("{}.000000", base - 10)),
            generation: 1,
        }))
        .await;
        let ev = next(&mut rx).await;
        match ev {
            Event::HistoryNewerLoaded {
                connected_to_store, ..
            } => {
                assert_eq!(
                    connected_to_store, None,
                    "{label}: FetchHistoryAfter reaching island below F must NOT connect to store"
                );
            }
            other => panic!("{label}: expected HistoryNewerLoaded, got {other:?}"),
        }

        // 2. FetchHistoryUntil targeting index 5 (between F=9 and island=0) MUST NOT hit the
        //    `Reached` shortcut — must fetch from Slack starting at F=9 and persist 3..9.
        let calls_before = fake.state.lock().unwrap().calls.len();
        core.handle(Command::Channel(ChannelCommand::FetchHistoryUntil {
            channel: c1(),
            since: base + 5 * 10,
        }))
        .await;
        let ev = next(&mut rx).await;
        match ev {
            Event::HistoryRangeLoaded {
                outcome, detached, ..
            } => {
                assert_eq!(outcome, HistoryRangeOutcome::Reached, "{label}");
                assert!(detached.is_none(), "{label}");
            }
            other => panic!("{label}: expected HistoryRangeLoaded, got {other:?}"),
        }
        assert!(
            fake.state.lock().unwrap().calls.len() > calls_before,
            "{label}: jump target between F and island must fetch from Slack, not shortcut"
        );
        {
            let s = store.lock().unwrap();
            let floor = s.history_floor(&TeamId::from("T1"), &c1()).unwrap();
            assert!(
                floor.as_ref().is_some_and(|f| f <= &all[5].ts),
                "{label}: contiguous walk must lower F to cover target 5, got {floor:?}"
            );
            let contiguous = s
                .contiguous_channel_history(&TeamId::from("T1"), &c1(), None, 100)
                .unwrap();
            let got: Vec<Ts> = contiguous.iter().map(|r| r.message.ts.clone()).collect();
            let expected: Vec<Ts> = all[5..12].iter().map(|m| m.ts.clone()).collect();
            assert_eq!(
                got, expected,
                "{label}: every message from new floor 5..12 must be present and in order"
            );
        }

        // 3. Attached `FetchHistoryBefore` (`generation = 0`) steps down from current floor 5
        //    page-by-page (`PAGE = 2`: [3,4], [1,2], [0]) until `hit_start`, lowering F to 0.
        let mut cursor_floor = all[5].ts.clone();
        loop {
            core.handle(Command::Channel(ChannelCommand::FetchHistoryBefore {
                channel: c1(),
                before: cursor_floor.clone(),
                generation: 0,
            }))
            .await;
            let ev = next(&mut rx).await;
            match ev {
                Event::HistoryOlderLoaded {
                    generation,
                    messages,
                    hit_start,
                    ..
                } => {
                    assert_eq!(generation, 0, "{label}");
                    if let Some(first) = messages.first() {
                        assert!(first.ts < cursor_floor, "{label}");
                        cursor_floor = first.ts.clone();
                    }
                    if hit_start {
                        break;
                    }
                }
                other => panic!("{label}: expected HistoryOlderLoaded, got {other:?}"),
            }
        }
        let final_hist: Vec<Ts> = store
            .lock()
            .unwrap()
            .contiguous_channel_history(&TeamId::from("T1"), &c1(), None, 100)
            .unwrap()
            .into_iter()
            .map(|r| r.message.ts)
            .collect();
        let all_tss: Vec<Ts> = all.iter().map(|m| m.ts.clone()).collect();
        assert_eq!(
            final_hist, all_tss,
            "{label}: full transcript 0..12 must be contiguous and in order"
        );
    }
}

#[tokio::test]
async fn hydrate_and_rtm_maintain_self_usergroups_through_real_events() {
    let fake = FakeBackend::default();
    fake.state.lock().unwrap().user_boot_override = Some(UserBoot {
        self_user: Some(User {
            id: UserId::from("U0ME"),
            name: "me".into(),
            ..Default::default()
        }),
        subteams: Some(crate::api::UserBootSubteams {
            self_ids: vec![crate::types::UsergroupId::from("S0BOOT")],
        }),
        ..Default::default()
    });
    let (store, events, mut rx) = fake_core_parts();
    let mut core = Core::new(
        fake.clone(),
        Arc::clone(&store),
        TeamId::from("T1"),
        events,
        test_media_tx(),
    )
    .await;

    core.hydrate().await;
    let mut boot_self_groups = None;
    while let Ok(ev) = rx.try_recv() {
        if let Event::SelfUsergroups(ids) = ev {
            boot_self_groups = Some(ids);
        }
    }
    assert_eq!(
        boot_self_groups,
        Some(vec![crate::types::UsergroupId::from("S0BOOT")]),
        "hydrate must emit Event::SelfUsergroups from client.userBoot subteams.self"
    );

    // Rehydrating with `subteams: Some(empty)` (user removed from all usergroups) must emit
    // `Event::SelfUsergroups(vec![])` so stale groups are cleared.
    fake.state.lock().unwrap().user_boot_override = Some(UserBoot {
        self_user: Some(User {
            id: UserId::from("U0ME"),
            name: "me".into(),
            ..Default::default()
        }),
        subteams: Some(crate::api::UserBootSubteams {
            self_ids: Vec::new(),
        }),
        ..Default::default()
    });
    core.hydrate().await;
    let mut empty_boot_groups = None;
    while let Ok(ev) = rx.try_recv() {
        if let Event::SelfUsergroups(ids) = ev {
            empty_boot_groups = Some(ids);
        }
    }
    assert_eq!(
        empty_boot_groups,
        Some(Vec::new()),
        "rehydrate with present-but-empty subteams must emit Event::SelfUsergroups([])"
    );

    // Rehydrating when `subteams` is absent (`None`) must not emit `Event::SelfUsergroups`.
    fake.state.lock().unwrap().user_boot_override = Some(UserBoot {
        self_user: Some(User {
            id: UserId::from("U0ME"),
            name: "me".into(),
            ..Default::default()
        }),
        subteams: None,
        ..Default::default()
    });
    core.hydrate().await;
    let mut absent_boot_groups = None;
    while let Ok(ev) = rx.try_recv() {
        if let Event::SelfUsergroups(ids) = ev {
            absent_boot_groups = Some(ids);
        }
    }
    assert_eq!(
        absent_boot_groups, None,
        "rehydrate without subteams field must not overwrite self usergroups"
    );

    core.on_rtm(RtmEvent::Event(SlackEvent::SubteamSelfAdded(
        crate::types::event::SubteamSelfEvent {
            subteam_id: crate::types::UsergroupId::from("S0ADDED"),
        },
    )))
    .await;
    let added_ev = loop {
        let ev = next(&mut rx).await;
        if matches!(ev, Event::SelfUsergroupChanged { .. }) {
            break ev;
        }
    };
    assert_eq!(
        added_ev,
        Event::SelfUsergroupChanged {
            usergroup: crate::types::UsergroupId::from("S0ADDED"),
            added: true,
        }
    );

    core.on_rtm(RtmEvent::Event(SlackEvent::SubteamSelfRemoved(
        crate::types::event::SubteamSelfEvent {
            subteam_id: crate::types::UsergroupId::from("S0BOOT"),
        },
    )))
    .await;
    let removed_ev = loop {
        let ev = next(&mut rx).await;
        if matches!(ev, Event::SelfUsergroupChanged { .. }) {
            break ev;
        }
    };
    assert_eq!(
        removed_ev,
        Event::SelfUsergroupChanged {
            usergroup: crate::types::UsergroupId::from("S0BOOT"),
            added: false,
        }
    );
}

#[tokio::test]
async fn offline_queue_buffers_and_flushes_on_reconnect() {
    let fake = FakeBackend::default();
    let (store, events, mut rx) = fake_core_parts();
    let mut core = Core::new(
        fake.clone(),
        Arc::clone(&store),
        TeamId::from("T1"),
        events,
        test_media_tx(),
    )
    .await;

    // Drop offline via RTM reconnecting state.
    let reconnecting = ConnectionState::Reconnecting {
        attempt: 1,
        delay: Duration::from_secs(2),
        reason: "network down".into(),
    };
    core.on_rtm(RtmEvent::State(reconnecting.clone())).await;
    assert_eq!(next(&mut rx).await, Event::Connection(reconnecting));

    // Queue a message, reaction (V13 outbox), and read-mark (offline_queue) while offline.
    core.handle(Command::Messaging(MessagingCommand::SendMessage {
        channel: c1(),
        content: MessageContent::plain("first offline"),
        thread_ts: None,
        broadcast: false,
    }))
    .await;
    match next(&mut rx).await {
        Event::OutboxUpdated(items) => {
            assert_eq!(items.len(), 1);
            assert_eq!(items[0].kind, crate::store::OutboxKind::Message);
            assert_eq!(items[0].status, crate::store::OutboxStatus::Pending);
        }
        other => panic!("expected OutboxUpdated(1), got {other:?}"),
    }

    core.handle(Command::Messaging(MessagingCommand::AddReaction {
        channel: c1(),
        ts: Ts::from("100.0"),
        name: "thumbsup".into(),
    }))
    .await;
    match next(&mut rx).await {
        Event::OutboxUpdated(items) => {
            assert_eq!(items.len(), 2);
            assert_eq!(items[1].kind, crate::store::OutboxKind::ReactionAdd);
        }
        other => panic!("expected OutboxUpdated(2), got {other:?}"),
    }

    core.handle(Command::Messaging(MessagingCommand::MarkRead {
        channel: c1(),
        ts: Ts::from("100.0"),
    }))
    .await;
    assert_eq!(next(&mut rx).await, Event::OfflineQueueChanged(1));

    // Nothing should have hit the backend yet.
    {
        let state = fake.state.lock().unwrap();
        assert!(state.posted_messages.is_empty());
        assert!(state.reaction_adds.is_empty());
        assert!(state.mark_calls.is_empty());
    }

    // Reconnect: both queues drain in FIFO order and outbox empties.
    let connected = ConnectionState::Connected {
        fast_reconnect: false,
    };
    core.on_rtm(RtmEvent::State(connected.clone())).await;
    assert_eq!(next(&mut rx).await, Event::OfflineQueueChanged(0));
    assert_eq!(next(&mut rx).await, Event::Connection(connected));
    // Wait for the spawned SendMessage (`StoreChanged`), `MarkRead` (`AuthExpired`),
    // and final empty `OutboxUpdated([])`.
    let mut saw_store_changed = false;
    let mut saw_auth_expired = false;
    let mut saw_empty_outbox = false;
    for _ in 0..16 {
        match next(&mut rx).await {
            Event::StoreChanged { channel } if channel == c1() => saw_store_changed = true,
            Event::AuthExpired(code) if code == "invalid_auth" => saw_auth_expired = true,
            Event::OutboxUpdated(items) if items.is_empty() => saw_empty_outbox = true,
            _ => {}
        }
        if saw_store_changed && saw_auth_expired && saw_empty_outbox {
            break;
        }
    }
    assert!(saw_store_changed);
    assert!(saw_auth_expired);
    assert!(saw_empty_outbox);
    wait_until("offline flush tasks complete", || {
        let state = fake.state.lock().unwrap();
        state.posted_messages.len() == 1
            && state.reaction_adds.len() == 1
            && state.mark_calls.len() == 1
    })
    .await;

    let state = fake.state.lock().unwrap();
    assert_eq!(
        state.posted_messages,
        vec![(c1(), "first offline".to_owned())]
    );
    assert_eq!(
        state.reaction_adds,
        vec![(c1(), Ts::from("100.0"), "thumbsup".to_owned())]
    );
    assert_eq!(state.mark_calls, vec![(c1(), Ts::from("100.0"))]);
}

#[tokio::test]
async fn offline_queue_persists_across_restart_and_retries_or_discards() {
    let fake = FakeBackend::default();
    fake.state.lock().unwrap().post_message_error = Some(FakeSendError::Slack("not_in_channel"));
    let (store, events, mut rx) = fake_core_parts();
    let mut core = Core::new(
        fake.clone(),
        Arc::clone(&store),
        TeamId::from("T1"),
        events,
        test_media_tx(),
    )
    .await;

    let offline = ConnectionState::Disconnected {
        reason: "offline".into(),
    };
    core.on_rtm(RtmEvent::State(offline.clone())).await;
    assert_eq!(next(&mut rx).await, Event::Connection(offline));

    core.handle(Command::Messaging(MessagingCommand::SendMessage {
        channel: c1(),
        content: MessageContent::plain("survives restart"),
        thread_ts: None,
        broadcast: false,
    }))
    .await;
    let outbox_id = match next(&mut rx).await {
        Event::OutboxUpdated(items) => {
            assert_eq!(items.len(), 1);
            items[0].id
        }
        other => panic!("expected OutboxUpdated, got {other:?}"),
    };

    // Simulate app restart sharing the same SQLite store.
    drop(core);
    let (tx2, mut rx2) = mpsc::unbounded();
    let mut core2 = Core::new(
        fake.clone(),
        Arc::clone(&store),
        TeamId::from("T1"),
        Emitter(tx2),
        test_media_tx(),
    )
    .await;
    // Core::new announces the restored persisted outbox immediately.
    match next(&mut rx2).await {
        Event::OutboxUpdated(items) => {
            assert_eq!(items.len(), 1);
            assert_eq!(items[0].id, outbox_id);
            assert_eq!(items[0].status, crate::store::OutboxStatus::Pending);
        }
        other => panic!("expected initial OutboxUpdated on restart, got {other:?}"),
    }

    // Reconnect while post_message is still failing -> marks outbox item `failed` and keeps row.
    let connected = ConnectionState::Connected {
        fast_reconnect: false,
    };
    core2.on_rtm(RtmEvent::State(connected.clone())).await;
    assert_eq!(next(&mut rx2).await, Event::Connection(connected));
    let mut failed_item = None;
    for _ in 0..8 {
        if let Event::OutboxUpdated(items) = next(&mut rx2).await
            && let Some(item) = items
                .into_iter()
                .find(|i| i.id == outbox_id && i.status == crate::store::OutboxStatus::Failed)
        {
            failed_item = Some(item);
            break;
        }
    }
    let failed = failed_item.expect("expected outbox item to transition to Failed");
    assert_eq!(failed.attempts, 1);
    assert!(
        failed
            .last_error
            .as_deref()
            .unwrap_or("")
            .contains("not_in_channel")
    );
    assert_eq!(
        store
            .lock()
            .unwrap()
            .list_outbox(&TeamId::from("T1"))
            .unwrap()
            .len(),
        1
    );

    // Now backend recovers -> RetryOutboxItem succeeds and removes the SQLite row.
    fake.state.lock().unwrap().post_message_error = None;
    core2
        .handle(Command::Messaging(MessagingCommand::RetryOutboxItem(
            outbox_id,
        )))
        .await;
    wait_until("outbox row removed after retry", || {
        store
            .lock()
            .unwrap()
            .list_outbox(&TeamId::from("T1"))
            .unwrap()
            .is_empty()
    })
    .await;
    assert_eq!(
        fake.state.lock().unwrap().posted_messages,
        vec![(c1(), "survives restart".to_owned())]
    );
}

/// Poll `pred` until true (5ms cadence, 2s ceiling) to avoid flaky fixed sleeps on busy CI runners.
async fn wait_until(what: &str, mut pred: impl FnMut() -> bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        if pred() {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for: {what}"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

#[tokio::test(start_paused = true)]
async fn hydrate_prefetches_unread_dms_before_channels_and_skips_up_to_date_store() {
    use crate::api::ConversationCounts;
    use crate::types::Attachment;

    let fake = FakeBackend::default();
    let ims = vec![
        // DM1 is already up-to-date in local SQLite (`latest == 50.0`).
        ConversationCounts {
            id: ChannelId::from("D_UPTODATE"),
            latest: Some(Ts::from("50.0")),
            dm_count: 1,
            has_unreads: true,
            ..Default::default()
        },
        // DM2 has 2 mentions (highest priority DM).
        ConversationCounts {
            id: ChannelId::from("D_HOT"),
            latest: Some(Ts::from("40.0")),
            dm_count: 2,
            has_unreads: true,
            ..Default::default()
        },
        // DM3 has 1 mention (second priority DM).
        ConversationCounts {
            id: ChannelId::from("D_WARM"),
            latest: Some(Ts::from("30.0")),
            dm_count: 1,
            has_unreads: true,
            ..Default::default()
        },
    ];

    let mut channels = Vec::new();
    // Mentioned channel must precede plain channels.
    channels.push(ConversationCounts {
        id: ChannelId::from("C_MENTION"),
        latest: Some(Ts::from("10.0")),
        mention_count: 3,
        has_unreads: true,
        ..Default::default()
    });
    // 25 plain unread channels with ascending timestamps -> total unread = 29 (>25 cap).
    // Plain channels C_PLAIN_25 down to C_PLAIN_05 should be in the top 25, while the oldest 4
    // (C_PLAIN_01..=04) are truncated by the 25-item cap.
    for i in 1..=25u32 {
        channels.push(ConversationCounts {
            id: ChannelId::from(format!("C_PLAIN_{i:02}")),
            latest: Some(Ts::from(format!("{:04}.0", i))),
            has_unreads: true,
            ..Default::default()
        });
    }
    fake.set_counts(ClientCounts {
        ims,
        channels,
        ..Default::default()
    });
    // Put a message with an unfurl in D_HOT so prefetch also triggers unfurl resolution.
    {
        let mut state = fake.state.lock().unwrap();
        state.history.push(Message {
            ts: Ts::from("99.0"),
            text: "fresh unread".into(),
            ..Default::default()
        });
        state.recent_by_channel.insert(
            ChannelId::from("D_HOT"),
            vec![Message {
                ts: Ts::from("40.0"),
                text: "dm with unfurl".into(),
                attachments: vec![Attachment {
                    is_msg_unfurl: true,
                    channel_id: Some(ChannelId::from("CEXT_PREF")),
                    ..Default::default()
                }],
                ..Default::default()
            }],
        );
        state.info = Some(Conversation {
            name: Some("foreign-prefetched".into()),
            ..Default::default()
        });
    }

    let (store, events, mut rx) = fake_core_parts();
    // Pre-seed D_UPTODATE with a verified history page up to ts 50.0 so it is skipped.
    store
        .lock()
        .unwrap()
        .upsert_history_page(
            &TeamId::from("T1"),
            &ChannelId::from("D_UPTODATE"),
            &[Message {
                ts: Ts::from("50.0"),
                text: "already stored".into(),
                ..Default::default()
            }],
            0,
        )
        .unwrap();

    let core = Core::new(
        fake.clone(),
        Arc::clone(&store),
        TeamId::from("T1"),
        events,
        test_media_tx(),
    )
    .await;
    core.hydrate().await;

    // Wait until all 24 prefetched channels (25 cap minus 1 skipped up-to-date DM) emit
    // StoreChanged AND the unfurl conversation CEXT_PREF is announced.
    let mut store_changed = Vec::new();
    let mut saw_unfurl = false;
    while store_changed.len() < 24 || !saw_unfurl {
        match next(&mut rx).await {
            Event::StoreChanged { channel } => store_changed.push(channel),
            Event::Conversations(ids) if ids.contains(&ChannelId::from("CEXT_PREF")) => {
                saw_unfurl = true;
            }
            _ => {}
        }
    }

    let fetched: Vec<ChannelId> = fake
        .state
        .lock()
        .unwrap()
        .recent_calls
        .iter()
        .map(|(ch, _)| ch.clone())
        .collect();
    assert_eq!(fetched.len(), 24, "25-cap minus 1 already up-to-date DM");
    assert!(
        !fetched.contains(&ChannelId::from("D_UPTODATE")),
        "up-to-date DM skipped"
    );
    assert_eq!(fetched[0], ChannelId::from("D_HOT"));
    assert_eq!(fetched[1], ChannelId::from("D_WARM"));
    assert_eq!(fetched[2], ChannelId::from("C_MENTION"));
    assert_eq!(fetched[3], ChannelId::from("C_PLAIN_25"));
    assert!(!fetched.contains(&ChannelId::from("C_PLAIN_01")));
    assert!(!fetched.contains(&ChannelId::from("C_PLAIN_04")));
    assert!(saw_unfurl);
}

#[tokio::test(start_paused = true)]
async fn reconnect_refreshes_counts_and_prefetches_missed_messages() {
    use crate::api::ConversationCounts;

    let fake = FakeBackend::with_history(1..=2);
    fake.set_counts(ClientCounts {
        ims: vec![ConversationCounts {
            id: ChannelId::from("D_LAG"),
            latest: Some(Ts::from("20.0")),
            dm_count: 1,
            has_unreads: true,
            ..Default::default()
        }],
        channels: vec![
            ConversationCounts {
                id: ChannelId::from("C_SYNCED"),
                latest: Some(Ts::from("10.0")),
                has_unreads: true,
                ..Default::default()
            },
            ConversationCounts {
                id: ChannelId::from("C_LAG"),
                latest: Some(Ts::from("15.0")),
                has_unreads: true,
                ..Default::default()
            },
        ],
        ..Default::default()
    });
    let (store, events, mut rx) = fake_core_parts();
    // C_SYNCED already has ts 10.0 stored.
    store
        .lock()
        .unwrap()
        .upsert_message(
            &TeamId::from("T1"),
            &ChannelId::from("C_SYNCED"),
            &Message {
                ts: Ts::from("10.0"),
                text: "caught up".into(),
                ..Default::default()
            },
        )
        .unwrap();

    let mut core = Core::new(
        fake.clone(),
        Arc::clone(&store),
        TeamId::from("T1"),
        events,
        test_media_tx(),
    )
    .await;

    // 1st Connected: no reconnect counts refresh yet.
    core.on_rtm(RtmEvent::State(ConnectionState::Connected {
        fast_reconnect: false,
    }))
    .await;
    assert!(matches!(next(&mut rx).await, Event::Connection(_)));
    tokio::task::yield_now().await;
    assert_eq!(fake.counts_calls(), 0);

    // Disconnected -> 2nd Connected: triggers counts() and prefetches lagging channels only.
    core.on_rtm(RtmEvent::State(ConnectionState::Disconnected {
        reason: "sleep".into(),
    }))
    .await;
    assert!(matches!(next(&mut rx).await, Event::Connection(_)));

    core.on_rtm(RtmEvent::State(ConnectionState::Connected {
        fast_reconnect: true,
    }))
    .await;
    assert!(matches!(next(&mut rx).await, Event::Connection(_)));

    let mut saw_counts = false;
    let mut changed = Vec::new();
    while !saw_counts || changed.len() < 2 {
        match next(&mut rx).await {
            Event::Counts(_) => saw_counts = true,
            Event::StoreChanged { channel } => changed.push(channel),
            _ => {}
        }
    }
    assert_eq!(fake.counts_calls(), 1);
    assert_eq!(
        changed,
        vec![ChannelId::from("D_LAG"), ChannelId::from("C_LAG")]
    );
    let fetched: Vec<ChannelId> = fake
        .state
        .lock()
        .unwrap()
        .recent_calls
        .iter()
        .map(|(ch, _)| ch.clone())
        .collect();
    assert!(!fetched.contains(&ChannelId::from("C_SYNCED")));
}

#[tokio::test]
async fn bot_profile_caching_shares_cache_dedups_and_persists_across_paths() {
    let fake = FakeBackend::default();
    {
        let mut state = fake.state.lock().unwrap();
        state.bots.insert(
            BotId::from("B1"),
            BotProfile {
                id: BotId::from("B1"),
                name: "Giphy".into(),
                ..Default::default()
            },
        );
        state.bots.insert(
            BotId::from("B2"),
            BotProfile {
                id: BotId::from("B2"),
                name: "DeployBot".into(),
                ..Default::default()
            },
        );
        state.fail_bots.insert(BotId::from("BFAIL"));
    }
    let (store, events, mut rx) = fake_core_parts();
    store
        .lock()
        .unwrap()
        .upsert_conversation(
            &TeamId::from("T1"),
            &Conversation {
                id: c1(),
                name: Some("general".into()),
                is_channel: true,
                ..Default::default()
            },
        )
        .unwrap();
    let mut core = Core::new(
        fake.clone(),
        Arc::clone(&store),
        TeamId::from("T1"),
        events,
        test_media_tx(),
    )
    .await;

    // 1. RTM Message does NOT block on `bots.info`: StoreChanged + MessagePosted land immediately,
    //    then the background `bots.info` task persists B1 to SQLite, updates the stored message,
    //    and emits StoreChanged + BotProfileLoaded.
    let ev1: SlackEvent = serde_json::from_str(
        r#"{"type":"message","channel":"C1","ts":"1.0","text":"hi","bot_id":"B1"}"#,
    )
    .unwrap();
    core.on_rtm(RtmEvent::Event(ev1)).await;
    assert_eq!(next(&mut rx).await, Event::StoreChanged { channel: c1() });
    assert!(matches!(next(&mut rx).await, Event::MessagePosted { .. }));
    assert_eq!(next(&mut rx).await, Event::StoreChanged { channel: c1() });
    assert!(matches!(
        next(&mut rx).await,
        Event::BotProfileLoaded { bot_id, profile }
            if bot_id == BotId::from("B1") && profile.name == "Giphy"
    ));
    let stored_b1 = store
        .lock()
        .unwrap()
        .message(&TeamId::from("T1"), &c1(), &Ts::from("1.0"))
        .unwrap()
        .unwrap();
    assert_eq!(
        stored_b1
            .message
            .bot_profile
            .as_ref()
            .map(|p| p.name.as_str()),
        Some("Giphy")
    );
    // Persisted in SQLite!
    assert_eq!(
        store
            .lock()
            .unwrap()
            .bot_profiles(&TeamId::from("T1"))
            .unwrap()
            .get(&BotId::from("B1"))
            .map(|p| p.name.as_str()),
        Some("Giphy")
    );

    // 2. ResolveBots(B1) hits memory cache immediately with 0 extra `bots.info` calls.
    core.handle(Command::Workspace(WorkspaceCommand::ResolveBots(vec![
        BotId::from("B1"),
    ])))
    .await;
    assert!(matches!(
        next(&mut rx).await,
        Event::BotProfileLoaded { bot_id, profile }
            if bot_id == BotId::from("B1") && profile.name == "Giphy"
    ));
    assert_eq!(
        fake.state.lock().unwrap().bot_info_calls,
        vec![BotId::from("B1")]
    );

    // 3. ResolveBots(B2) fetches B2 AND populates `core.bots`, so subsequent RTM Changed
    //    attaches B2 from cache synchronously without another `bots.info` call.
    core.handle(Command::Workspace(WorkspaceCommand::ResolveBots(vec![
        BotId::from("B2"),
    ])))
    .await;
    assert!(matches!(
        next(&mut rx).await,
        Event::BotProfileLoaded { bot_id, profile }
            if bot_id == BotId::from("B2") && profile.name == "DeployBot"
    ));
    let ev_changed: SlackEvent = serde_json::from_str(
        r#"{"type":"message","subtype":"message_changed","channel":"C1","event_ts":"2.0",
            "message":{"ts":"1.0","text":"edited","bot_id":"B2"}}"#,
    )
    .unwrap();
    core.on_rtm(RtmEvent::Event(ev_changed)).await;
    assert_eq!(next(&mut rx).await, Event::StoreChanged { channel: c1() });
    let stored_msg = store
        .lock()
        .unwrap()
        .message(&TeamId::from("T1"), &c1(), &Ts::from("1.0"))
        .unwrap()
        .unwrap();
    assert_eq!(
        stored_msg
            .message
            .bot_profile
            .as_ref()
            .map(|p| p.name.as_str()),
        Some("DeployBot")
    );
    assert_eq!(
        fake.state.lock().unwrap().bot_info_calls,
        vec![BotId::from("B1"), BotId::from("B2")]
    );

    // 4. Failed `bots.info` for BFAIL is recorded in `bots_asked` so a second RTM message does NOT retry.
    let ev_fail1: SlackEvent = serde_json::from_str(
        r#"{"type":"message","channel":"C1","ts":"3.0","text":"f1","bot_id":"BFAIL"}"#,
    )
    .unwrap();
    let ev_fail2: SlackEvent = serde_json::from_str(
        r#"{"type":"message","channel":"C1","ts":"4.0","text":"f2","bot_id":"BFAIL"}"#,
    )
    .unwrap();
    core.on_rtm(RtmEvent::Event(ev_fail1)).await;
    assert_eq!(next(&mut rx).await, Event::StoreChanged { channel: c1() });
    assert!(matches!(next(&mut rx).await, Event::MessagePosted { .. }));
    assert!(matches!(next(&mut rx).await, Event::Error(e) if e.contains("bots.info")));

    core.on_rtm(RtmEvent::Event(ev_fail2)).await;
    // No second Event::Error for BFAIL!
    assert_eq!(next(&mut rx).await, Event::StoreChanged { channel: c1() });
    assert!(matches!(next(&mut rx).await, Event::MessagePosted { .. }));
    assert_eq!(
        fake.state
            .lock()
            .unwrap()
            .bot_info_calls
            .iter()
            .filter(|id| **id == BotId::from("BFAIL"))
            .count(),
        1
    );

    // 5. Restarting Core on the same SQLite store preloads B1 & B2 so ResolveBots makes 0 API calls.
    let calls_before = fake.state.lock().unwrap().bot_info_calls.len();
    let (tx2, mut rx2) = mpsc::unbounded();
    let mut core2 = Core::new(
        fake.clone(),
        Arc::clone(&store),
        TeamId::from("T1"),
        Emitter(tx2),
        test_media_tx(),
    )
    .await;
    core2
        .handle(Command::Workspace(WorkspaceCommand::ResolveBots(vec![
            BotId::from("B1"),
            BotId::from("B2"),
        ])))
        .await;
    assert!(
        matches!(next(&mut rx2).await, Event::BotProfileLoaded { bot_id, .. } if bot_id == BotId::from("B1"))
    );
    assert!(
        matches!(next(&mut rx2).await, Event::BotProfileLoaded { bot_id, .. } if bot_id == BotId::from("B2"))
    );
    assert_eq!(
        fake.state.lock().unwrap().bot_info_calls.len(),
        calls_before
    );
}

#[tokio::test]
async fn huddle_commands_and_lifecycle_races() {
    let fake = FakeBackend::default();
    let (store, events, mut rx) = fake_core_parts();
    let mut core = Core::new(
        fake.clone(),
        Arc::clone(&store),
        TeamId::from("T1"),
        events,
        test_media_tx(),
    )
    .await;

    let trace_dir =
        std::env::temp_dir().join(format!("slackless-core-huddle-join-{}", std::process::id()));
    let test_audio = || crate::huddle::HuddleAudioConfig {
        trace_path: Some(trace_dir.join("huddle-last.jsonl")),
        ..Default::default()
    };

    // 1. JoinHuddle error (UnsupportedHuddleBackend) emits SessionChanged(Failed) + Event::Error
    //    and resets `joining`.
    core.handle(Command::Huddle(HuddleCommand::Join {
        channel: c1(),
        audio: test_audio(),
    }))
    .await;
    assert!(matches!(
        next(&mut rx).await,
        Event::Huddle(HuddleEvent::SessionChanged(ref snap))
            if snap.phase == crate::huddle::HuddlePhase::Failed && snap.channel == c1()
    ));
    assert!(matches!(next(&mut rx).await, Event::Error(e) if e.contains("rooms.join")));
    assert!(!core.huddle.lock().unwrap().joining);

    // 2. Concurrent duplicate JoinHuddle to the SAME channel while rooms_join is in-flight only
    //    calls rooms_join once, and LeaveHuddle during in-flight rooms_join prevents activating
    //    the session and emits SessionChanged(Idle).
    let gate = Arc::new(tokio::sync::Notify::new());
    {
        let mut state = fake.state.lock().unwrap();
        state.rooms_join_calls.clear();
        state.rooms_join_gate = Some(Arc::clone(&gate));
        state.rooms_join_response = Some(api::RoomJoinResponse {
            call_id: "R01".into(),
            ..Default::default()
        });
    }
    core.handle(Command::Huddle(HuddleCommand::Join {
        channel: c1(),
        audio: test_audio(),
    }))
    .await;
    // Duplicate JoinHuddle to the same channel is ignored while `joining == true`.
    core.handle(Command::Huddle(HuddleCommand::Join {
        channel: c1(),
        audio: test_audio(),
    }))
    .await;
    tokio::task::yield_now().await;
    assert_eq!(fake.state.lock().unwrap().rooms_join_calls, vec![c1()]);

    // LeaveHuddle cancels the in-flight join before rooms_join returns and emits Idle.
    core.handle(Command::Huddle(HuddleCommand::Leave)).await;
    assert!(matches!(
        next(&mut rx).await,
        Event::Huddle(HuddleEvent::SessionChanged(ref snap))
            if snap.phase == crate::huddle::HuddlePhase::Idle && snap.channel == c1()
    ));
    gate.notify_waiters();
    wait_until("cancelled join clears joining flag", || {
        !core.huddle.lock().unwrap().joining
    })
    .await;
    {
        let slot = core.huddle.lock().unwrap();
        assert!(
            slot.handle.is_none(),
            "cancelled join must not install handle"
        );
        assert!(
            slot.call_id.is_none(),
            "cancelled join must not install call_id"
        );
    }

    // 2b. Joining a DIFFERENT channel while C1's rooms_join is in-flight supersedes C1.
    let gate2 = Arc::new(tokio::sync::Notify::new());
    {
        let mut state = fake.state.lock().unwrap();
        state.rooms_join_calls.clear();
        state.rooms_join_gate = Some(Arc::clone(&gate2));
    }
    core.handle(Command::Huddle(HuddleCommand::Join {
        channel: c1(),
        audio: test_audio(),
    }))
    .await;
    tokio::task::yield_now().await;
    core.handle(Command::Huddle(HuddleCommand::Join {
        channel: ChannelId::from("C2"),
        audio: test_audio(),
    }))
    .await;
    wait_until("second channel supersedes in-flight join", || {
        fake.state.lock().unwrap().rooms_join_calls.len() == 2
    })
    .await;
    assert_eq!(
        fake.state.lock().unwrap().rooms_join_calls,
        vec![c1(), ChannelId::from("C2")]
    );
    core.handle(Command::Huddle(HuddleCommand::Leave)).await;
    assert!(matches!(
        next(&mut rx).await,
        Event::Huddle(HuddleEvent::SessionChanged(ref snap))
            if snap.phase == crate::huddle::HuddlePhase::Idle && snap.channel == ChannelId::from("C2")
    ));
    gate2.notify_waiters();
    wait_until("superseded joins settle", || {
        !core.huddle.lock().unwrap().joining
    })
    .await;

    // 3. CopyHuddleLink (fallback default & custom API URL), InviteToHuddle, DeclineHuddleInvite.
    core.handle(Command::Huddle(HuddleCommand::GetLink { channel: c1() }))
        .await;
    assert_eq!(
        next(&mut rx).await,
        Event::Huddle(HuddleEvent::LinkLoaded {
            channel: c1(),
            url: "https://app.slack.com/huddle/T1/C1".into(),
        })
    );
    fake.state.lock().unwrap().rooms_get_link_override =
        Some("https://app.slack.com/huddle/T1/C1/custom".into());
    core.handle(Command::Huddle(HuddleCommand::GetLink { channel: c1() }))
        .await;
    assert_eq!(
        next(&mut rx).await,
        Event::Huddle(HuddleEvent::LinkLoaded {
            channel: c1(),
            url: "https://app.slack.com/huddle/T1/C1/custom".into(),
        })
    );

    core.handle(Command::Huddle(HuddleCommand::Invite {
        channel: c1(),
        users: vec![UserId::from("U2"), UserId::from("U3")],
    }))
    .await;
    core.handle(Command::Huddle(HuddleCommand::DeclineInvite {
        channel: c1(),
        call_id: "R99".into(),
    }))
    .await;

    // 4. SetHuddleTopic / Background / Captions are no-ops when no active call_id.
    core.handle(Command::Huddle(HuddleCommand::SetTopic("No-op".into())))
        .await;
    core.handle(Command::Huddle(HuddleCommand::SetBackground(
        "aurora".into(),
    )))
    .await;
    core.handle(Command::Huddle(HuddleCommand::SetCaptions(true)))
        .await;
    wait_until("huddle invite and decline calls recorded", || {
        let state = fake.state.lock().unwrap();
        state.rooms_notify_calls.len() == 2 && state.rooms_invite_responses.len() == 1
    })
    .await;
    {
        let state = fake.state.lock().unwrap();
        assert_eq!(
            state.rooms_notify_calls,
            vec![(c1(), UserId::from("U2")), (c1(), UserId::from("U3"))]
        );
        assert_eq!(
            state.rooms_invite_responses,
            vec![(c1(), "R99".into(), "decline".into())]
        );
        assert!(state.rooms_rename_calls.is_empty());
        assert!(state.huddles_bg_calls.is_empty());
        assert!(state.transcription_calls.is_empty());
    }

    // With an active call_id, SetHuddleTopic / Background / Captions invoke REST endpoints.
    core.huddle.lock().unwrap().call_id = Some("RACTIVE".into());
    core.handle(Command::Huddle(HuddleCommand::SetTopic(
        "Sprint sync".into(),
    )))
    .await;
    core.handle(Command::Huddle(HuddleCommand::SetBackground(
        "aurora".into(),
    )))
    .await;
    core.handle(Command::Huddle(HuddleCommand::SetCaptions(true)))
        .await;
    core.handle(Command::Huddle(HuddleCommand::SetCaptions(false)))
        .await;
    wait_until("active huddle control calls recorded", || {
        let state = fake.state.lock().unwrap();
        state.rooms_rename_calls.len() == 1
            && state.huddles_bg_calls.len() == 1
            && state.transcription_calls.len() == 2
    })
    .await;
    {
        let state = fake.state.lock().unwrap();
        assert_eq!(
            state.rooms_rename_calls,
            vec![("RACTIVE".into(), "Sprint sync".into())]
        );
        assert_eq!(
            state.huddles_bg_calls,
            vec![("RACTIVE".into(), "aurora".into())]
        );
        assert_eq!(
            state.transcription_calls,
            vec![("RACTIVE".into(), true), ("RACTIVE".into(), false)]
        );
    }
}

/// A user pref this client wrote is kept locally with its JSON type and the snapshot is
/// reloaded, so what the pref decides follows at once.
#[tokio::test]
async fn a_written_user_pref_is_kept_locally_and_reloads_the_snapshot() {
    let fake = FakeBackend::default();
    let (store, events, mut rx) = fake_core_parts();
    let ws = TeamId::from("T1");
    let mut core = Core::new(
        fake.clone(),
        Arc::clone(&store),
        ws.clone(),
        events,
        test_media_tx(),
    )
    .await;
    for (value, stored) in [
        ("-1", serde_json::json!(-1)),
        ("true", serde_json::json!(true)),
        ("aubergine", serde_json::json!("aubergine")),
    ] {
        core.handle(Command::Workspace(WorkspaceCommand::SetUserPref {
            name: "some_pref".into(),
            value: value.into(),
        }))
        .await;
        while next(&mut rx).await != Event::SidebarChanged {}
        let prefs = store.lock().unwrap().prefs(&ws).unwrap().unwrap();
        assert_eq!(prefs["some_pref"], stored, "{value}");
    }
}

#[tokio::test]
async fn set_global_notification_pref_mirrors_into_store_and_notifies_sidebar() {
    let fake = FakeBackend::default();
    let (store, events, mut rx) = fake_core_parts();
    let ws = TeamId::from("T0TEST");
    let mut core = Core::new(
        fake.clone(),
        Arc::clone(&store),
        ws.clone(),
        events,
        test_media_tx(),
    )
    .await;
    core.handle(Command::Workspace(
        WorkspaceCommand::SetGlobalNotificationPref {
            name: "global_channels_in_activity".into(),
            value: "true".into(),
            sync: false,
        },
    ))
    .await;
    while next(&mut rx).await != Event::SidebarChanged {}
    let prefs = store.lock().unwrap().prefs(&ws).unwrap().unwrap();
    assert!(crate::activity_settings(&prefs).show_all_new_posts_channels);

    core.handle(Command::Workspace(
        WorkspaceCommand::SetGlobalNotificationPref {
            name: "global_reminders_in_activity".into(),
            value: "false".into(),
            sync: false,
        },
    ))
    .await;
    while next(&mut rx).await != Event::SidebarChanged {}
    let prefs = store.lock().unwrap().prefs(&ws).unwrap().unwrap();
    assert!(!crate::activity_settings(&prefs).show_reminders);
}

/// A draft write Slack refuses stays quiet (Slack doesn't alert on background draft syncs) and
/// forgets the draft's possibly stale token, so the next write looks the current one up; an
/// expired session is reported instead, so the person is asked to sign in again.
#[tokio::test]
async fn a_refused_draft_write_stays_quiet_but_an_expired_session_is_reported() {
    for (write, first, text) in [
        ("create", None, "first"),
        ("update", Some("first"), "second"),
        ("delete", Some("first"), ""),
    ] {
        for code in ["invalid_auth", "draft_write_failed"] {
            let fake = FakeBackend::default();
            let (store, events, mut rx) = fake_core_parts();
            let mut core = Core::new(
                fake.clone(),
                store,
                TeamId::from("T1"),
                events,
                test_media_tx(),
            )
            .await;
            if let Some(first) = first {
                core.handle(Command::Messaging(MessagingCommand::SyncDraft {
                    channel: c1(),
                    text: first.into(),
                }))
                .await;
                wait_until("the first draft was written", || {
                    core.cloud_drafts
                        .lock()
                        .unwrap()
                        .contains_key(&(c1(), None))
                })
                .await;
            }
            fake.state.lock().unwrap().draft_write_error = Some(code);
            core.handle(Command::Messaging(MessagingCommand::SyncDraft {
                channel: c1(),
                text: text.into(),
            }))
            .await;
            if code == "invalid_auth" {
                loop {
                    if let Event::AuthExpired(got) = next(&mut rx).await {
                        assert_eq!(got, code, "{write}");
                        break;
                    }
                }
                continue;
            }
            // A task leaves the registry only after its error, if any, was reported.
            wait_until("the refused write finished", || {
                core.tasks.inner.lock().unwrap().handles.is_empty()
            })
            .await;
            let reported: Vec<Event> = std::iter::from_fn(|| rx.try_recv().ok())
                .filter(|event| matches!(event, Event::Error(_) | Event::AuthExpired(_)))
                .collect();
            assert!(reported.is_empty(), "{write}: {reported:?}");
            let token = (core.cloud_drafts.lock().unwrap().get(&(c1(), None)))
                .map(|draft| draft.last_updated_ts.clone());
            assert_eq!(
                token,
                first.map(|_| None),
                "{write}: kept without its token"
            );
        }
    }
}

/// Fetching cloud drafts keeps the handle of a write that finished while `drafts.list` was in
/// flight (the next edit updates that draft, never creates a second one), and drops the handle of
/// a draft deleted on another device (the next edit creates a fresh one).
#[tokio::test]
async fn fetching_drafts_keeps_handles_written_meanwhile_and_drops_ones_deleted_elsewhere() {
    let fake = FakeBackend::default();
    let (store, events, mut rx) = fake_core_parts();
    let mut core = Core::new(
        fake.clone(),
        Arc::clone(&store),
        TeamId::from("T1"),
        events,
        test_media_tx(),
    )
    .await;
    let gate = Arc::new(tokio::sync::Notify::new());
    fake.state.lock().unwrap().drafts_list_gate = Some(Arc::clone(&gate));
    core.handle(Command::Messaging(MessagingCommand::FetchCloudDrafts))
        .await;
    wait_until("drafts.list in flight", || {
        fake.state.lock().unwrap().drafts_list_calls == 1
    })
    .await;
    core.handle(Command::Messaging(MessagingCommand::SyncDraft {
        channel: c1(),
        text: "first".into(),
    }))
    .await;
    wait_until("the first sync stored its handle", || {
        core.cloud_drafts
            .lock()
            .unwrap()
            .contains_key(&(c1(), None))
    })
    .await;
    gate.notify_one();
    while !matches!(next(&mut rx).await, Event::CloudDrafts(_)) {}

    core.handle(Command::Messaging(MessagingCommand::SyncDraft {
        channel: c1(),
        text: "second".into(),
    }))
    .await;
    wait_until("the second sync wrote", || {
        let state = fake.state.lock().unwrap();
        state.draft_creates.len() + state.draft_updates.len() == 2
    })
    .await;
    {
        let state = fake.state.lock().unwrap();
        assert_eq!(state.draft_creates.len(), 1, "no second draft in Slack");
        assert_eq!(state.draft_updates.len(), 1);
    }

    let c2 = ChannelId::from("C2");
    core.handle(Command::Messaging(MessagingCommand::SyncDraft {
        channel: c2.clone(),
        text: "elsewhere".into(),
    }))
    .await;
    wait_until("the C2 draft was created", || {
        core.cloud_drafts
            .lock()
            .unwrap()
            .contains_key(&(c2.clone(), None))
    })
    .await;
    {
        let mut state = fake.state.lock().unwrap();
        state.cloud_drafts.retain(|d| d.channel != c2);
        state.drafts_list_gate = None;
    }
    core.handle(Command::Messaging(MessagingCommand::FetchCloudDrafts))
        .await;
    while !matches!(next(&mut rx).await, Event::CloudDrafts(_)) {}
    assert!(
        !core
            .cloud_drafts
            .lock()
            .unwrap()
            .contains_key(&(c2.clone(), None)),
        "a draft deleted elsewhere loses its handle"
    );

    // A write that began before the fetch and finished while its list was in flight keeps its
    // handle too: Slack's list was taken before that draft existed.
    let c3 = ChannelId::from("C3");
    let (create, list) = (
        Arc::new(tokio::sync::Notify::new()),
        Arc::new(tokio::sync::Notify::new()),
    );
    let (creates, updates, lists) = {
        let mut state = fake.state.lock().unwrap();
        state.draft_create_gate = Some(Arc::clone(&create));
        state.drafts_list_gate = Some(Arc::clone(&list));
        (
            state.draft_creates.len(),
            state.draft_updates.len(),
            state.drafts_list_calls,
        )
    };
    core.handle(Command::Messaging(MessagingCommand::SyncDraft {
        channel: c3.clone(),
        text: "first".into(),
    }))
    .await;
    wait_until("the C3 write reached drafts.create", || {
        fake.state.lock().unwrap().draft_creates.len() == creates + 1
    })
    .await;
    core.handle(Command::Messaging(MessagingCommand::FetchCloudDrafts))
        .await;
    wait_until("drafts.list in flight", || {
        fake.state.lock().unwrap().drafts_list_calls == lists + 1
    })
    .await;
    create.notify_one();
    wait_until("the C3 write stored its handle", || {
        core.cloud_drafts
            .lock()
            .unwrap()
            .contains_key(&(c3.clone(), None))
    })
    .await;
    list.notify_one();
    while !matches!(next(&mut rx).await, Event::CloudDrafts(_)) {}
    fake.state.lock().unwrap().draft_create_gate = None;
    core.handle(Command::Messaging(MessagingCommand::SyncDraft {
        channel: c3.clone(),
        text: "second".into(),
    }))
    .await;
    wait_until("the second C3 write", || {
        let state = fake.state.lock().unwrap();
        state.draft_creates.len() + state.draft_updates.len() == creates + updates + 2
    })
    .await;
    assert_eq!(
        fake.state.lock().unwrap().draft_creates.len(),
        creates + 1,
        "no second C3 draft in Slack"
    );
}

/// A `drafts.list` response taken before a local clear (`SyncDraft(ch, "")`) must never emit that
/// channel back in `Event::CloudDrafts` or re-insert its handle, whether the clear already
/// completed or is still in flight when `drafts.list` finishes.
#[tokio::test]
async fn fetch_cloud_drafts_never_resurrects_completed_or_in_flight_cleared_drafts() {
    let fake = FakeBackend::default();
    let (store, events, mut rx) = fake_core_parts();
    let mut core = Core::new(
        fake.clone(),
        Arc::clone(&store),
        TeamId::from("T1"),
        events,
        test_media_tx(),
    )
    .await;

    let c2 = ChannelId::from("C2");
    let c3 = ChannelId::from("C3");
    fake.state.lock().unwrap().cloud_drafts = vec![
        api::CloudDraft {
            id: "Dr1".into(),
            channel: c1(),
            thread_ts: None,
            text: "to be cleared before list finishes".into(),
            blocks: Vec::new(),
            updated_secs: Some(100),
            last_updated_ts: Some("100.0000000".into()),
        },
        api::CloudDraft {
            id: "Dr2".into(),
            channel: c2.clone(),
            thread_ts: None,
            text: "clear still in flight when list finishes".into(),
            blocks: Vec::new(),
            updated_secs: Some(101),
            last_updated_ts: Some("101.0000000".into()),
        },
        api::CloudDraft {
            id: "Dr3".into(),
            channel: c3.clone(),
            thread_ts: None,
            text: "untouched remote draft".into(),
            blocks: Vec::new(),
            updated_secs: Some(102),
            last_updated_ts: Some("102.0000000".into()),
        },
    ];

    // Seed handles for C1, C2, C3 via an initial fetch.
    core.handle(Command::Messaging(MessagingCommand::FetchCloudDrafts))
        .await;
    let Event::CloudDrafts(initial) = next(&mut rx).await else {
        panic!("expected initial CloudDrafts");
    };
    assert_eq!(initial.len(), 3);

    // Start a second FetchCloudDrafts that snapshots [C1, C2, C3] and pauses in flight.
    let list_gate = Arc::new(tokio::sync::Notify::new());
    fake.state.lock().unwrap().drafts_list_gate = Some(Arc::clone(&list_gate));
    core.handle(Command::Messaging(MessagingCommand::FetchCloudDrafts))
        .await;
    wait_until("second drafts.list in flight", || {
        fake.state.lock().unwrap().drafts_list_calls == 2
    })
    .await;

    // 1. Completed clear on C1 while drafts.list is in flight.
    core.handle(Command::Messaging(MessagingCommand::SyncDraft {
        channel: c1(),
        text: String::new(),
    }))
    .await;
    wait_until("C1 clear completed", || {
        !core
            .cloud_drafts
            .lock()
            .unwrap()
            .contains_key(&(c1(), None))
    })
    .await;

    // 2. In-flight clear on C2 while drafts.list is still in flight (pending_seq bumped,
    //    dirty_seq NOT yet bumped).
    let delete_gate = Arc::new(tokio::sync::Notify::new());
    fake.state.lock().unwrap().draft_delete_gate = Some(Arc::clone(&delete_gate));
    core.handle(Command::Messaging(MessagingCommand::SyncDraft {
        channel: c2.clone(),
        text: String::new(),
    }))
    .await;
    wait_until("C2 clear entered drafts.delete", || {
        fake.state.lock().unwrap().draft_deletes.len() == 2
    })
    .await;

    // Release the stale drafts.list snapshot: neither C1 nor C2 may be emitted back.
    list_gate.notify_one();
    let Event::CloudDrafts(emitted) = next(&mut rx).await else {
        panic!("expected filtered CloudDrafts");
    };
    let emitted_channels: Vec<ChannelId> = emitted.into_iter().map(|d| d.channel).collect();
    assert_eq!(
        emitted_channels,
        vec![c3.clone()],
        "cleared/in-flight-cleared channels must not be resurrected in Event::CloudDrafts"
    );
    assert!(
        !core
            .cloud_drafts
            .lock()
            .unwrap()
            .contains_key(&(c1(), None)),
        "completed clear handle must not be re-inserted by stale drafts.list"
    );
    assert!(
        core.cloud_drafts
            .lock()
            .unwrap()
            .contains_key(&(c3.clone(), None))
    );

    // Finish the in-flight C2 delete cleanly.
    delete_gate.notify_one();
    wait_until("C2 clear finished", || {
        !core
            .cloud_drafts
            .lock()
            .unwrap()
            .contains_key(&(c2.clone(), None))
    })
    .await;
}

/// When Slack rejects `drafts.delete` or `drafts.update` with `draft_not_found`, the dead handle
/// is evicted from `cloud_drafts` (instead of sticking around with `last_updated_ts: None`):
/// delete completes quietly and marks dirty, while update evicts and recreates via `drafts.create`.
#[tokio::test]
async fn sync_draft_evicts_stale_handle_on_draft_not_found() {
    let fake = FakeBackend::default();
    let (store, events, mut rx) = fake_core_parts();
    let mut core = Core::new(
        fake.clone(),
        Arc::clone(&store),
        TeamId::from("T1"),
        events,
        test_media_tx(),
    )
    .await;

    // 1. Seed a draft on C1, then fail `drafts.delete` with `draft_not_found`.
    core.handle(Command::Messaging(MessagingCommand::SyncDraft {
        channel: c1(),
        text: "first".into(),
    }))
    .await;
    wait_until("initial draft created", || {
        core.cloud_drafts
            .lock()
            .unwrap()
            .contains_key(&(c1(), None))
            && core.tasks.inner.lock().unwrap().handles.is_empty()
    })
    .await;

    fake.state.lock().unwrap().draft_write_error = Some("draft_not_found");
    core.handle(Command::Messaging(MessagingCommand::SyncDraft {
        channel: c1(),
        text: String::new(),
    }))
    .await;
    wait_until("draft_not_found delete finished", || {
        core.tasks.inner.lock().unwrap().handles.is_empty()
    })
    .await;
    assert!(
        !core
            .cloud_drafts
            .lock()
            .unwrap()
            .contains_key(&(c1(), None)),
        "draft_not_found on delete must evict stale handle"
    );
    let reported: Vec<Event> = std::iter::from_fn(|| rx.try_recv().ok())
        .filter(|e| matches!(e, Event::Error(_) | Event::AuthExpired(_)))
        .collect();
    assert!(
        reported.is_empty(),
        "delete draft_not_found stays quiet: {reported:?}"
    );

    // 2. Seed a new draft on C1, then fail `drafts.update` with `draft_not_found` while
    //    `drafts.create` succeeds: stale handle is evicted and recreated immediately.
    fake.state.lock().unwrap().draft_write_error = None;
    core.handle(Command::Messaging(MessagingCommand::SyncDraft {
        channel: c1(),
        text: "second".into(),
    }))
    .await;
    wait_until("second draft created", || {
        core.cloud_drafts
            .lock()
            .unwrap()
            .contains_key(&(c1(), None))
            && core.tasks.inner.lock().unwrap().handles.is_empty()
    })
    .await;
    let stale_id = core
        .cloud_drafts
        .lock()
        .unwrap()
        .get(&(c1(), None))
        .unwrap()
        .id
        .clone();

    fake.state.lock().unwrap().draft_update_error = Some("draft_not_found");
    core.handle(Command::Messaging(MessagingCommand::SyncDraft {
        channel: c1(),
        text: "edited after remote delete".into(),
    }))
    .await;
    wait_until("update draft_not_found recovered via create", || {
        core.tasks.inner.lock().unwrap().handles.is_empty()
    })
    .await;
    let fresh_id = core
        .cloud_drafts
        .lock()
        .unwrap()
        .get(&(c1(), None))
        .expect("fresh draft handle stored after create retry")
        .id
        .clone();
    assert_ne!(
        fresh_id, stale_id,
        "draft_not_found on update must replace the dead handle with a newly created draft"
    );

    // 3. If both `drafts.update` and the retry `drafts.create` fail, the dead handle is STILL
    //    evicted so the next edit calls `drafts.create` instead of looping on `drafts.update`.
    {
        let mut state = fake.state.lock().unwrap();
        state.draft_update_error = None;
        state.draft_write_error = Some("draft_not_found");
    }
    let creates_before = fake.state.lock().unwrap().draft_creates.len();
    core.handle(Command::Messaging(MessagingCommand::SyncDraft {
        channel: c1(),
        text: "both fail".into(),
    }))
    .await;
    wait_until("failed update+retry finished", || {
        core.tasks.inner.lock().unwrap().handles.is_empty()
    })
    .await;
    assert!(
        !core
            .cloud_drafts
            .lock()
            .unwrap()
            .contains_key(&(c1(), None)),
        "dead handle must remain evicted even when immediate create retry fails"
    );

    fake.state.lock().unwrap().draft_write_error = None;
    let updates_before = fake.state.lock().unwrap().draft_updates.len();
    core.handle(Command::Messaging(MessagingCommand::SyncDraft {
        channel: c1(),
        text: "next edit creates fresh".into(),
    }))
    .await;
    wait_until("next edit created fresh draft", || {
        core.cloud_drafts
            .lock()
            .unwrap()
            .contains_key(&(c1(), None))
            && core.tasks.inner.lock().unwrap().handles.is_empty()
    })
    .await;
    let state = fake.state.lock().unwrap();
    assert_eq!(
        state.draft_updates.len(),
        updates_before,
        "next edit must call drafts.create, not drafts.update on a dead id"
    );
    assert!(state.draft_creates.len() > creates_before + 1);
    let reported: Vec<Event> = std::iter::from_fn(|| rx.try_recv().ok())
        .filter(|e| matches!(e, Event::Error(_) | Event::AuthExpired(_)))
        .collect();
    assert!(
        reported.is_empty(),
        "draft_not_found recovery stays quiet: {reported:?}"
    );
}

/// Pruning the per-conversation draft locks never drops one a write still holds, so the next
/// write to that conversation waits for it instead of creating a second cloud draft.
#[tokio::test]
async fn pruning_draft_locks_keeps_the_one_a_running_write_holds() {
    let fake = FakeBackend::default();
    let (store, events, _rx) = fake_core_parts();
    let mut core = Core::new(
        fake.clone(),
        store,
        TeamId::from("T1"),
        events,
        test_media_tx(),
    )
    .await;
    let gate = Arc::new(tokio::sync::Notify::new());
    fake.state.lock().unwrap().draft_create_gate = Some(Arc::clone(&gate));
    let sync = |channel: &str, text: &str| {
        Command::Messaging(MessagingCommand::SyncDraft {
            channel: ChannelId::from(channel),
            text: text.into(),
        })
    };
    let busy = ChannelId::from("C_BUSY");
    core.handle(sync("C_BUSY", "first")).await;
    wait_until("the first write reached drafts.create", || {
        fake.state.lock().unwrap().draft_creates.len() == 1
    })
    .await;
    // More conversations than the lock map keeps (clearing drafts they never had), each write
    // finished before the next: the idle locks are pruned, the held one is kept.
    for i in 0..80 {
        let channel = ChannelId::from(format!("C{i:03}").as_str());
        core.handle(sync(channel.as_str(), "")).await;
        wait_until("the empty write finished", || {
            (core
                .draft_locks
                .lock()
                .unwrap()
                .get(&(channel.clone(), None)))
            .is_none_or(|lock| Arc::strong_count(lock) == 1)
        })
        .await;
    }
    {
        let locks = core.draft_locks.lock().unwrap();
        assert!(
            locks.len() <= 66,
            "idle locks are pruned: {} kept",
            locks.len()
        );
        let held = locks.get(&(busy.clone(), None)).map(Arc::strong_count);
        assert!(
            held.is_some_and(|count| count > 1),
            "the running write's lock survives pruning: {held:?}"
        );
    }
    // The lock map prunes above 64 entries. Fill it to exactly 64 idle locks (no write ends above
    // the limit, so nothing prunes yet), start one more write that stays busy, and the next
    // write's own prune must drop every idle lock and keep both busy ones.
    const PRUNE_ABOVE: usize = 64;
    let held_now = core.draft_locks.lock().unwrap().len();
    for i in held_now..PRUNE_ABOVE {
        let channel = ChannelId::from(format!("D{i:03}").as_str());
        core.handle(sync(channel.as_str(), "")).await;
        wait_until("the empty write finished", || {
            (core
                .draft_locks
                .lock()
                .unwrap()
                .get(&(channel.clone(), None)))
            .is_none_or(|lock| Arc::strong_count(lock) == 1)
        })
        .await;
    }
    assert_eq!(core.draft_locks.lock().unwrap().len(), PRUNE_ABOVE);
    let second = ChannelId::from("C_BUSY2");
    core.handle(sync("C_BUSY2", "second")).await;
    wait_until("the second write reached drafts.create", || {
        fake.state.lock().unwrap().draft_creates.len() == 2
    })
    .await;
    core.handle(sync("C_LAST", "")).await;
    {
        let locks = core.draft_locks.lock().unwrap();
        assert!(
            locks.len() <= 3,
            "idle locks are pruned when a write starts: {} kept",
            locks.len()
        );
        for channel in [&busy, &second] {
            let held = locks
                .get(&(ChannelId::clone(channel), None))
                .map(Arc::strong_count);
            assert!(
                held.is_some_and(|count| count > 1),
                "{channel:?}'s running write keeps its lock: {held:?}"
            );
        }
    }
    gate.notify_waiters();
    wait_until("the held writes finished", || {
        fake.state.lock().unwrap().cloud_drafts.len() == 2
    })
    .await;
    fake.state.lock().unwrap().draft_create_gate = None;
}

#[tokio::test]
async fn drafts_sync_lifecycle_concurrency_delete_failure_and_fetch_reconciliation() {
    let fake = FakeBackend::default();
    let (store, events, mut rx) = fake_core_parts();
    let mut core = Core::new(
        fake.clone(),
        Arc::clone(&store),
        TeamId::from("T1"),
        events,
        test_media_tx(),
    )
    .await;

    // 1. Concurrent SyncDraft calls on C1 serialize so drafts_create runs ONCE, then drafts_update.
    let gate = Arc::new(tokio::sync::Notify::new());
    fake.state.lock().unwrap().draft_create_gate = Some(Arc::clone(&gate));
    core.handle(Command::Messaging(MessagingCommand::SyncDraft {
        channel: c1(),
        text: "first".into(),
    }))
    .await;
    wait_until("first SyncDraft entered drafts_create", || {
        fake.state.lock().unwrap().draft_creates.len() == 1
    })
    .await;
    core.handle(Command::Messaging(MessagingCommand::SyncDraft {
        channel: c1(),
        text: "second".into(),
    }))
    .await;
    tokio::task::yield_now().await;
    gate.notify_waiters();
    wait_until("second SyncDraft completed as drafts_update", || {
        fake.state.lock().unwrap().draft_updates.len() == 1
    })
    .await;
    fake.state.lock().unwrap().draft_create_gate = None;
    {
        let state = fake.state.lock().unwrap();
        assert_eq!(state.draft_creates.len(), 1, "no double create");
        assert_eq!(state.draft_updates.len(), 1);
        assert_eq!(
            state.draft_updates[0].0,
            api::DraftHandle {
                id: "Dr01".into(),
                last_updated_ts: Some("1.0000000".into()),
            },
            "the update sends the token drafts.create returned"
        );
        assert_eq!(
            state.draft_updates[0].2,
            vec![Block::from(RichTextBlock::plain_text("second"))]
        );
    }

    // 2. Delete failure retains the channel in cloud_drafts (forgetting its token); a later
    //    delete succeeds and removes it.
    fake.state.lock().unwrap().fail_draft_delete = true;
    core.handle(Command::Messaging(MessagingCommand::SyncDraft {
        channel: c1(),
        text: "   ".into(),
    }))
    .await;
    wait_until("failed drafts_delete recorded", || {
        fake.state.lock().unwrap().draft_deletes.len() == 1
    })
    .await;
    // Allow post-delete cache update to run before asserting retention.
    tokio::task::yield_now().await;
    assert_eq!(
        fake.state.lock().unwrap().draft_deletes[0]
            .last_updated_ts
            .as_deref(),
        Some("1.5000000"),
        "the delete sends the token drafts.update returned"
    );
    assert_eq!(
        core.cloud_drafts.lock().unwrap().get(&(c1(), None)),
        Some(&api::DraftHandle {
            id: "Dr01".into(),
            last_updated_ts: None,
        }),
        "failed delete must keep the draft cached, without its possibly stale token"
    );

    fake.state.lock().unwrap().fail_draft_delete = false;
    core.handle(Command::Messaging(MessagingCommand::SyncDraft {
        channel: c1(),
        text: "".into(),
    }))
    .await;
    wait_until("successful drafts_delete removes cached draft id", || {
        !core
            .cloud_drafts
            .lock()
            .unwrap()
            .contains_key(&(c1(), None))
    })
    .await;

    // 3. FetchCloudDrafts seeds cloud_drafts and reconciles/removes stale entries.
    core.cloud_drafts.lock().unwrap().insert(
        (ChannelId::from("CSTALE"), None),
        api::DraftHandle {
            id: "DrStale".into(),
            last_updated_ts: None,
        },
    );
    fake.state.lock().unwrap().cloud_drafts = vec![api::CloudDraft {
        id: "DrFresh".into(),
        channel: ChannelId::from("C2"),
        thread_ts: None,
        text: "remote draft".into(),
        blocks: Vec::new(),
        updated_secs: Some(100),
        last_updated_ts: Some("100.0000000".into()),
    }];
    core.handle(Command::Messaging(MessagingCommand::FetchCloudDrafts))
        .await;
    let Event::CloudDrafts(drafts) = next(&mut rx).await else {
        panic!("expected CloudDrafts");
    };
    assert_eq!(drafts.len(), 1);
    let map = core.cloud_drafts.lock().unwrap();
    assert!(
        !map.contains_key(&(ChannelId::from("CSTALE"), None)),
        "stale entry cleared"
    );
    assert_eq!(
        map.get(&(ChannelId::from("C2"), None)),
        Some(&api::DraftHandle {
            id: "DrFresh".into(),
            last_updated_ts: Some("100.0000000".into()),
        })
    );
}

#[tokio::test]
async fn cloud_drafts_and_scheduled_messages_round_trip_mrkdwn_from_blocks() {
    use crate::domain::mrkdwn::{PlainDirectory, message_content_from_mrkdwn};

    let cases: &[(&str, &str)] = &[
        ("user_mention", "Hey <@U1>"),
        ("channel_mention", "See <#C1>"),
        ("usergroup_mention", "Ping <!subteam^S1>"),
        ("broadcast_here", "<!here> heads up"),
        ("emoji", "Ship it :rocket:"),
        ("inline_styles", "*bold* _italic_ ~strike~ `code`"),
        ("labelled_link", "Read <https://example.com|the docs>"),
        ("para_then_bullet_list", "Intro\n- first\n- second"),
        ("para_then_ordered_list", "Steps\n1. first\n2. second"),
        ("quote", "> quoted line"),
        ("code_block", "```\nlet x = 1;\n```"),
        ("multi_line", "line one\nline two\nline three"),
    ];

    let fake = FakeBackend::default();
    let (store, events, mut rx) = fake_core_parts();
    let mut core = Core::new(
        fake.clone(),
        Arc::clone(&store),
        TeamId::from("T1"),
        events,
        test_media_tx(),
    )
    .await;

    let mut expected_draft: Vec<(&str, String)> = Vec::with_capacity(cases.len() + 2);
    let mut expected_sched: Vec<(&str, String)> = Vec::with_capacity(cases.len() + 2);
    {
        let mut state = fake.state.lock().unwrap();
        for (idx, (name, input)) in cases.iter().enumerate() {
            let content = message_content_from_mrkdwn(input, &PlainDirectory);
            let channel = ChannelId::from(format!("C{idx}"));
            state.cloud_drafts.push(api::CloudDraft {
                id: format!("Dr{idx}"),
                channel: channel.clone(),
                thread_ts: None,
                text: "flattened fallback".into(),
                blocks: content.blocks.clone(),
                updated_secs: Some(1_700_000_000 + idx as u64),
                last_updated_ts: None,
            });
            state.scheduled.push(api::ScheduledMessage {
                id: format!("Q{idx}"),
                channel_id: channel,
                thread_ts: None,
                post_at: 1_800_000_000 + idx as u64,
                date_created: 1_700_000_000,
                text: "flattened fallback".into(),
                blocks: content.blocks,
            });
            expected_draft.push((name, content.text.clone()));
            expected_sched.push((name, content.text));
        }
        // Underline: cloud drafts preserve `<u>...</u>` for the composer while scheduled messages
        // stay in display mrkdwn without raw HTML tags.
        let underline_content =
            message_content_from_mrkdwn("Check <u>this</u> out", &PlainDirectory);
        state.cloud_drafts.push(api::CloudDraft {
            id: "DrUnderline".into(),
            channel: ChannelId::from("CUNDERLINE"),
            thread_ts: None,
            text: "flattened fallback".into(),
            blocks: underline_content.blocks.clone(),
            updated_secs: Some(1_700_000_998),
            last_updated_ts: None,
        });
        state.scheduled.push(api::ScheduledMessage {
            id: "QUnderline".into(),
            channel_id: ChannelId::from("CUNDERLINE"),
            thread_ts: None,
            post_at: 1_800_000_998,
            date_created: 1_700_000_000,
            text: "flattened fallback".into(),
            blocks: underline_content.blocks,
        });
        expected_draft.push(("underline", "Check <u>this</u> out".into()));
        expected_sched.push(("underline", "Check <u>this</u> out".into()));

        // Empty blocks keep the API plain-text fallback untouched.
        state.cloud_drafts.push(api::CloudDraft {
            id: "DrFallback".into(),
            channel: ChannelId::from("CFALLBACK"),
            thread_ts: None,
            text: "plain fallback".into(),
            blocks: Vec::new(),
            updated_secs: Some(1_700_000_999),
            last_updated_ts: None,
        });
        state.scheduled.push(api::ScheduledMessage {
            id: "QFallback".into(),
            channel_id: ChannelId::from("CFALLBACK"),
            thread_ts: None,
            post_at: 1_800_000_999,
            date_created: 1_700_000_000,
            text: "plain fallback".into(),
            blocks: Vec::new(),
        });
        expected_draft.push(("empty_blocks_fallback", "plain fallback".into()));
        expected_sched.push(("empty_blocks_fallback", "plain fallback".into()));
    }

    core.handle(Command::Messaging(MessagingCommand::FetchCloudDrafts))
        .await;
    let Event::CloudDrafts(drafts) = next(&mut rx).await else {
        panic!("expected CloudDrafts");
    };
    assert_eq!(drafts.len(), expected_draft.len());
    for (draft, (name, want)) in drafts.iter().zip(&expected_draft) {
        assert_eq!(
            &draft.text, want,
            "cloud draft case `{name}` did not round-trip composer draft text"
        );
    }

    core.handle(Command::Messaging(MessagingCommand::LoadScheduledMessages))
        .await;
    let Event::ScheduledMessagesLoaded(Ok(scheduled)) = next(&mut rx).await else {
        panic!("expected ScheduledMessagesLoaded");
    };
    assert_eq!(scheduled.len(), expected_sched.len());
    for (msg, (name, want)) in scheduled.iter().zip(&expected_sched) {
        assert_eq!(
            &msg.text, want,
            "scheduled message case `{name}` did not round-trip display mrkdwn"
        );
    }
}

#[tokio::test]
async fn sync_draft_writes_structured_blocks_and_round_trips_through_fetch_cloud_drafts() {
    use crate::domain::mrkdwn::{PlainDirectory, message_content_from_mrkdwn};
    use crate::types::rich_text::{RichTextContainer, RichTextElement};

    // Composer draft strings (`Doc::to_draft()` format): `SyncDraft(text)` -> `FetchCloudDrafts`
    // must return the exact same composer text verbatim, including `<u>underline</u>`.
    let cases: &[(&str, &str)] = &[
        ("user_mention", "Hey <@U1>"),
        ("channel_mention", "See <#C1>"),
        ("broadcast_here", "<!here> heads up"),
        ("emoji", "Ship it :rocket:"),
        ("inline_styles", "*bold* _italic_ ~strike~ `code`"),
        ("link", "Read <https://example.com|the docs>"),
        (
            "list_after_paragraph",
            "Intro\n\u{2022} first\n\u{2022} second",
        ),
        ("ordered_list", "Steps\n1. first\n2. second"),
        ("quote", "&gt; quoted line"),
        ("code_block", "```let x = 1;```"),
        ("underline", "Check <u>this</u> out"),
        ("styled_underline", "*<u>bold underline</u>*"),
    ];

    let fake = FakeBackend::default();
    let (store, events, mut rx) = fake_core_parts();
    let mut core = Core::new(
        fake.clone(),
        Arc::clone(&store),
        TeamId::from("T1"),
        events,
        test_media_tx(),
    )
    .await;

    // 1. SyncDraft creates a draft per case with structured blocks from message_content_from_mrkdwn.
    for (idx, (_, input)) in cases.iter().enumerate() {
        core.handle(Command::Messaging(MessagingCommand::SyncDraft {
            channel: ChannelId::from(format!("C_RT_{idx}")),
            text: (*input).to_owned(),
        }))
        .await;
    }
    wait_until("all table SyncDraft creates completed", || {
        fake.state.lock().unwrap().draft_creates.len() == cases.len()
            && core.cloud_drafts.lock().unwrap().len() == cases.len()
    })
    .await;

    // 2. Also verify drafts_update sends structured blocks when overwriting an existing draft.
    let updated_input = "Updated <@U2> *now* :tada: <u>done</u>";
    let update_channel = ChannelId::from("C_RT_0");
    core.handle(Command::Messaging(MessagingCommand::SyncDraft {
        channel: update_channel.clone(),
        text: updated_input.into(),
    }))
    .await;
    wait_until("SyncDraft update completed", || {
        fake.state.lock().unwrap().draft_updates.len() == 1
            && core.tasks.inner.lock().unwrap().handles.is_empty()
    })
    .await;

    {
        let state = fake.state.lock().unwrap();
        for (idx, (name, input)) in cases.iter().enumerate() {
            let ch = ChannelId::from(format!("C_RT_{idx}"));
            let want = message_content_from_mrkdwn(input, &PlainDirectory);
            let (_, sent_blocks) = state
                .draft_creates
                .iter()
                .find(|(c, _)| *c == ch)
                .expect("recorded create for case");
            assert_eq!(
                sent_blocks, &want.blocks,
                "SyncDraft create case `{name}` did not send structured blocks"
            );
            if *name == "underline" {
                let raw = serde_json::to_string(sent_blocks).expect("serialize blocks");
                assert!(
                    !raw.contains("<u>") && !raw.contains("</u>"),
                    "underline draft must never send literal <u> tags: {raw}"
                );
                let has_underline_style = sent_blocks.iter().any(|b| {
                    let Block::RichText(rt) = b else {
                        return false;
                    };
                    rt.elements.iter().any(|c| {
                        let RichTextContainer::Section(sec) = c else {
                            return false;
                        };
                        sec.elements.iter().any(|el| {
                            matches!(
                                el,
                                RichTextElement::Text(t)
                                    if t.text == "this"
                                        && t.style.is_some_and(|s| s.underline)
                            )
                        })
                    })
                });
                assert!(
                    has_underline_style,
                    "underline draft must carry Slack rich-text underline style: {sent_blocks:?}"
                );
            }
        }
        let want_update = message_content_from_mrkdwn(updated_input, &PlainDirectory);
        assert_eq!(
            state.draft_updates[0].2, want_update.blocks,
            "SyncDraft update did not send structured blocks"
        );
    }

    // 3. FetchCloudDrafts over what FakeBackend stored round-trips back to the exact composer text.
    core.handle(Command::Messaging(MessagingCommand::FetchCloudDrafts))
        .await;
    let Event::CloudDrafts(drafts) = next(&mut rx).await else {
        panic!("expected CloudDrafts");
    };
    assert_eq!(drafts.len(), cases.len());
    for (idx, (name, input)) in cases.iter().enumerate() {
        let ch = ChannelId::from(format!("C_RT_{idx}"));
        let effective_input = if idx == 0 { updated_input } else { *input };
        let fetched = drafts
            .iter()
            .find(|d| d.channel == ch)
            .expect("fetched cloud draft");
        assert_eq!(
            fetched.text, effective_input,
            "SyncDraft -> FetchCloudDrafts round-trip failed for `{name}`"
        );
    }
}

#[tokio::test]
async fn sync_draft_only_converts_known_and_custom_emoji_shortcodes() {
    use crate::types::rich_text::{RichTextContainer, RichTextElement};

    let fake = FakeBackend::default();
    let (store, events, mut rx) = fake_core_parts();
    let ws = TeamId::from("T1");
    store
        .lock()
        .unwrap()
        .replace_custom_emoji(
            &ws,
            &[
                (
                    "party_parrot".to_owned(),
                    "https://emoji.example/party_parrot.gif".to_owned(),
                ),
                ("parrot_alias".to_owned(), "alias:party_parrot".to_owned()),
                ("dangling_alias".to_owned(), "alias:missing".to_owned()),
            ],
        )
        .expect("seed custom emoji");

    let mut core = Core::new(
        fake.clone(),
        Arc::clone(&store),
        ws,
        events,
        test_media_tx(),
    )
    .await;

    type EmojiSpec = (&'static str, Option<u8>);
    let cases: &[(&str, &str, &[EmojiSpec])] = &[
        ("timestamp_stays_text", "meet at 12:30:00", &[]),
        ("unknown_shortcode_stays_text", ":notanemoji:", &[]),
        ("ratio_stays_text", "ratio 3:2:1", &[]),
        (
            "dangling_alias_stays_text",
            "broken :dangling_alias: here",
            &[],
        ),
        ("standard_emoji", "ship :rocket:", &[("rocket", None)]),
        (
            "toned_standard_emoji",
            "hi :wave::skin-tone-3:",
            &[("wave", Some(3))],
        ),
        (
            "underscore_skin_tone_swatch",
            "tone :skin_tone_2:",
            &[("skin_tone_2", None)],
        ),
        (
            "custom_emoji",
            "go :party_parrot:",
            &[("party_parrot", None)],
        ),
        (
            "two_different_custom_emoji",
            "go :party_parrot: :parrot_alias:",
            &[("party_parrot", None), ("parrot_alias", None)],
        ),
        (
            "custom_alias_emoji",
            "yay :parrot_alias:",
            &[("parrot_alias", None)],
        ),
        (
            "unknown_adjacent_to_known",
            ":notanemoji:rocket:",
            &[("rocket", None)],
        ),
    ];

    for (idx, (_, input, _)) in cases.iter().enumerate() {
        core.handle(Command::Messaging(MessagingCommand::SyncDraft {
            channel: ChannelId::from(format!("C_EMOJI_{idx}")),
            text: (*input).to_owned(),
        }))
        .await;
    }
    wait_until("all emoji table SyncDraft creates completed", || {
        fake.state.lock().unwrap().draft_creates.len() == cases.len()
    })
    .await;

    {
        let state = fake.state.lock().unwrap();
        for (idx, (name, input, want_emojis)) in cases.iter().enumerate() {
            let ch = ChannelId::from(format!("C_EMOJI_{idx}"));
            let (_, blocks) = state
                .draft_creates
                .iter()
                .find(|(c, _)| *c == ch)
                .expect("recorded create for case");
            let mut got_emojis: Vec<(String, Option<u8>)> = Vec::new();
            let mut text_concat = String::new();
            for block in blocks {
                if let Block::RichText(rt) = block {
                    for container in &rt.elements {
                        if let RichTextContainer::Section(sec) = container {
                            for el in &sec.elements {
                                match el {
                                    RichTextElement::Emoji(e) => {
                                        got_emojis.push((e.name.clone(), e.skin_tone));
                                    }
                                    RichTextElement::Text(t) => text_concat.push_str(&t.text),
                                    _ => {}
                                }
                            }
                        }
                    }
                }
            }
            let want: Vec<(String, Option<u8>)> = want_emojis
                .iter()
                .map(|(n, tone)| ((*n).to_owned(), *tone))
                .collect();
            assert_eq!(
                got_emojis, want,
                "emoji elements mismatch for case `{name}` (`{input}`)"
            );
            if want_emojis.is_empty() {
                assert_eq!(
                    text_concat, *input,
                    "plain text mutated for case `{name}` (`{input}`)"
                );
            }
        }
    }

    // Every case also round-trips verbatim through FetchCloudDrafts.
    core.handle(Command::Messaging(MessagingCommand::FetchCloudDrafts))
        .await;
    let Event::CloudDrafts(drafts) = next(&mut rx).await else {
        panic!("expected CloudDrafts");
    };
    for (idx, (name, input, _)) in cases.iter().enumerate() {
        let ch = ChannelId::from(format!("C_EMOJI_{idx}"));
        let fetched = drafts
            .iter()
            .find(|d| d.channel == ch)
            .expect("fetched draft");
        assert_eq!(
            fetched.text, *input,
            "FetchCloudDrafts round-trip failed for `{name}`"
        );
    }
}

#[tokio::test]
async fn fetch_cloud_drafts_keeps_thread_drafts_from_colliding_with_channel_drafts() {
    let fake = FakeBackend::default();
    let (store, events, mut rx) = fake_core_parts();
    let mut core = Core::new(
        fake.clone(),
        Arc::clone(&store),
        TeamId::from("T1"),
        events,
        test_media_tx(),
    )
    .await;

    let c1 = ChannelId::from("C1");
    let c2 = ChannelId::from("C2");
    let c3 = ChannelId::from("C3");
    let t1 = Ts::from("1700000000.000100");
    let t2 = Ts::from("1700000000.000200");
    let t3 = Ts::from("1700000000.000300");

    {
        let mut state = fake.state.lock().unwrap();
        // Cover both list orderings (channel-then-thread on C1, thread-then-channel on C2)
        // plus a channel with ONLY a thread draft (C3).
        state.cloud_drafts = vec![
            api::CloudDraft {
                id: "DrC1Chan".into(),
                channel: c1.clone(),
                thread_ts: None,
                text: "c1 channel draft".into(),
                blocks: Vec::new(),
                updated_secs: Some(100),
                last_updated_ts: Some("100.0000000".into()),
            },
            api::CloudDraft {
                id: "DrC1Thread".into(),
                channel: c1.clone(),
                thread_ts: Some(t1.clone()),
                text: "c1 thread draft".into(),
                blocks: Vec::new(),
                updated_secs: Some(200),
                last_updated_ts: Some("200.0000000".into()),
            },
            api::CloudDraft {
                id: "DrC2Thread".into(),
                channel: c2.clone(),
                thread_ts: Some(t2.clone()),
                text: "c2 thread draft".into(),
                blocks: Vec::new(),
                updated_secs: Some(300),
                last_updated_ts: Some("300.0000000".into()),
            },
            api::CloudDraft {
                id: "DrC2Chan".into(),
                channel: c2.clone(),
                thread_ts: None,
                text: "c2 channel draft".into(),
                blocks: Vec::new(),
                updated_secs: Some(400),
                last_updated_ts: Some("400.0000000".into()),
            },
            api::CloudDraft {
                id: "DrC3Thread".into(),
                channel: c3.clone(),
                thread_ts: Some(t3.clone()),
                text: "c3 thread only".into(),
                blocks: Vec::new(),
                updated_secs: Some(500),
                last_updated_ts: Some("500.0000000".into()),
            },
        ];
        // Scheduled thread replies keep their thread_ts.
        state.scheduled = vec![api::ScheduledMessage {
            id: "QThread".into(),
            channel_id: c1.clone(),
            thread_ts: Some(t1.clone()),
            post_at: 1_900_000_000,
            date_created: 1_700_000_000,
            text: "scheduled thread reply".into(),
            blocks: Vec::new(),
        }];
    }

    core.handle(Command::Messaging(MessagingCommand::FetchCloudDrafts))
        .await;
    let Event::CloudDrafts(drafts) = next(&mut rx).await else {
        panic!("expected CloudDrafts");
    };
    assert_eq!(
        drafts.len(),
        5,
        "both channel and thread drafts must surface in Event::CloudDrafts: {drafts:?}"
    );
    assert_eq!(
        drafts
            .iter()
            .find(|d| d.channel == c1 && d.thread_ts.is_none())
            .map(|d| (d.id.as_str(), d.text.as_str())),
        Some(("DrC1Chan", "c1 channel draft"))
    );
    assert_eq!(
        drafts
            .iter()
            .find(|d| d.channel == c1 && d.thread_ts.as_ref() == Some(&t1))
            .map(|d| (d.id.as_str(), d.text.as_str())),
        Some(("DrC1Thread", "c1 thread draft"))
    );
    assert_eq!(
        drafts
            .iter()
            .find(|d| d.channel == c2 && d.thread_ts.is_none())
            .map(|d| (d.id.as_str(), d.text.as_str())),
        Some(("DrC2Chan", "c2 channel draft"))
    );
    assert_eq!(
        drafts
            .iter()
            .find(|d| d.channel == c2 && d.thread_ts.as_ref() == Some(&t2))
            .map(|d| (d.id.as_str(), d.text.as_str())),
        Some(("DrC2Thread", "c2 thread draft"))
    );
    assert_eq!(
        drafts
            .iter()
            .find(|d| d.channel == c3 && d.thread_ts.as_ref() == Some(&t3))
            .map(|d| (d.id.as_str(), d.text.as_str())),
        Some(("DrC3Thread", "c3 thread only"))
    );

    // Next channel SyncDraft updates C1/C2 channel handles (never thread handles) and creates a
    // brand-new draft for C3 (never overwriting C3's thread draft).
    core.handle(Command::Messaging(MessagingCommand::SyncDraft {
        channel: c1.clone(),
        text: "c1 channel edited".into(),
    }))
    .await;
    core.handle(Command::Messaging(MessagingCommand::SyncDraft {
        channel: c2.clone(),
        text: "c2 channel edited".into(),
    }))
    .await;
    core.handle(Command::Messaging(MessagingCommand::SyncDraft {
        channel: c3.clone(),
        text: "c3 new channel draft".into(),
    }))
    .await;
    wait_until("channel draft syncs completed", || {
        let s = fake.state.lock().unwrap();
        s.draft_updates.len() == 2 && s.draft_creates.len() == 1
    })
    .await;

    {
        let state = fake.state.lock().unwrap();
        assert_eq!(
            state
                .draft_updates
                .iter()
                .find(|(_, ch, _)| *ch == c1)
                .map(|(h, _, _)| h.clone()),
            Some(api::DraftHandle {
                id: "DrC1Chan".into(),
                last_updated_ts: Some("100.0000000".into()),
            }),
            "C1 sync must update channel draft handle, never thread draft"
        );
        assert_eq!(
            state
                .draft_updates
                .iter()
                .find(|(_, ch, _)| *ch == c2)
                .map(|(h, _, _)| h.clone()),
            Some(api::DraftHandle {
                id: "DrC2Chan".into(),
                last_updated_ts: Some("400.0000000".into()),
            }),
            "C2 sync must update channel draft handle, never thread draft"
        );
        assert_eq!(state.draft_creates[0].0, c3);
        // All three thread drafts remain completely untouched on the server.
        for (id, ts) in [
            ("DrC1Thread", &t1),
            ("DrC2Thread", &t2),
            ("DrC3Thread", &t3),
        ] {
            assert!(
                state
                    .cloud_drafts
                    .iter()
                    .any(|d| d.id == id && d.thread_ts.as_ref() == Some(ts)),
                "thread draft {id} was overwritten or removed"
            );
        }
    }

    // Scheduled thread replies keep their thread_ts through LoadScheduledMessages.
    core.handle(Command::Messaging(MessagingCommand::LoadScheduledMessages))
        .await;
    let Event::ScheduledMessagesLoaded(Ok(scheduled)) = next(&mut rx).await else {
        panic!("expected ScheduledMessagesLoaded");
    };
    assert_eq!(scheduled.len(), 1);
    assert_eq!(scheduled[0].thread_ts, Some(t1));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sync_draft_back_to_back_clear_never_resurrects_superseded_draft() {
    let fake = FakeBackend::default();
    let (store, events, _rx) = fake_core_parts();
    let mut core = Core::new(
        fake.clone(),
        Arc::clone(&store),
        TeamId::from("T1"),
        events,
        test_media_tx(),
    )
    .await;

    // Issue back-to-back non-empty SyncDraft followed immediately by empty SyncDraft ("sent")
    // across many channels; the superseded non-empty task must never create a zombie draft.
    for i in 0..20usize {
        let ch = ChannelId::from(format!("C_RACE_{i}"));
        core.handle(Command::Messaging(MessagingCommand::SyncDraft {
            channel: ch.clone(),
            text: format!("draft text {i}"),
        }))
        .await;
        core.handle(Command::Messaging(MessagingCommand::SyncDraft {
            channel: ch,
            text: String::new(),
        }))
        .await;
    }

    // Wait for all spawned draft tasks to finish releasing their per-channel locks.
    tokio::time::sleep(std::time::Duration::from_millis(80)).await;
    for i in 0..20usize {
        let ch = ChannelId::from(format!("C_RACE_{i}"));
        assert!(
            !core
                .cloud_drafts
                .lock()
                .expect("cloud_drafts lock")
                .contains_key(&(ch.clone(), None)),
            "zombie cloud draft left behind for {ch}"
        );
    }
}

#[tokio::test]
async fn offline_queue_edge_cases_discard_mark_read_and_corrupt_row() {
    use crate::store::OutboxKind;

    // 1. A corrupt `offline_queue` row is skipped on Core::new, and a legacy queued reaction
    //    (queued before the outbox existed) moves into the outbox as a pending item.
    let fake = FakeBackend::default();
    fake.state.lock().unwrap().mark_read_ok = true;
    let (store, events, mut rx) = fake_core_parts();
    {
        let mut s = store.lock().unwrap();
        s.upsert_conversation(
            &TeamId::from("T1"),
            &Conversation {
                id: c1(),
                last_read: Some(Ts::from("1.0")),
                ..Default::default()
            },
        )
        .unwrap();
        s.enqueue_offline(&TeamId::from("T1"), "{not-valid-json")
            .unwrap();
        let legacy_reaction = serde_json::json!({
            "RemoveReaction": { "channel": "C1", "ts": "5.0", "name": "eyes" }
        });
        s.enqueue_offline(&TeamId::from("T1"), &legacy_reaction.to_string())
            .unwrap();
    }
    let mut core = Core::new(
        fake.clone(),
        Arc::clone(&store),
        TeamId::from("T1"),
        events,
        test_media_tx(),
    )
    .await;
    let migrated = match next(&mut rx).await {
        Event::OutboxUpdated(items) => items,
        other => panic!("expected the legacy reaction in the outbox, got {other:?}"),
    };
    assert_eq!(migrated.len(), 1);
    assert_eq!(migrated[0].kind, OutboxKind::ReactionRemove);
    assert!(core.offline_queue.is_empty());
    assert_eq!(
        store
            .lock()
            .unwrap()
            .list_offline(&TeamId::from("T1"))
            .unwrap()
            .len(),
        1,
        "only the corrupt row stays in the offline queue"
    );

    // Go offline: queue MarkRead and a SendMessage, then discard the SendMessage while offline.
    core.on_rtm(RtmEvent::State(ConnectionState::Disconnected {
        reason: "down".into(),
    }))
    .await;
    assert!(matches!(next(&mut rx).await, Event::Connection(_)));

    core.handle(Command::Messaging(MessagingCommand::MarkRead {
        channel: c1(),
        ts: Ts::from("99.0"),
    }))
    .await;
    assert_eq!(next(&mut rx).await, Event::OfflineQueueChanged(1));

    core.handle(Command::Messaging(MessagingCommand::SendMessage {
        channel: c1(),
        content: MessageContent::plain("discard me"),
        thread_ts: None,
        broadcast: false,
    }))
    .await;
    let discard_id = match next(&mut rx).await {
        Event::OutboxUpdated(items) => {
            // Queued behind the migrated reaction.
            assert_eq!(items.len(), 2);
            items[1].id
        }
        other => panic!("expected OutboxUpdated, got {other:?}"),
    };
    core.handle(Command::Messaging(MessagingCommand::DiscardOutboxItem(
        discard_id,
    )))
    .await;
    match next(&mut rx).await {
        Event::OutboxUpdated(items) => assert_eq!(items, migrated),
        other => panic!("expected OutboxUpdated, got {other:?}"),
    }

    // RetryOfflineMutation while offline only re-queues: no network call.
    let mark_id = core.offline_queue.back().unwrap().0;
    core.handle(Command::Messaging(MessagingCommand::RetryOfflineMutation(
        mark_id,
    )))
    .await;
    assert!(fake.state.lock().unwrap().mark_calls.is_empty());

    // Reconnect: the outbox flush delivers the migrated RemoveReaction and the queue flushes
    // MarkRead (and updates SQLite conv.last_read to 99.0!).
    core.on_rtm(RtmEvent::State(ConnectionState::Connected {
        fast_reconnect: false,
    }))
    .await;
    assert_eq!(next(&mut rx).await, Event::OfflineQueueChanged(0));
    let (mut connected, mut outbox_drained) = (false, false);
    while !(connected && outbox_drained) {
        match next(&mut rx).await {
            Event::Connection(_) => connected = true,
            Event::OutboxUpdated(items) => outbox_drained = items.is_empty(),
            other => panic!("unexpected event during reconnect flush: {other:?}"),
        }
    }
    wait_until("offline queue flush updates store last_read", || {
        store
            .lock()
            .unwrap()
            .conversation(&TeamId::from("T1"), &c1())
            .unwrap()
            .and_then(|c| c.last_read)
            .as_ref()
            .map(Ts::as_str)
            == Some("99.0")
    })
    .await;
    {
        let state = fake.state.lock().unwrap();
        assert_eq!(
            state.reaction_removes,
            vec![(c1(), Ts::from("5.0"), "eyes".into())]
        );
        assert_eq!(state.mark_calls, vec![(c1(), Ts::from("99.0"))]);
        assert!(state.posted_messages.is_empty());
    }
    let stored_conv = store
        .lock()
        .unwrap()
        .conversation(&TeamId::from("T1"), &c1())
        .unwrap()
        .unwrap();
    assert_eq!(stored_conv.last_read, Some(Ts::from("99.0")));

    // 3. DiscardOutboxItem after a failed flush deletes the SQLite outbox row.
    fake.state.lock().unwrap().post_message_error = Some(FakeSendError::Slack("not_in_channel"));
    core.on_rtm(RtmEvent::State(ConnectionState::Disconnected {
        reason: "down2".into(),
    }))
    .await;
    loop {
        match next(&mut rx).await {
            Event::Connection(_) => break,
            Event::OutboxUpdated(_) => {}
            other => panic!("unexpected event while disconnecting: {other:?}"),
        }
    }
    core.handle(Command::Messaging(MessagingCommand::SendMessage {
        channel: c1(),
        content: MessageContent::plain("will fail"),
        thread_ts: None,
        broadcast: false,
    }))
    .await;
    let queued_id = match next(&mut rx).await {
        Event::OutboxUpdated(items) => {
            assert_eq!(items.len(), 1);
            items[0].id
        }
        other => panic!("expected OutboxUpdated, got {other:?}"),
    };
    core.on_rtm(RtmEvent::State(ConnectionState::Connected {
        fast_reconnect: false,
    }))
    .await;
    let mut saw_failed = false;
    for _ in 0..8 {
        if let Event::OutboxUpdated(items) = next(&mut rx).await
            && items
                .iter()
                .any(|i| i.id == queued_id && i.status == crate::store::OutboxStatus::Failed)
        {
            saw_failed = true;
            break;
        }
    }
    assert!(saw_failed, "expected outbox item to fail");
    core.handle(Command::Messaging(MessagingCommand::DiscardOutboxItem(
        queued_id,
    )))
    .await;
    assert_eq!(next(&mut rx).await, Event::OutboxUpdated(Vec::new()));
    assert!(
        store
            .lock()
            .unwrap()
            .list_outbox(&TeamId::from("T1"))
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn queued_mark_read_replay_never_moves_a_newer_stored_cursor_back() {
    let fake = FakeBackend::default();
    fake.state.lock().unwrap().mark_read_ok = true;
    let (store, events, _rx) = fake_core_parts();
    let ws = TeamId::from("T1");
    // Another device read up to 200.0 while this one was offline, and that cursor reached the
    // store before the mark queued here (150.0) is replayed.
    store
        .lock()
        .unwrap()
        .upsert_conversation(
            &ws,
            &Conversation {
                id: c1(),
                last_read: Some(Ts::from("200.0")),
                ..Default::default()
            },
        )
        .unwrap();
    let core = Core::new(
        fake.clone(),
        Arc::clone(&store),
        ws.clone(),
        events,
        test_media_tx(),
    )
    .await;
    let stealth_mode = AtomicBool::new(false);
    let stored_last_read = || {
        store
            .lock()
            .unwrap()
            .conversation(&ws, &c1())
            .unwrap()
            .and_then(|conv| conv.last_read)
    };

    Core::execute_queued_mutation(
        &core.ctx(),
        &stealth_mode,
        QueuedMutation::MarkRead {
            channel: c1(),
            ts: Ts::from("150.0"),
        },
    )
    .await
    .unwrap();
    assert!(
        fake.state.lock().unwrap().mark_calls.is_empty(),
        "a stale replay must not reach Slack"
    );
    assert_eq!(stored_last_read(), Some(Ts::from("200.0")));

    // A queued mark ahead of the stored cursor still replays.
    Core::execute_queued_mutation(
        &core.ctx(),
        &stealth_mode,
        QueuedMutation::MarkRead {
            channel: c1(),
            ts: Ts::from("250.0"),
        },
    )
    .await
    .unwrap();
    assert_eq!(
        fake.state.lock().unwrap().mark_calls,
        vec![(c1(), Ts::from("250.0"))]
    );
    assert_eq!(stored_last_read(), Some(Ts::from("250.0")));
}

#[tokio::test]
async fn saved_later_workflows_merge_dedup_hydrate_and_mutate() {
    use crate::api::{SavedItem, SavedItemState, SavedMark};

    let fake = FakeBackend::default();
    {
        let mut state = fake.state.lock().unwrap();
        state.saved_by_filter.insert(
            "saved",
            vec![SavedItem {
                channel: c1(),
                ts: Ts::from("1.0"),
                state: SavedItemState::InProgress,
                date_due: None,
                date_created: Some(10),
                message: None,
                file: None,
            }],
        );
        // Completed has a duplicate of (C1, 1.0) plus a unique item (C1, 2.0).
        state.saved_by_filter.insert(
            "completed",
            vec![
                SavedItem {
                    channel: c1(),
                    ts: Ts::from("1.0"),
                    state: SavedItemState::Completed,
                    date_due: None,
                    date_created: Some(10),
                    message: None,
                    file: None,
                },
                SavedItem {
                    channel: c1(),
                    ts: Ts::from("2.0"),
                    state: SavedItemState::Completed,
                    date_due: None,
                    date_created: Some(20),
                    message: None,
                    file: None,
                },
            ],
        );
        // Archived fails; load_saved_items tolerates errors on completed/archived.
        state.fail_saved_filters.insert("archived");
        state.activity_bodies.insert(
            c1(),
            vec![
                Message {
                    ts: Ts::from("1.0"),
                    text: "saved body 1".into(),
                    ..Default::default()
                },
                Message {
                    ts: Ts::from("2.0"),
                    text: "saved body 2".into(),
                    ..Default::default()
                },
            ],
        );
    }
    let (store, events, mut rx) = fake_core_parts();
    let mut core = Core::new(
        fake.clone(),
        Arc::clone(&store),
        TeamId::from("T1"),
        events,
        test_media_tx(),
    )
    .await;

    // 1. LoadSaved merges, deduplicates, tolerates archived failure, and hydrates bodies.
    core.handle(Command::Messaging(MessagingCommand::LoadSaved))
        .await;
    let Event::SavedLoaded(Ok(items)) = next(&mut rx).await else {
        panic!("expected SavedLoaded(Ok)");
    };
    assert_eq!(items.len(), 2);
    assert_eq!(
        items[0].message.as_ref().map(|m| m.text.as_str()),
        Some("saved body 1")
    );
    assert_eq!(
        items[1].message.as_ref().map(|m| m.text.as_str()),
        Some("saved body 2")
    );

    // 2. SaveItem with "already_saved" + Some(date_due) falls back to saved_update.
    fake.state.lock().unwrap().saved_add_error = Some("already_saved".into());
    core.handle(Command::Messaging(MessagingCommand::SaveItem {
        channel: c1(),
        ts: Ts::from("1.0"),
        date_due: Some(500),
    }))
    .await;
    assert!(matches!(next(&mut rx).await, Event::SavedLoaded(Ok(_))));
    assert_eq!(
        fake.state.lock().unwrap().saved_update_calls,
        vec![(c1(), Ts::from("1.0"), None, Some(Some(500)))]
    );

    // 3. SaveItem with "already_saved" + None does NOT call saved_update again.
    core.handle(Command::Messaging(MessagingCommand::SaveItem {
        channel: c1(),
        ts: Ts::from("1.0"),
        date_due: None,
    }))
    .await;
    assert!(matches!(next(&mut rx).await, Event::SavedLoaded(Ok(_))));
    assert_eq!(fake.state.lock().unwrap().saved_update_calls.len(), 1);

    // 4. SaveFile (normal & "already_exists"), UpdateSavedItem, DeleteSavedItem, ClearCompletedSaved.
    fake.state.lock().unwrap().save_file_error = Some("already_exists".into());
    core.handle(Command::Messaging(MessagingCommand::SaveFile {
        file_id: "F99".into(),
        date_due: Some(700),
    }))
    .await;
    assert!(matches!(next(&mut rx).await, Event::SavedLoaded(Ok(_))));

    core.handle(Command::Messaging(MessagingCommand::UpdateSavedItem {
        channel: c1(),
        ts: Ts::from("1.0"),
        mark: Some(SavedMark::Completed),
        date_due: Some(None),
    }))
    .await;
    assert!(matches!(next(&mut rx).await, Event::SavedLoaded(Ok(_))));

    core.handle(Command::Messaging(MessagingCommand::DeleteSavedItem {
        channel: c1(),
        ts: Ts::from("2.0"),
    }))
    .await;
    assert!(matches!(next(&mut rx).await, Event::SavedLoaded(Ok(_))));

    core.handle(Command::Messaging(MessagingCommand::ClearCompletedSaved))
        .await;
    assert!(matches!(next(&mut rx).await, Event::SavedLoaded(Ok(_))));

    let state = fake.state.lock().unwrap();
    assert_eq!(state.save_file_calls, vec![("F99".into(), Some(700))]);
    assert_eq!(state.saved_delete_calls, vec![(c1(), Ts::from("2.0"))]);
    assert_eq!(state.saved_clear_completed_calls, 1);
}

#[tokio::test]
async fn rtm_handlers_dnd_huddles_emoji_unknown_and_posted_subtypes() {
    let fake = FakeBackend::default();
    {
        let mut state = fake.state.lock().unwrap();
        state.custom_emoji_override = Some(HashMap::from([(
            "shipit".to_owned(),
            "https://emoji.example/shipit.png".to_owned(),
        )]));
        state.app_commands = vec![api::AppCommand {
            name: "deploy".into(),
            usage: "[env]".into(),
            description: "Deploy app".into(),
            app_name: Some("Deployer".into()),
            app_id: Some("A1".into()),
        }];
    }
    let (store, events, mut rx) = fake_core_parts();
    let mut core = Core::new(
        fake.clone(),
        Arc::clone(&store),
        TeamId::from("T1"),
        events,
        test_media_tx(),
    )
    .await;

    // DndUpdated & DndUpdatedUser
    let dnd_self: SlackEvent = serde_json::from_str(
        r#"{"type":"dnd_updated","dnd_status":{"snooze_enabled":true,"snooze_endtime":9999999999}}"#,
    )
    .unwrap();
    core.on_rtm(RtmEvent::Event(dnd_self)).await;
    assert!(matches!(next(&mut rx).await, Event::SelfDndUpdated(s) if s.snooze_enabled));

    let dnd_user: SlackEvent = serde_json::from_str(
        r#"{"type":"dnd_updated_user","user":"U2","dnd_status":{"snooze_enabled":true,"snooze_endtime":9999999999}}"#,
    )
    .unwrap();
    core.on_rtm(RtmEvent::Event(dnd_user)).await;
    assert_eq!(
        next(&mut rx).await,
        Event::DndPaused {
            user: UserId::from("U2"),
            paused: true,
        }
    );

    // ShRoomJoin / ShRoomUpdate / ShRoomLeave
    let room_join: SlackEvent = serde_json::from_str(
        r#"{"type":"sh_room_join","room":{"id":"R1","channels":["C1"],"participants":["U1","U2"],"name":"Design","background_id":"bg1","thread_root_ts":"10.0","has_ended":false}}"#,
    )
    .unwrap();
    core.on_rtm(RtmEvent::Event(room_join)).await;
    assert_eq!(
        next(&mut rx).await,
        Event::Huddle(HuddleEvent::Updated {
            channel: c1(),
            participants: vec![UserId::from("U1"), UserId::from("U2")],
            ended: false,
            topic: Some("Design".into()),
            background_id: Some("bg1".into()),
            thread_root_ts: Some(Ts::from("10.0")),
        })
    );

    let room_leave: SlackEvent = serde_json::from_str(
        r#"{"type":"sh_room_leave","room":{"id":"R1","channels":["C1"],"participants":[],"has_ended":true}}"#,
    )
    .unwrap();
    core.on_rtm(RtmEvent::Event(room_leave)).await;
    assert!(matches!(
        next(&mut rx).await,
        Event::Huddle(HuddleEvent::Updated { channel, ended: true, .. }) if channel == c1()
    ));

    // HuddleInvite & HuddleInviteCancel
    let inv: SlackEvent = serde_json::from_str(
        r#"{"type":"huddle_invite","channel_id":"D1","sender_user_id":"U2","call_id":"R2"}"#,
    )
    .unwrap();
    core.on_rtm(RtmEvent::Event(inv)).await;
    assert_eq!(
        next(&mut rx).await,
        Event::Huddle(HuddleEvent::Invite {
            channel: ChannelId::from("D1"),
            inviter: UserId::from("U2"),
            call_id: "R2".into(),
        })
    );

    let cancel: SlackEvent =
        serde_json::from_str(r#"{"type":"huddle_invite_cancel","channel_id":"D1"}"#).unwrap();
    core.on_rtm(RtmEvent::Event(cancel)).await;
    assert_eq!(
        next(&mut rx).await,
        Event::Huddle(HuddleEvent::InviteCancelled {
            channel: Some(ChannelId::from("D1")),
            call_id: None,
        })
    );

    // EmojiChanged refreshes custom emoji in store and emits SidebarChanged.
    let emoji_ev: SlackEvent =
        serde_json::from_str(r#"{"type":"emoji_changed","subtype":"add","name":"shipit"}"#)
            .unwrap();
    core.on_rtm(RtmEvent::Event(emoji_ev)).await;
    assert_eq!(next(&mut rx).await, Event::SidebarChanged);
    let emoji = store
        .lock()
        .unwrap()
        .custom_emoji(&TeamId::from("T1"))
        .unwrap();
    assert!(emoji.iter().any(|(name, _)| name == "shipit"));

    // Unknown: saved_added, commands_changed, user_status_changed, view_opened/updated/closed.
    for ev_json in [
        r#"{"type":"saved_added"}"#,
        r#"{"type":"commands_changed"}"#,
        r#"{"type":"user_status_changed","user":{"id":"U5","name":"eve"}}"#,
        r#"{"type":"view_opened","title":{"type":"plain_text","text":"Outer Title"},"app_id":"A1","view":{"id":"V1","type":"modal"}}"#,
        r#"{"type":"view_updated","view":{"id":"V1","type":"modal","hash":"h2"}}"#,
        r#"{"type":"view_updated","view":{"id":"V2","type":"home"}}"#,
        r#"{"type":"view_closed","view":{"id":"V1"}}"#,
    ] {
        let ev: SlackEvent = serde_json::from_str(ev_json).unwrap();
        core.on_rtm(RtmEvent::Event(ev)).await;
    }
    let mut saw_saved = false;
    let mut saw_cmds = false;
    let mut saw_user = false;
    let mut saw_modal_open = false;
    let mut saw_modal_update = false;
    let mut saw_home = false;
    let mut saw_modal_close = false;
    for _ in 0..7 {
        match next(&mut rx).await {
            Event::SavedLoaded(Ok(_)) => saw_saved = true,
            Event::AppCommands(cmds) if cmds.len() == 1 && cmds[0].name == "deploy" => {
                saw_cmds = true;
            }
            Event::UsersChanged(ids) if ids == vec![UserId::from("U5")] => saw_user = true,
            Event::ModalOpened(v)
                if v["id"] == "V1"
                    && v["title"]["text"] == "Outer Title"
                    && v["app_id"] == "A1" =>
            {
                saw_modal_open = true;
            }
            Event::ModalUpdated(v) if v["id"] == "V1" && v["hash"] == "h2" => {
                saw_modal_update = true;
            }
            Event::AppHomeUpdated(v) if v["id"] == "V2" => saw_home = true,
            Event::ModalClosed(id) if id == "V1" => saw_modal_close = true,
            other => panic!("unexpected event: {other:?}"),
        }
    }
    assert!(
        saw_saved
            && saw_cmds
            && saw_user
            && saw_modal_open
            && saw_modal_update
            && saw_home
            && saw_modal_close
    );

    // posted_message subtypes: allowed subtypes emit MessagePosted, channel_join does NOT.
    for (ts, subtype, expect_posted) in [
        ("10.0", "bot_message", true),
        ("11.0", "me_message", true),
        ("12.0", "file_share", true),
        ("13.0", "thread_broadcast", true),
        ("14.0", "channel_join", false),
    ] {
        let ev: SlackEvent = serde_json::from_str(&format!(
            r#"{{"type":"message","subtype":"{subtype}","channel":"C1","ts":"{ts}","text":"hi"}}"#
        ))
        .unwrap();
        assert_eq!(
            rtm::posted_message(&ev).is_some(),
            expect_posted,
            "{subtype}"
        );
    }
}

#[tokio::test]
async fn hydrate_partial_failures_self_user_and_activity_errors() {
    let fake = FakeBackend::default();
    {
        let mut state = fake.state.lock().unwrap();
        state.fail_dms = true;
        state.fail_emoji = true;
        state.user_boot_override = Some(UserBoot {
            channels: vec![Conversation {
                id: c1(),
                ..Default::default()
            }],
            self_user: Some(User {
                id: UserId::from("UME"),
                name: "me".into(),
                ..Default::default()
            }),
            ..Default::default()
        });
        state.fail_activity_feed = true;
    }
    let (store, events, mut rx) = fake_core_parts();
    let mut core = Core::new(
        fake.clone(),
        Arc::clone(&store),
        TeamId::from("T1"),
        events,
        test_media_tx(),
    )
    .await;

    core.hydrate().await;
    let mut errors = Vec::new();
    let mut saw_self_user = false;
    let mut saw_activity_err = false;
    let mut saw_sidebar = false;
    while !saw_activity_err || !saw_sidebar || errors.len() < 3 {
        match next(&mut rx).await {
            Event::Error(e) => errors.push(e),
            Event::UsersChanged(ids) if ids.contains(&UserId::from("UME")) => {
                saw_self_user = true;
            }
            Event::ActivityView { feed: Err(_), .. } => saw_activity_err = true,
            Event::SidebarChanged => saw_sidebar = true,
            _ => {}
        }
    }
    assert!(saw_self_user);
    assert!(errors.iter().any(|e| e.contains("client.dms")));
    assert!(errors.iter().any(|e| e.contains("emoji.list")));
    assert!(errors.iter().any(|e| e.contains("activity.feed")));
    assert_eq!(
        *core.self_user_id.lock().unwrap(),
        Some(UserId::from("UME"))
    );

    // hydrate_activity when activity_feed succeeds but messages_list fails: reports error, still
    // emits feed, and bundled rows keep their inline fallback author and body instead of going blank.
    {
        let mut state = fake.state.lock().unwrap();
        state.fail_activity_feed = false;
        state.fail_messages_list = true;
        state.activity = api::ActivityFeed {
            items: vec![
                api::ActivityItem {
                    kind: api::ActivityKind::Mention,
                    unread: true,
                    feed_ts: Ts::from("5.0"),
                    key: "at_user-C1-5.0".into(),
                    channel: c1(),
                    ts: Ts::from("5.0"),
                    ..Default::default()
                },
                api::ActivityItem {
                    kind: api::ActivityKind::Dm,
                    unread: true,
                    feed_ts: Ts::from("6.1"),
                    key: "dm-D1".into(),
                    channel: ChannelId::from("D1"),
                    ts: Ts::from("6.1"),
                    actor: Some(UserId::from("UFALLBACK")),
                    message: Some(Message {
                        ts: Ts::from("6.9"),
                        user: Some(UserId::from("UFALLBACK")),
                        text: "inline fallback body".into(),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
    }
    core.handle(Command::Messaging(MessagingCommand::FetchActivity {
        with_bodies: true,
        cursor: None,
        filter: api::ActivityFeedFilter::default(),
    }))
    .await;
    // Hydrate's own last events may still be on their way.
    loop {
        if let Event::Error(e) = next(&mut rx).await
            && e.contains("messages.list")
        {
            break;
        }
    }
    let feed = loop {
        if let Event::ActivityView { feed: Ok(feed), .. } = next(&mut rx).await {
            break feed;
        }
    };
    assert!(feed.items[0].message.is_none());
    assert_eq!(
        feed.items[1].actor,
        Some(UserId::from("UFALLBACK")),
        "bundled row must keep fallback author when messages.list fails"
    );
    assert_eq!(
        feed.items[1].message.as_ref().map(|m| m.text.as_str()),
        Some("inline fallback body"),
        "bundled row must keep inline fallback body when messages.list fails"
    );
}

#[tokio::test(start_paused = true)]
async fn command_groups_slash_block_mark_all_close_and_channel_admin() {
    let fake = FakeBackend::with_history(1..=20);
    {
        let mut state = fake.state.lock().unwrap();
        state.run_command_error = Some("unknown_command".into());
        state.mark_all_read_ok = true;
        state.members = vec![UserId::from("U1"), UserId::from("U2")];
    }
    let (store, events, mut rx) = fake_core_parts();
    store
        .lock()
        .unwrap()
        .upsert_conversation(
            &TeamId::from("T1"),
            &Conversation {
                id: c1(),
                name: Some("general".into()),
                is_channel: true,
                is_member: true,
                ..Default::default()
            },
        )
        .unwrap();
    let mut core = Core::new(
        fake.clone(),
        Arc::clone(&store),
        TeamId::from("T1"),
        events,
        test_media_tx(),
    )
    .await;

    // RunCommand -> Slack error becomes CommandFailed.
    core.handle(Command::Messaging(MessagingCommand::RunCommand {
        channel: c1(),
        command: "/nope".into(),
        args: "".into(),
        thread_ts: None,
        app_id: None,
    }))
    .await;
    assert_eq!(
        next(&mut rx).await,
        Event::CommandFailed {
            command: "/nope".into(),
            error: "unknown_command".into(),
        }
    );

    // BlockAction with team: None defaults to workspace TeamId("T1").
    core.handle(Command::Collab(CollabCommand::BlockAction {
        bot: BotId::from("B1"),
        app_id: "A1".into(),
        team: None,
        action: serde_json::json!({"action_id": "btn"}),
        container: api::ActionContainer {
            channel: c1(),
            message_ts: Ts::from("1.0"),
            attachment_id: None,
            is_ephemeral: false,
            view_id: None,
        },
    }))
    .await;
    // AttachmentAction forwards service_id + payload to chat.attachmentAction.
    let att_payload = api::AttachmentActionPayload {
        channel: c1(),
        message_ts: Ts::from("1.0"),
        attachment_id: "1".into(),
        callback_id: "alert_65557".into(),
        is_ephemeral: false,
        action: serde_json::json!({"name": "close", "type": "button", "value": "65557"}),
    };
    core.handle(Command::Collab(CollabCommand::AttachmentAction {
        service_id: BotId::from("B0OPS"),
        payload: att_payload.clone(),
    }))
    .await;
    // MarkAllRead calls mark_all_read + emits Conversations for updated rows + Counts.
    core.handle(Command::Messaging(MessagingCommand::MarkAllRead))
        .await;
    assert_eq!(next(&mut rx).await, Event::Conversations(vec![c1()]));
    assert!(matches!(next(&mut rx).await, Event::Counts(_)));
    assert_eq!(
        fake.state.lock().unwrap().block_action_calls,
        vec![(BotId::from("B1"), "A1".into(), TeamId::from("T1"))]
    );
    assert_eq!(
        fake.state.lock().unwrap().attachment_action_calls,
        vec![(BotId::from("B0OPS"), att_payload)]
    );
    assert_eq!(fake.state.lock().unwrap().mark_all_read_calls, 1);

    // CloseConversation aborts active backfill and allows re-opening later.
    core.open(c1());
    assert_eq!(next(&mut rx).await, Event::StoreChanged { channel: c1() });
    core.handle(Command::Channel(ChannelCommand::CloseConversation(c1())))
        .await;
    assert!(!core.backfills.contains_key(&c1()));
    core.open(c1());
    assert!(core.backfills.contains_key(&c1()));
    core.handle(Command::Channel(ChannelCommand::CloseConversation(c1())))
        .await;

    // CreateChannel (with purpose), RenameChannel, Archive/Unarchive, Delete, ConvertPrivate, Invite.
    core.handle(Command::Channel(ChannelCommand::CreateChannel {
        name: "launch".into(),
        is_private: true,
        purpose: Some("Launch coordination".into()),
    }))
    .await;
    assert_eq!(
        next(&mut rx).await,
        Event::Conversations(vec![ChannelId::from("CNEW1")])
    );
    assert_eq!(
        next(&mut rx).await,
        Event::ConversationOpened(ChannelId::from("CNEW1"))
    );

    core.handle(Command::Channel(ChannelCommand::RenameChannel {
        channel: c1(),
        name: "general-v2".into(),
    }))
    .await;
    assert_eq!(next(&mut rx).await, Event::Conversations(vec![c1()]));

    core.handle(Command::Channel(ChannelCommand::ArchiveChannel(c1())))
        .await;
    assert_eq!(next(&mut rx).await, Event::Conversations(vec![c1()]));
    assert!(
        store
            .lock()
            .unwrap()
            .conversation(&TeamId::from("T1"), &c1())
            .unwrap()
            .unwrap()
            .is_archived
    );

    core.handle(Command::Channel(ChannelCommand::UnarchiveChannel(c1())))
        .await;
    assert_eq!(next(&mut rx).await, Event::Conversations(vec![c1()]));
    assert!(
        !store
            .lock()
            .unwrap()
            .conversation(&TeamId::from("T1"), &c1())
            .unwrap()
            .unwrap()
            .is_archived
    );

    core.handle(Command::Channel(ChannelCommand::DeleteChannel(c1())))
        .await;
    assert_eq!(next(&mut rx).await, Event::Conversations(vec![c1()]));
    let deleted = store
        .lock()
        .unwrap()
        .conversation(&TeamId::from("T1"), &c1())
        .unwrap()
        .unwrap();
    assert!(deleted.is_archived && !deleted.is_member);

    core.handle(Command::Channel(ChannelCommand::ConvertChannelToPrivate(
        c1(),
    )))
    .await;
    assert_eq!(next(&mut rx).await, Event::Conversations(vec![c1()]));
    assert_eq!(next(&mut rx).await, Event::SidebarChanged);

    core.handle(Command::Channel(ChannelCommand::InviteToChannel {
        channel: c1(),
        users: vec![UserId::from("U2")],
    }))
    .await;
    assert!(
        matches!(next(&mut rx).await, Event::ConversationInfo { channel, .. } if channel == c1())
    );
    assert_eq!(next(&mut rx).await, Event::Conversations(vec![c1()]));
}

#[tokio::test]
async fn command_groups_profile_gifs_quick_switch_canvas_lists_files_extras_and_drop_shutdown() {
    let fake = FakeBackend::default();
    {
        let mut state = fake.state.lock().unwrap();
        state.profile_update_response = Some(crate::types::Profile {
            display_name: Some("Updated Me".into()),
            ..Default::default()
        });
        state.user_profile_response = Some(crate::types::Profile {
            pronouns: Some("   ".into()),
            fields: Some(serde_json::json!({
                "Xf1": { "label": "Inline Label", "value": "  Val1  " },
                "Xf2": { "value": "Val2" },
                "Xf3": { "value": "Val3" },
                "XfEmpty": { "label": "Skip", "value": "   " }
            })),
            ..Default::default()
        });
        state.team_profile_fields_response =
            HashMap::from([("Xf2".to_owned(), "Team Label".to_owned())]);
        state.list_data = api::SlackListData {
            file_id: "FLIST1".into(),
            title: "Tasks".into(),
            ..Default::default()
        };
        state.files_favorites = vec!["F1".into()];
        state.files_collections = vec![api::FileCollection {
            id: "COL1".into(),
            name: "Specs".into(),
            emoji: "book".into(),
            file_ids: vec!["F1".into()],
        }];
        state.files_deleted = vec![api::DeletedFile {
            id: "FDEL1".into(),
            title: "Old Canvas".into(),
            date_delete: 123,
            file_type: "quip".into(),
        }];
    }
    let (store, events, mut rx) = fake_core_parts();
    store
        .lock()
        .unwrap()
        .upsert_user(
            &TeamId::from("T1"),
            &User {
                id: UserId::from("UME"),
                name: "me".into(),
                ..Default::default()
            },
        )
        .unwrap();
    let mut core = Core::new(
        fake.clone(),
        Arc::clone(&store),
        TeamId::from("T1"),
        events,
        test_media_tx(),
    )
    .await;
    *core.self_user_id.lock().unwrap() = Some(UserId::from("UME"));

    // UpdateProfile updates stored self user & emits UsersChanged.
    core.handle(Command::Workspace(WorkspaceCommand::UpdateProfile {
        update: api::ProfileUpdate {
            display_name: Some("Updated Me".into()),
            ..Default::default()
        },
    }))
    .await;
    assert_eq!(
        next(&mut rx).await,
        Event::UsersChanged(vec![UserId::from("UME")])
    );
    let me = store
        .lock()
        .unwrap()
        .users(&TeamId::from("T1"))
        .unwrap()
        .into_iter()
        .find(|u| u.id == UserId::from("UME"))
        .unwrap();
    assert_eq!(me.profile.display_name.as_deref(), Some("Updated Me"));

    // FetchUserProfile: inline label > team label > field id; blank value skipped; blank pronouns -> None.
    core.handle(Command::Workspace(WorkspaceCommand::FetchUserProfile(
        UserId::from("U2"),
    )))
    .await;
    let Event::UserProfileLoaded {
        user,
        pronouns,
        mut fields,
        locked_fields,
    } = next(&mut rx).await
    else {
        panic!("expected UserProfileLoaded");
    };
    assert_eq!(user, UserId::from("U2"));
    assert_eq!(pronouns, None);
    assert!(locked_fields.is_empty());
    fields.sort();
    assert_eq!(
        fields,
        vec![
            ("Inline Label".into(), "Val1".into()),
            ("Team Label".into(), "Val2".into()),
            ("Xf3".into(), "Val3".into()),
        ]
    );

    // SearchGifs: blank -> gif_featured, non-blank -> gif_search.
    core.handle(Command::Collab(CollabCommand::SearchGifs {
        query: "   ".into(),
    }))
    .await;
    assert!(matches!(next(&mut rx).await, Event::GifResults { gifs, .. } if gifs[0].id == "g1"));
    core.handle(Command::Collab(CollabCommand::SearchGifs {
        query: "cats".into(),
    }))
    .await;
    assert!(matches!(next(&mut rx).await, Event::GifResults { gifs, .. } if gifs[0].id == "g2"));
    assert_eq!(fake.state.lock().unwrap().gif_featured_calls, 1);
    assert_eq!(
        fake.state.lock().unwrap().gif_search_calls,
        vec!["cats".to_owned()]
    );

    // QuickSwitchSearch: blank is no-op, non-blank calls edge_search.
    core.handle(Command::Collab(CollabCommand::QuickSwitchSearch {
        query: "  ".into(),
    }))
    .await;
    core.handle(Command::Collab(CollabCommand::QuickSwitchSearch {
        query: "bob".into(),
    }))
    .await;
    assert!(matches!(
        next(&mut rx).await,
        Event::QuickSwitchResults { query, results } if query == "bob" && results.users.len() == 1
    ));
    assert_eq!(
        fake.state.lock().unwrap().edge_search_calls,
        vec![(TeamId::from("T1"), "bob".to_owned())]
    );

    // LoadCanvas (ok + err), CreateCanvas, EditCanvas.
    core.handle(Command::Collab(CollabCommand::LoadCanvas {
        file_id: "FC1".into(),
    }))
    .await;
    assert!(matches!(
        next(&mut rx).await,
        Event::CanvasLoaded { file_id, html: Ok(_), .. } if file_id == "FC1"
    ));
    assert!(matches!(
        next(&mut rx).await,
        Event::CanvasMetaLoaded { file_id, meta }
            if file_id == "FC1" && meta.comment_channel_id == ChannelId::from("CC1")
    ));
    fake.state.lock().unwrap().fail_canvas_html = true;
    core.handle(Command::Collab(CollabCommand::LoadCanvas {
        file_id: "FC_BAD".into(),
    }))
    .await;
    assert!(matches!(
        next(&mut rx).await,
        Event::CanvasLoaded { file_id, title, html: Err(_) } if file_id == "FC_BAD" && title == "Canvas"
    ));
    fake.state.lock().unwrap().fail_canvas_html = false;

    core.handle(Command::Collab(CollabCommand::CreateCanvas {
        title: "Doc".into(),
        markdown: "# Hi".into(),
        channel: Some(c1()),
    }))
    .await;
    assert_eq!(
        next(&mut rx).await,
        Event::CanvasCreated {
            file_id: "FCANVAS1".into(),
            title: "Doc".into(),
            channel: Some(c1()),
        }
    );

    core.handle(Command::Collab(CollabCommand::EditCanvas {
        file_id: "FCANVAS1".into(),
        op: api::CanvasEditOp::InsertAtEnd {
            markdown: "More".into(),
        },
    }))
    .await;
    assert!(matches!(
        next(&mut rx).await,
        Event::CanvasLoaded { file_id, html: Ok(_), .. } if file_id == "FCANVAS1"
    ));
    assert!(matches!(
        next(&mut rx).await,
        Event::CanvasMetaLoaded { file_id, .. } if file_id == "FCANVAS1"
    ));

    // LoadList & CreateListItem.
    core.handle(Command::Collab(CollabCommand::LoadList {
        file_id: "FLIST1".into(),
    }))
    .await;
    assert!(matches!(
        next(&mut rx).await,
        Event::ListLoaded { file_id, list: Ok(ref l) } if file_id == "FLIST1" && l.title == "Tasks"
    ));
    assert!(matches!(
        next(&mut rx).await,
        Event::ListMetaLoaded { file_id, .. } if file_id == "FLIST1"
    ));
    core.handle(Command::Collab(CollabCommand::CreateListItem {
        list_id: "FLIST1".into(),
        initial_fields: vec![],
    }))
    .await;
    assert!(matches!(
        next(&mut rx).await,
        Event::ListLoaded { file_id, list: Ok(_) } if file_id == "FLIST1"
    ));
    assert!(matches!(
        next(&mut rx).await,
        Event::ListMetaLoaded { file_id, .. } if file_id == "FLIST1"
    ));

    // LoadFilesExtras.
    core.handle(Command::Collab(CollabCommand::LoadFilesExtras))
        .await;
    assert!(matches!(
        next(&mut rx).await,
        Event::FilesExtrasLoaded {
            favorites: Some(favorites),
            collections: Some(collections),
            deleted: Some(deleted),
        } if favorites == vec!["F1".to_owned()] && collections.len() == 1 && deleted.len() == 1
    ));

    // Dropping the command sender shuts down `run` loop cleanly.
    let (cmd_tx, cmd_rx) = mpsc::unbounded();
    let run_task = tokio::spawn(run(core, cmd_rx, None));
    drop(cmd_tx);
    tokio::time::timeout(Duration::from_secs(2), run_task)
        .await
        .expect("run loop must exit when command sender drops")
        .unwrap();
}

#[tokio::test]
async fn huddle_watcher_ignores_stale_generation_idle_and_preserves_new_session() {
    let (_store, events, mut rx) = fake_core_parts();
    let huddle = Arc::new(Mutex::new(HuddleSlot {
        generation: Arc::new(AtomicU64::new(2)),
        joining: true,
        joining_channel: None,
        handle: None,
        call_id: Some("R_NEW".into()),
    }));

    // Old watcher (gen 1) emits Idle after gen 2 has started: must NOT clobber call_id or emit Idle.
    let (tx1, rx1) = tokio::sync::mpsc::unbounded_channel();
    commands::spawn_huddle_watcher(
        Arc::clone(&huddle),
        1,
        rx1,
        events.clone(),
        test_media_tx(),
        None,
    );
    tx1.send(crate::huddle::HuddleUpdate::State(Box::new(
        crate::huddle::HuddleSessionSnapshot {
            phase: crate::huddle::HuddlePhase::Idle,
            ..Default::default()
        },
    )))
    .unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(
        huddle.lock().unwrap().call_id.as_deref(),
        Some("R_NEW"),
        "stale watcher must never clobber newer session call_id"
    );
    assert!(
        rx.try_recv().is_err(),
        "stale watcher must not emit Idle over active gen"
    );

    // Current watcher (gen 2) emits Idle: clears call_id and emits HuddleSessionChanged(Idle).
    let (tx2, rx2) = tokio::sync::mpsc::unbounded_channel();
    commands::spawn_huddle_watcher(Arc::clone(&huddle), 2, rx2, events, test_media_tx(), None);
    tx2.send(crate::huddle::HuddleUpdate::State(Box::new(
        crate::huddle::HuddleSessionSnapshot {
            phase: crate::huddle::HuddlePhase::Idle,
            ..Default::default()
        },
    )))
    .unwrap();
    assert!(matches!(
        next(&mut rx).await,
        Event::Huddle(HuddleEvent::SessionChanged(s)) if s.phase == crate::huddle::HuddlePhase::Idle
    ));
    assert!(huddle.lock().unwrap().call_id.is_none());
}

#[tokio::test]
async fn canvas_delete_access_and_comments_command_event_round_trips() {
    let fake = FakeBackend::default();
    let (store, events, mut rx) = fake_core_parts();
    let mut core = Core::new(
        fake.clone(),
        store,
        TeamId::from("T1"),
        events,
        test_media_tx(),
    )
    .await;

    // 1. DeleteCanvas (ok + formatted Slack error)
    core.handle(Command::Collab(CollabCommand::DeleteCanvas {
        canvas_id: "F0DEL".into(),
    }))
    .await;
    assert_eq!(
        next(&mut rx).await,
        Event::CanvasDeleted {
            canvas_id: "F0DEL".into(),
            result: Ok(()),
        }
    );
    assert_eq!(
        fake.state.lock().unwrap().canvases_delete_calls,
        vec!["F0DEL"]
    );

    fake.state.lock().unwrap().canvases_delete_error = Some("cant_delete_file".into());
    core.handle(Command::Collab(CollabCommand::DeleteCanvas {
        canvas_id: "F0LOCKED".into(),
    }))
    .await;
    assert_eq!(
        next(&mut rx).await,
        Event::CanvasDeleted {
            canvas_id: "F0LOCKED".into(),
            result: Err(api::format_canvas_error("cant_delete_file")),
        }
    );
    fake.state.lock().unwrap().canvases_delete_error = None;

    // 2. SetCanvasAccess to channels and users makes one call per side (Slack takes channels XOR
    //    users) and shares the permalink into each channel.
    core.handle(Command::Collab(CollabCommand::SetCanvasAccess {
        canvas_id: "F0SHARE".into(),
        access_level: api::CanvasAccessLevel::Write,
        channel_ids: vec![ChannelId::from("C1"), ChannelId::from("C2")],
        user_ids: vec![UserId::from("U9")],
        post_permalink: Some("https://acme.slack.com/docs/T1/F0SHARE".into()),
    }))
    .await;
    assert!(matches!(
        next(&mut rx).await,
        Event::CanvasAccessUpdated { canvas_id, summary, result: Ok(()) }
            if canvas_id == "F0SHARE"
                && summary == "Granted write access to 2 channel(s) and 1 user(s)"
    ));
    {
        let st = fake.state.lock().unwrap();
        let sides: Vec<(usize, usize)> = st
            .canvases_access_set_calls
            .iter()
            .map(|(_, _, channels, users)| (channels.len(), users.len()))
            .collect();
        assert_eq!(sides, [(2, 0), (0, 1)]);
        assert_eq!(
            st.posted_messages,
            vec![
                (
                    ChannelId::from("C1"),
                    "https://acme.slack.com/docs/T1/F0SHARE".to_owned()
                ),
                (
                    ChannelId::from("C2"),
                    "https://acme.slack.com/docs/T1/F0SHARE".to_owned()
                ),
            ]
        );
    }

    // 3. DeleteCanvasAccess (ok + formatted error)
    core.handle(Command::Collab(CollabCommand::DeleteCanvasAccess {
        canvas_id: "F0SHARE".into(),
        channel_ids: vec![],
        user_ids: vec![UserId::from("U7")],
    }))
    .await;
    assert!(matches!(
        next(&mut rx).await,
        Event::CanvasAccessUpdated { canvas_id, result: Ok(()), .. } if canvas_id == "F0SHARE"
    ));
    assert_eq!(
        fake.state
            .lock()
            .unwrap()
            .canvases_access_delete_calls
            .len(),
        1
    );

    fake.state.lock().unwrap().canvases_access_error = Some("restricted_action".into());
    core.handle(Command::Collab(CollabCommand::SetCanvasAccess {
        canvas_id: "F0SHARE".into(),
        access_level: api::CanvasAccessLevel::Owner,
        channel_ids: vec![],
        user_ids: vec![UserId::from("U8")],
        post_permalink: None,
    }))
    .await;
    assert!(matches!(
        next(&mut rx).await,
        Event::CanvasAccessUpdated { canvas_id, result: Err(ref msg), .. }
            if canvas_id == "F0SHARE" && msg == &api::format_canvas_error("restricted_action")
    ));
    fake.state.lock().unwrap().canvases_access_error = None;

    // 4. LoadCanvasComments & PostCanvasComment
    let sample_thread = api::CanvasCommentThread {
        root_ts: Ts::from("1700.1"),
        author: Some(UserId::from("U1")),
        text: "Check numbers".into(),
        reply_count: 1,
        replies: vec![api::CanvasCommentReply {
            ts: Ts::from("1700.2"),
            author: Some(UserId::from("U2")),
            text: "Verified".into(),
        }],
        resolved: false,
    };
    fake.state.lock().unwrap().canvas_comments = vec![sample_thread.clone()];
    core.handle(Command::Collab(CollabCommand::LoadCanvasComments {
        canvas_id: "F0CMT".into(),
    }))
    .await;
    assert_eq!(
        next(&mut rx).await,
        Event::CanvasCommentsLoaded {
            canvas_id: "F0CMT".into(),
            result: Ok(vec![sample_thread]),
        }
    );

    core.handle(Command::Collab(CollabCommand::PostCanvasComment {
        canvas_id: "F0CMT".into(),
        text: "Thanks!".into(),
        thread_ts: Some(Ts::from("1700.1")),
    }))
    .await;
    assert_eq!(
        next(&mut rx).await,
        Event::CanvasCommentPosted {
            canvas_id: "F0CMT".into(),
            result: Ok(()),
        }
    );
    assert_eq!(
        fake.state.lock().unwrap().canvas_comment_posts,
        vec![(
            "F0CMT".to_owned(),
            "Thanks!".to_owned(),
            Some(Ts::from("1700.1"))
        )]
    );

    // 5. ResolveCanvasComment (resolve + reopen) & ResolveAllCanvasComments
    core.handle(Command::Collab(CollabCommand::ResolveCanvasComment {
        canvas_id: "F0CMT".into(),
        thread_ts: Ts::from("1700.1"),
        resolved: true,
    }))
    .await;
    assert_eq!(
        next(&mut rx).await,
        Event::CanvasCommentResolved {
            canvas_id: "F0CMT".into(),
            thread_ts: Ts::from("1700.1"),
            resolved: true,
            result: Ok(()),
        }
    );

    core.handle(Command::Collab(CollabCommand::ResolveCanvasComment {
        canvas_id: "F0CMT".into(),
        thread_ts: Ts::from("1700.1"),
        resolved: false,
    }))
    .await;
    assert_eq!(
        next(&mut rx).await,
        Event::CanvasCommentResolved {
            canvas_id: "F0CMT".into(),
            thread_ts: Ts::from("1700.1"),
            resolved: false,
            result: Ok(()),
        }
    );

    core.handle(Command::Collab(CollabCommand::ResolveAllCanvasComments {
        canvas_id: "F0CMT".into(),
    }))
    .await;
    assert_eq!(
        next(&mut rx).await,
        Event::CanvasCommentResolved {
            canvas_id: "F0CMT".into(),
            thread_ts: Ts::default(),
            resolved: true,
            result: Ok(()),
        }
    );

    {
        let st = fake.state.lock().unwrap();
        assert_eq!(
            st.quip_archive_calls,
            vec![
                (ChannelId::from("C0CMT"), Ts::from("1700.1"), true),
                (ChannelId::from("C0CMT"), Ts::from("1700.1"), false),
            ]
        );
        assert_eq!(st.quip_archive_all_calls, vec![ChannelId::from("C0CMT")]);
    }
}

#[tokio::test]
async fn stealth_mode_suppresses_read_receipts_and_typing_until_disabled() {
    let fake = FakeBackend::default();
    fake.state.lock().unwrap().mark_read_ok = true;
    fake.state.lock().unwrap().mark_all_read_ok = true;
    let (store, events, _rx) = fake_core_parts();
    let mut core = Core::new(
        fake.clone(),
        store,
        TeamId::from("T1"),
        events,
        test_media_tx(),
    )
    .await;

    core.handle(Command::Workspace(WorkspaceCommand::SetStealthMode(true)))
        .await;
    core.handle(Command::Messaging(MessagingCommand::MarkRead {
        channel: ChannelId::from("C1"),
        ts: Ts::from("1700.1"),
    }))
    .await;
    core.handle(Command::Messaging(MessagingCommand::MarkThreadRead {
        channel: ChannelId::from("C1"),
        thread_ts: Ts::from("1700.1"),
        ts: Ts::from("1700.2"),
    }))
    .await;
    core.handle(Command::Messaging(MessagingCommand::MarkAllRead))
        .await;
    core.handle(Command::Messaging(MessagingCommand::Typing {
        channel: ChannelId::from("C1"),
        thread_ts: None,
    }))
    .await;
    tokio::task::yield_now().await;
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;

    {
        let st = fake.state.lock().unwrap();
        assert!(
            st.mark_calls.is_empty(),
            "stealth mode must suppress mark_read"
        );
        assert!(
            st.thread_mark_calls.is_empty(),
            "stealth mode must suppress mark_thread_read"
        );
        assert_eq!(
            st.mark_all_read_calls, 0,
            "stealth mode must suppress mark_all_read"
        );
    }

    // Disabling stealth mode resumes read receipts cleanly.
    core.handle(Command::Workspace(WorkspaceCommand::SetStealthMode(false)))
        .await;
    core.handle(Command::Messaging(MessagingCommand::MarkRead {
        channel: ChannelId::from("C1"),
        ts: Ts::from("1700.1"),
    }))
    .await;
    core.handle(Command::Messaging(MessagingCommand::MarkAllRead))
        .await;
    tokio::time::sleep(std::time::Duration::from_millis(30)).await;

    {
        let st = fake.state.lock().unwrap();
        assert_eq!(st.mark_calls.len(), 1);
        assert_eq!(st.mark_all_read_calls, 1);
    }
}

#[tokio::test]
async fn huddle_watcher_persists_finalized_multilingual_captions_and_skips_partials_and_dups() {
    let (store, events, mut rx) = fake_core_parts();
    let huddle = Arc::new(Mutex::new(HuddleSlot {
        generation: Arc::new(AtomicU64::new(1)),
        joining: false,
        joining_channel: None,
        call_id: Some("R0BILINGUAL".into()),
        handle: None,
    }));
    let enabled = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let persist = commands::huddle::TranscriptPersistCtx {
        store: Arc::clone(&store),
        workspace: TeamId::from("T1"),
        channel: ChannelId::from("C1"),
        call_id: "R0BILINGUAL".into(),
        thread_root_ts: Some(Ts::from("1700.1")),
        source: "chime",
        enabled: Arc::clone(&enabled),
    };
    let (tx, upd_rx) = tokio::sync::mpsc::unbounded_channel();
    commands::spawn_huddle_watcher(
        Arc::clone(&huddle),
        1,
        upd_rx,
        events,
        test_media_tx(),
        Some(persist),
    );

    // 1. Partial caption -> emitted to UI, NOT persisted to SQLite.
    tx.send(crate::huddle::HuddleUpdate::DataEvent(
        crate::huddle::HuddleDataEvent::Caption {
            user: UserId::from("U1"),
            text: "Vi ska...".into(),
            is_partial: true,
            at_ms: 1_700_000_001_000,
            lang: Some("sv".into()),
        },
    ))
    .unwrap();
    // 2. Final Swedish caption -> persisted.
    tx.send(crate::huddle::HuddleUpdate::DataEvent(
        crate::huddle::HuddleDataEvent::Caption {
            user: UserId::from("U1"),
            text: "Vi ska lansera idag".into(),
            is_partial: false,
            at_ms: 1_700_000_002_000,
            lang: Some("sv".into()),
        },
    ))
    .unwrap();
    // 3. Duplicate within 2.5s -> skipped.
    tx.send(crate::huddle::HuddleUpdate::DataEvent(
        crate::huddle::HuddleDataEvent::Caption {
            user: UserId::from("U1"),
            text: "Vi ska lansera idag".into(),
            is_partial: false,
            at_ms: 1_700_000_003_000,
            lang: Some("sv".into()),
        },
    ))
    .unwrap();
    // 4. Final English code-switched caption -> persisted.
    tx.send(crate::huddle::HuddleUpdate::DataEvent(
        crate::huddle::HuddleDataEvent::Caption {
            user: UserId::from("U2"),
            text: "Let's ship it after the standup".into(),
            is_partial: false,
            at_ms: 1_700_000_005_000,
            lang: Some("en".into()),
        },
    ))
    .unwrap();

    for _ in 0..4 {
        let _ = next(&mut rx).await;
    }
    drop(tx);
    wait_until(
        "async transcript writer persists finalized captions",
        || {
            store
                .lock()
                .unwrap()
                .huddle_transcript_for_call(&TeamId::from("T1"), "R0BILINGUAL")
                .unwrap()
                .len()
                == 2
        },
    )
    .await;

    let stored = store
        .lock()
        .unwrap()
        .huddle_transcript_for_call(&TeamId::from("T1"), "R0BILINGUAL")
        .unwrap();
    assert_eq!(stored.len(), 2);
    assert_eq!(stored[0].text, "Vi ska lansera idag");
    assert_eq!(stored[0].lang.as_deref(), Some("sv"));
    assert_eq!(stored[1].text, "Let's ship it after the standup");
    assert_eq!(stored[1].lang.as_deref(), Some("en"));
}

#[tokio::test]
async fn stealth_mode_blocks_mark_read_in_offline_queue_and_during_flush() {
    let fake = FakeBackend::default();
    fake.state.lock().expect("lock").mark_read_ok = true;
    let (store, events, mut rx) = fake_core_parts();
    let mut core = Core::new(
        fake.clone(),
        Arc::clone(&store),
        TeamId::from("T1"),
        events,
        test_media_tx(),
    )
    .await;

    // Case 1: Stealth mode enabled BEFORE going offline -> MarkRead is never queued.
    core.handle(Command::Workspace(WorkspaceCommand::SetStealthMode(true)))
        .await;
    core.on_rtm(RtmEvent::State(ConnectionState::Disconnected {
        reason: "offline".into(),
    }))
    .await;
    assert!(matches!(next(&mut rx).await, Event::Connection(_)));

    core.handle(Command::Messaging(MessagingCommand::MarkRead {
        channel: c1(),
        ts: Ts::from("10.0"),
    }))
    .await;
    assert!(
        core.offline_queue.is_empty(),
        "stealth mode must prevent MarkRead from entering offline queue"
    );
    assert!(
        store
            .lock()
            .expect("lock")
            .list_offline(&TeamId::from("T1"))
            .expect("list")
            .is_empty()
    );

    // Case 2: MarkRead queued while stealth mode is OFF, then stealth mode is turned ON before
    // reconnect -> flushing must NOT call backend.mark_read!
    core.handle(Command::Workspace(WorkspaceCommand::SetStealthMode(false)))
        .await;
    core.handle(Command::Messaging(MessagingCommand::MarkRead {
        channel: c1(),
        ts: Ts::from("20.0"),
    }))
    .await;
    assert_eq!(next(&mut rx).await, Event::OfflineQueueChanged(1));

    core.handle(Command::Workspace(WorkspaceCommand::SetStealthMode(true)))
        .await;
    core.on_rtm(RtmEvent::State(ConnectionState::Connected {
        fast_reconnect: false,
    }))
    .await;
    assert_eq!(next(&mut rx).await, Event::OfflineQueueChanged(0));
    assert!(matches!(next(&mut rx).await, Event::Connection(_)));
    wait_until("suppressed queued MarkRead row deleted from SQLite", || {
        store
            .lock()
            .expect("lock")
            .list_offline(&TeamId::from("T1"))
            .expect("list")
            .is_empty()
    })
    .await;
    assert!(
        fake.state.lock().expect("lock").mark_calls.is_empty(),
        "stealth mode must suppress queued MarkRead during reconnect flush"
    );
}

#[tokio::test]
async fn refresh_conversation_merges_without_clobbering_existing_metadata() {
    let fake = FakeBackend::default();
    fake.set_info(Conversation {
        id: c1(),
        is_archived: true,
        ..Default::default()
    });
    let (store, events, mut rx) = fake_core_parts();
    store
        .lock()
        .expect("lock")
        .upsert_conversation(
            &TeamId::from("T1"),
            &Conversation {
                id: c1(),
                name: Some("general".into()),
                is_channel: true,
                is_member: true,
                topic: Some(crate::types::TopicPurpose {
                    value: "Company news".into(),
                    ..Default::default()
                }),
                last_read: Some(Ts::from("42.0")),
                ..Default::default()
            },
        )
        .expect("seed");

    let mut core = Core::new(
        fake.clone(),
        Arc::clone(&store),
        TeamId::from("T1"),
        events,
        test_media_tx(),
    )
    .await;
    let ev: SlackEvent =
        serde_json::from_str(r#"{"type":"channel_archive","channel":"C1"}"#).expect("event");
    core.on_rtm(RtmEvent::Event(ev)).await;
    assert_eq!(next(&mut rx).await, Event::Conversations(vec![c1()]));

    let stored = store
        .lock()
        .expect("lock")
        .conversation(&TeamId::from("T1"), &c1())
        .expect("query")
        .expect("row");
    assert!(stored.is_archived, "fresh archived flag applied");
    assert_eq!(stored.name.as_deref(), Some("general"));
    assert!(stored.is_member, "existing membership preserved");
    assert_eq!(
        stored.topic.as_ref().map(|t| t.value.as_str()),
        Some("Company news")
    );
    assert_eq!(stored.last_read, Some(Ts::from("42.0")));
}

#[tokio::test]
async fn rtm_bot_info_resolution_does_not_block_event_loop() {
    let fake = FakeBackend::default();
    let gate = Arc::new(tokio::sync::Notify::new());
    {
        let mut st = fake.state.lock().expect("lock");
        st.bot_info_gate = Some(Arc::clone(&gate));
        st.bots.insert(
            BotId::from("BSLOW"),
            BotProfile {
                id: BotId::from("BSLOW"),
                name: "SlowBot".into(),
                ..Default::default()
            },
        );
    }
    let (store, events, mut rx) = fake_core_parts();
    store
        .lock()
        .unwrap()
        .upsert_conversation(
            &TeamId::from("T1"),
            &Conversation {
                id: c1(),
                name: Some("general".into()),
                is_channel: true,
                ..Default::default()
            },
        )
        .unwrap();
    let mut core = Core::new(
        fake.clone(),
        Arc::clone(&store),
        TeamId::from("T1"),
        events,
        test_media_tx(),
    )
    .await;

    let ev: SlackEvent = serde_json::from_str(
        r#"{"type":"message","channel":"C1","ts":"77.0","text":"hello","bot_id":"BSLOW"}"#,
    )
    .expect("event");
    // Must complete immediately without waiting for `gate`!
    tokio::time::timeout(Duration::from_millis(250), core.on_rtm(RtmEvent::Event(ev)))
        .await
        .expect("on_rtm must not block waiting on bots.info");
    assert_eq!(next(&mut rx).await, Event::StoreChanged { channel: c1() });
    assert!(matches!(next(&mut rx).await, Event::MessagePosted { .. }));

    // Release the slow bots.info call: profile lands asynchronously.
    gate.notify_one();
    assert_eq!(next(&mut rx).await, Event::StoreChanged { channel: c1() });
    assert!(matches!(
        next(&mut rx).await,
        Event::BotProfileLoaded { bot_id, profile }
            if bot_id == BotId::from("BSLOW") && profile.name == "SlowBot"
    ));
}

#[tokio::test]
async fn shutdown_aborts_tracked_background_tasks() {
    let fake = FakeBackend::default();
    let gate = Arc::new(tokio::sync::Notify::new());
    fake.state.lock().expect("lock").bot_info_gate = Some(Arc::clone(&gate));
    let (store, events, _rx) = fake_core_parts();
    let mut core = Core::new(
        fake.clone(),
        store,
        TeamId::from("T1"),
        events,
        test_media_tx(),
    )
    .await;

    core.handle(Command::Workspace(WorkspaceCommand::ResolveBots(vec![
        BotId::from("BHANG"),
    ])))
    .await;
    tokio::task::yield_now().await;
    assert!(
        core.tasks.active_count() >= 1,
        "in-flight task must be tracked"
    );

    core.shutdown().await;
    assert_eq!(
        core.tasks.active_count(),
        0,
        "shutdown must abort all tracked tasks"
    );
}

#[tokio::test]
async fn collab_endpoints_propagate_auth_expired() {
    let fake = FakeBackend::default();
    fake.state.lock().expect("lock").auth_expired_collab = true;
    let (store, events, mut rx) = fake_core_parts();
    let mut core = Core::new(
        fake.clone(),
        store,
        TeamId::from("T1"),
        events,
        test_media_tx(),
    )
    .await;

    core.handle(Command::Collab(CollabCommand::SearchRemoteMessages {
        query: "hello".into(),
        sort: api::SearchSort::Score,
        page: 1,
    }))
    .await;
    // Loads answer first, then report the expired session (`answer_load`).
    assert!(matches!(
        next(&mut rx).await,
        Event::RemoteMessagesPage { result: Err(_), .. }
    ));
    assert_eq!(
        next(&mut rx).await,
        Event::AuthExpired("token_revoked".into())
    );

    core.handle(Command::Collab(CollabCommand::LoadAppHome(c1())))
        .await;
    assert!(matches!(
        next(&mut rx).await,
        Event::AppHomeLoaded { home: Err(_), .. }
    ));
    assert_eq!(
        next(&mut rx).await,
        Event::AuthExpired("token_revoked".into())
    );

    core.handle(Command::Collab(CollabCommand::LoadList {
        file_id: "FL1".into(),
    }))
    .await;
    assert_eq!(
        next(&mut rx).await,
        Event::AuthExpired("token_revoked".into())
    );
    assert!(matches!(
        next(&mut rx).await,
        Event::ListLoaded { list: Err(_), .. }
    ));

    core.handle(Command::Collab(CollabCommand::LoadFilesExtras))
        .await;
    assert_eq!(
        next(&mut rx).await,
        Event::AuthExpired("token_revoked".into())
    );

    core.handle(Command::Collab(CollabCommand::FetchListRecordComments {
        list_id: "FL1".into(),
        record_id: "Rec1".into(),
    }))
    .await;
    assert_eq!(
        next(&mut rx).await,
        Event::AuthExpired("token_revoked".into())
    );
}

#[tokio::test]
async fn huddle_media_uses_dedicated_bounded_channel_and_drops_overflow_without_blocking_events() {
    let huddle = Arc::new(Mutex::new(HuddleSlot::default()));
    huddle
        .lock()
        .unwrap()
        .generation
        .store(1, Ordering::Release);
    let (event_tx, mut event_rx) = mpsc::unbounded();
    let events = Emitter(event_tx);
    let (media_tx, mut media_rx) = mpsc::channel(HUDDLE_MEDIA_CHANNEL_CAPACITY);
    let (upd_tx, upd_rx) = tokio::sync::mpsc::unbounded_channel();

    commands::spawn_huddle_watcher(Arc::clone(&huddle), 1, upd_rx, events, media_tx, None);

    // Flood well past HUDDLE_MEDIA_CHANNEL_CAPACITY (64) without draining `media_rx`:
    // stale media frames must drop via `try_send` instead of stalling the watcher.
    let tile = crate::huddle::VideoTileKey::LocalCamera;
    for seq in 0..(HUDDLE_MEDIA_CHANNEL_CAPACITY * 2) {
        upd_tx
            .send(crate::huddle::HuddleUpdate::VideoFrame {
                tile: tile.clone(),
                frame: crate::huddle::VideoFrame {
                    width: 2,
                    height: 2,
                    data: crate::huddle::VideoFrameData::Bgra(Arc::new(vec![seq as u8; 16])),
                },
            })
            .unwrap();
        upd_tx
            .send(crate::huddle::HuddleUpdate::AudioLevels(
                crate::huddle::HuddleAudioLevels::default(),
            ))
            .unwrap();
    }
    upd_tx
        .send(crate::huddle::HuddleUpdate::VideoTileClosed(tile.clone()))
        .unwrap();
    // Follow immediately with a critical session state change on the ordered `Event` lane.
    upd_tx
        .send(crate::huddle::HuddleUpdate::State(Box::new(
            crate::huddle::HuddleSessionSnapshot {
                phase: crate::huddle::HuddlePhase::Idle,
                ..Default::default()
            },
        )))
        .unwrap();
    drop(upd_tx);

    // The ordered `Event` channel carries the tile closure the full media lane dropped, then the
    // session state change — zero media frames!
    assert_eq!(
        next(&mut event_rx).await,
        Event::Huddle(HuddleEvent::VideoTileClosed(tile.clone()))
    );
    let ev = next(&mut event_rx).await;
    assert!(matches!(
        ev,
        Event::Huddle(HuddleEvent::SessionChanged(s)) if s.phase == crate::huddle::HuddlePhase::Idle
    ));

    // Meanwhile `media_rx` buffered up to the bounded channel capacity (and dropped overflow).
    let mut received = 0usize;
    while media_rx.try_recv().is_ok() {
        received += 1;
    }
    assert!(
        received > 0,
        "expected buffered media frames on huddle_media channel"
    );
    assert!(
        received <= HUDDLE_MEDIA_CHANNEL_CAPACITY + 1,
        "media channel must stay bounded, got {received}"
    );

    // With room on the media lane the closure also queues behind the tile's frames, so the UI
    // never repaints a closed tile from a frame that was still queued.
    let (event_tx, mut event_rx) = mpsc::unbounded();
    let (media_tx, mut media_rx) = mpsc::channel(HUDDLE_MEDIA_CHANNEL_CAPACITY);
    let (upd_tx, upd_rx) = tokio::sync::mpsc::unbounded_channel();
    commands::spawn_huddle_watcher(huddle, 1, upd_rx, Emitter(event_tx), media_tx, None);
    upd_tx
        .send(crate::huddle::HuddleUpdate::VideoFrame {
            tile: tile.clone(),
            frame: crate::huddle::VideoFrame {
                width: 2,
                height: 2,
                data: crate::huddle::VideoFrameData::Bgra(Arc::new(vec![0; 16])),
            },
        })
        .unwrap();
    upd_tx
        .send(crate::huddle::HuddleUpdate::VideoTileClosed(tile.clone()))
        .unwrap();
    assert_eq!(
        next(&mut event_rx).await,
        Event::Huddle(HuddleEvent::VideoTileClosed(tile.clone()))
    );
    assert!(matches!(
        media_rx.try_recv(),
        Ok(HuddleMediaEvent::VideoFrame { .. })
    ));
    assert_eq!(
        media_rx.try_recv().ok(),
        Some(HuddleMediaEvent::VideoTileClosed(tile))
    );
}

#[test]
fn command_domain_sub_enums_convert_into_command() {
    let _: Command = MessagingCommand::MarkAllRead.into();
    let _: Command = ChannelCommand::ArchiveChannel(c1()).into();
    let _: Command = CollabCommand::LoadFilesExtras.into();
    let _: Command = HuddleCommand::Leave.into();
    let _: Command = crate::HuddleControlCommand::SetMuted(true).into();
    let _: Command = WorkspaceCommand::SignOut.into();
}

/// "User group created" waits for Slack: a group is announced only once `usergroups.create`
/// accepted it, and a refused create announces nothing but the error.
#[tokio::test]
async fn creating_a_usergroup_announces_it_only_when_slack_accepts() {
    for refused in [false, true] {
        let fake = FakeBackend::default();
        fake.state
            .lock()
            .expect("lock fake state")
            .fail_usergroup_create = refused;
        let (store, events, mut rx) = fake_core_parts();
        let mut core = Core::new(
            fake.clone(),
            Arc::clone(&store),
            TeamId::from("T1"),
            events,
            test_media_tx(),
        )
        .await;
        core.handle(Command::Workspace(WorkspaceCommand::CreateUsergroup {
            name: "Design".into(),
            handle: "design".into(),
            description: String::new(),
            channels: Vec::new(),
            users: Vec::new(),
        }))
        .await;
        let event = next(&mut rx).await;
        if refused {
            assert!(
                matches!(&event, Event::Error(e) if e.starts_with("usergroups.create:")),
                "{event:?}"
            );
        } else {
            assert!(
                matches!(&event, Event::UsergroupCreated(g) if g.name == "Design" && g.handle == "design"),
                "{event:?}"
            );
        }
    }
}

/// The huddle theme picker lists Slack's own backgrounds, loaded on request.
#[tokio::test]
async fn loading_huddle_backgrounds_announces_slacks_catalogue() {
    let (store, events, mut rx) = fake_core_parts();
    let mut core = Core::new(
        FakeBackend::default(),
        Arc::clone(&store),
        TeamId::from("T1"),
        events,
        test_media_tx(),
    )
    .await;
    core.handle(Command::Workspace(WorkspaceCommand::LoadHuddleBackgrounds))
        .await;
    match next(&mut rx).await {
        Event::HuddleBackgrounds(backgrounds) => {
            let ids: Vec<&str> = backgrounds.iter().map(|b| b.id.as_str()).collect();
            assert_eq!(ids, ["GRADIENT_03"]);
        }
        other => panic!("expected HuddleBackgrounds, got {other:?}"),
    }
}

#[tokio::test]
async fn usergroup_disable_enable_and_users_commands_update_state_and_emit_events() {
    use crate::types::{Usergroup, UsergroupId};

    let fake = FakeBackend::default();
    let ug_id = UsergroupId::from("S0614TZR7");
    {
        let mut state = fake.state.lock().expect("lock fake state");
        state.usergroups.push(Usergroup {
            id: ug_id.clone(),
            name: "Engineering".to_owned(),
            handle: "eng".to_owned(),
            user_count: Some(1),
            ..Default::default()
        });
        state
            .usergroup_users
            .insert(ug_id.clone(), vec![UserId::from("U01")]);
    }
    let (store, events, mut rx) = fake_core_parts();
    let mut core = Core::new(
        fake.clone(),
        Arc::clone(&store),
        TeamId::from("T1"),
        events,
        test_media_tx(),
    )
    .await;

    // 1. LoadUsergroupUsers -> Event::UsergroupUsersLoaded
    core.handle(Command::Workspace(WorkspaceCommand::LoadUsergroupUsers(
        ug_id.clone(),
    )))
    .await;
    assert_eq!(
        next(&mut rx).await,
        Event::UsergroupUsersLoaded {
            usergroup: ug_id.clone(),
            users: vec![UserId::from("U01")],
        }
    );

    // 2. UpdateUsergroupUsers -> Event::UsergroupUsersLoaded + refreshed Event::Usergroups
    let updated_members = vec![UserId::from("U01"), UserId::from("U02")];
    core.handle(Command::Workspace(WorkspaceCommand::UpdateUsergroupUsers {
        usergroup: ug_id.clone(),
        users: updated_members.clone(),
    }))
    .await;
    assert_eq!(
        next(&mut rx).await,
        Event::UsergroupUsersLoaded {
            usergroup: ug_id.clone(),
            users: updated_members.clone(),
        }
    );
    match next(&mut rx).await {
        Event::Usergroups(groups) => {
            assert_eq!(groups.len(), 1);
            assert_eq!(groups[0].user_count, Some(2));
        }
        other => panic!("expected Event::Usergroups after member update, got {other:?}"),
    }

    // 3. DisableUsergroup -> refreshed Event::Usergroups without disabled group
    core.handle(Command::Workspace(WorkspaceCommand::DisableUsergroup(
        ug_id.clone(),
    )))
    .await;
    assert_eq!(next(&mut rx).await, Event::Usergroups(Vec::new()));

    // 4. EnableUsergroup -> refreshed Event::Usergroups with re-enabled group
    core.handle(Command::Workspace(WorkspaceCommand::EnableUsergroup(
        ug_id.clone(),
    )))
    .await;
    match next(&mut rx).await {
        Event::Usergroups(groups) => {
            assert_eq!(groups.len(), 1);
            assert_eq!(groups[0].id, ug_id);
        }
        other => panic!("expected Event::Usergroups after enable, got {other:?}"),
    }

    let state = fake.state.lock().expect("lock fake state");
    assert_eq!(state.usergroup_disable_calls, vec![ug_id.clone()]);
    assert_eq!(state.usergroup_enable_calls, vec![ug_id.clone()]);
    assert_eq!(
        state.usergroup_users_update_calls,
        vec![(ug_id, updated_members)]
    );
}

#[tokio::test]
async fn block_suggestions_error_still_emits_empty_event_to_clear_loading() {
    let fake = FakeBackend::default();
    fake.state.lock().unwrap().fail_block_suggestions = true;
    let (store, events, mut rx) = fake_core_parts();
    let mut core = Core::new(
        fake.clone(),
        Arc::clone(&store),
        TeamId::from("T1"),
        events,
        test_media_tx(),
    )
    .await;
    core.handle(Command::Collab(CollabCommand::BlockSuggestions {
        key: "modal-V1/b_ext/a_ext".to_owned(),
        bot: BotId::from("B1"),
        app_id: "A1".to_owned(),
        team: TeamId::from("T1"),
        action_id: "a_ext".to_owned(),
        block_id: "b_ext".to_owned(),
        value: "eng".to_owned(),
        container: api::ActionContainer {
            channel: ChannelId::from("C1"),
            message_ts: Ts::default(),
            attachment_id: None,
            is_ephemeral: false,
            view_id: Some("V1".to_owned()),
        },
    }))
    .await;
    assert_eq!(
        next(&mut rx).await,
        Event::BlockSuggestions {
            key: "modal-V1/b_ext/a_ext".to_owned(),
            options: Vec::new(),
        }
    );
}

#[tokio::test]
async fn lists_sharing_meta_delete_access_and_record_threads_flow_through_core() {
    let fake = FakeBackend::default();
    {
        let mut state = fake.state.lock().unwrap();
        state.list_data = api::SlackListData {
            file_id: "F0LIST".into(),
            title: "Launch Plan".into(),
            ..Default::default()
        };
        state.list_meta = Some(api::ListMeta {
            file_id: "F0LIST".into(),
            title: "Launch Plan".into(),
            permalink: Some("https://acme.slack.com/lists/T1/F0LIST".into()),
            editable: true,
            access: Some("owner".into()),
            org_or_workspace_access: Some("read".into()),
            editors: vec![UserId::from("U1")],
            shared_channels: vec![ChannelId::from("C1")],
            row_count: Some(5),
            row_count_limit: Some(5000),
            over_row_maximum: false,
            comment_channel_id: ChannelId::from("C0LIST"),
            ..Default::default()
        });
        state.list_record_threads = vec![
            Message {
                ts: Ts::from("1700.1"),
                user: Some(UserId::from("U1")),
                text: "List comment root".into(),
                ..Default::default()
            },
            Message {
                ts: Ts::from("1700.2"),
                thread_ts: Some(Ts::from("1700.1")),
                user: Some(UserId::from("U2")),
                text: "List comment reply".into(),
                ..Default::default()
            },
        ];
    }
    let (store, events, mut rx) = fake_core_parts();
    let mut core = Core::new(
        fake.clone(),
        Arc::clone(&store),
        TeamId::from("T1"),
        events,
        test_media_tx(),
    )
    .await;

    // 1. LoadList emits both ListLoaded and ListMetaLoaded.
    core.handle(Command::Collab(CollabCommand::LoadList {
        file_id: "F0LIST".into(),
    }))
    .await;
    match next(&mut rx).await {
        Event::ListLoaded { file_id, list } => {
            assert_eq!(file_id, "F0LIST");
            assert_eq!(list.unwrap().title, "Launch Plan");
        }
        other => panic!("expected Event::ListLoaded, got {other:?}"),
    }
    match next(&mut rx).await {
        Event::ListMetaLoaded { file_id, meta } => {
            assert_eq!(file_id, "F0LIST");
            assert_eq!(meta.access.as_deref(), Some("owner"));
            assert_eq!(meta.row_count, Some(5));
        }
        other => panic!("expected Event::ListMetaLoaded, got {other:?}"),
    }

    // 2. SetListAccess with mixed channel + user targets splits into two XOR API calls and posts permalink.
    core.handle(Command::Collab(CollabCommand::SetListAccess {
        list_id: "F0LIST".into(),
        access_level: api::ListAccessLevel::Write,
        channel_ids: vec![ChannelId::from("C1")],
        user_ids: vec![UserId::from("U2")],
        post_permalink: Some("https://acme.slack.com/lists/T1/F0LIST".into()),
    }))
    .await;
    match next(&mut rx).await {
        Event::ListAccessUpdated {
            list_id, result, ..
        } => {
            assert_eq!(list_id, "F0LIST");
            assert!(result.is_ok());
        }
        other => panic!("expected Event::ListAccessUpdated, got {other:?}"),
    }

    // 3. Silent SetListAccess does NOT post a permalink message to the channel.
    core.handle(Command::Collab(CollabCommand::SetListAccess {
        list_id: "F0LIST".into(),
        access_level: api::ListAccessLevel::Read,
        channel_ids: vec![ChannelId::from("C2")],
        user_ids: Vec::new(),
        post_permalink: None,
    }))
    .await;
    match next(&mut rx).await {
        Event::ListAccessUpdated { result, .. } => assert!(result.is_ok()),
        other => panic!("expected Event::ListAccessUpdated, got {other:?}"),
    }

    // 4. DeleteListAccess surfaces partial failure details from failed_to_update_user_ids.
    fake.state.lock().unwrap().list_access_delete_result = api::ListAccessDeleteResult {
        failed_to_update_channel_ids: Vec::new(),
        failed_to_update_user_ids: vec![UserId::from("U9")],
    };
    core.handle(Command::Collab(CollabCommand::DeleteListAccess {
        list_id: "F0LIST".into(),
        channel_ids: Vec::new(),
        user_ids: vec![UserId::from("U2"), UserId::from("U9")],
    }))
    .await;
    match next(&mut rx).await {
        Event::ListAccessUpdated {
            list_id,
            result: Err(err),
            ..
        } => {
            assert_eq!(list_id, "F0LIST");
            assert!(
                err.contains("1 user(s)"),
                "partial failure should be reported: {err}"
            );
        }
        other => panic!("expected Event::ListAccessUpdated with partial failure, got {other:?}"),
    }

    // 5. FetchListRecordComments returns list item thread messages.
    core.handle(Command::Collab(CollabCommand::FetchListRecordComments {
        list_id: "F0LIST".into(),
        record_id: "Rec1".into(),
    }))
    .await;
    match next(&mut rx).await {
        Event::ListRecordComments {
            list_id,
            record_id,
            messages,
        } => {
            assert_eq!(list_id, "F0LIST");
            assert_eq!(record_id, "Rec1");
            assert_eq!(messages.len(), 2);
            assert_eq!(messages[0].text, "List comment root");
        }
        other => panic!("expected Event::ListRecordComments, got {other:?}"),
    }

    let state = fake.state.lock().unwrap();
    // 2 calls from mixed share (channel XOR user) + 1 call from silent share = 3 calls.
    assert_eq!(state.list_access_set_calls.len(), 3);
    assert_eq!(
        state.list_access_set_calls[0].2,
        vec![ChannelId::from("C1")]
    );
    assert!(state.list_access_set_calls[0].3.is_empty());
    assert!(state.list_access_set_calls[1].2.is_empty());
    assert_eq!(state.list_access_set_calls[1].3, vec![UserId::from("U2")]);
    assert_eq!(
        state.posted_messages,
        vec![(
            ChannelId::from("C1"),
            "https://acme.slack.com/lists/T1/F0LIST".to_owned()
        )],
        "only the non-silent channel share should post the permalink"
    );
    assert_eq!(state.list_access_delete_calls.len(), 1);
}

#[tokio::test]
async fn hydrate_resolves_slack_connect_external_teams_from_boot_channels() {
    let fake = FakeBackend::default();
    let partner_team = Team {
        id: TeamId::from("T0PARTNER"),
        name: "Partner Co".into(),
        domain: "partner".into(),
        is_verified: true,
        ..Default::default()
    };
    fake.set_team(partner_team.clone());
    fake.state.lock().unwrap().user_boot_override = Some(UserBoot {
        channels: vec![Conversation {
            id: ChannelId::from("C0EXT"),
            name: Some("ext-partner".into()),
            is_channel: true,
            is_ext_shared: true,
            conversation_host_id: Some(TeamId::from("T0PARTNER")),
            connected_team_ids: vec![TeamId::from("T0PARTNER"), TeamId::from("T1")],
            ..Default::default()
        }],
        team: Some(Team {
            id: TeamId::from("T1"),
            name: "Acme".into(),
            domain: "acme".into(),
            ..Default::default()
        }),
        ..Default::default()
    });

    let (store, events, mut rx) = fake_core_parts();
    let core = Core::new(
        fake.clone(),
        Arc::clone(&store),
        TeamId::from("T1"),
        events,
        test_media_tx(),
    )
    .await;
    core.hydrate().await;

    // Wait briefly for the spawned external-team resolution task to complete.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        let persisted = store
            .lock()
            .unwrap()
            .teams(&TeamId::from("T1"))
            .unwrap_or_default()
            .into_iter()
            .any(|t| t.id == TeamId::from("T0PARTNER"));
        if fake.team_info_calls().contains(&TeamId::from("T0PARTNER")) && persisted {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for hydrate to resolve Slack Connect external team T0PARTNER"
        );
        let _ = tokio::time::timeout(Duration::from_millis(50), rx.recv()).await;
    }

    let saved = store
        .lock()
        .unwrap()
        .teams(&TeamId::from("T1"))
        .unwrap()
        .into_iter()
        .find(|t| t.id == TeamId::from("T0PARTNER"))
        .expect("external team persisted in store");
    assert_eq!(saved.name, "Partner Co");
    assert!(saved.is_verified);
}

#[tokio::test]
async fn workspace_backfill_commands_report_progress_and_honor_pause_resume() {
    use crate::{BackfillStatus, WorkspaceCommand};

    let fake = FakeBackend::default();
    let ws = TeamId::from("T1");
    let c1 = ChannelId::from("C_BF_1");
    let c2 = ChannelId::from("C_BF_2");

    let (store, events, mut rx) = fake_core_parts();
    {
        let mut s = store.lock().unwrap();
        s.upsert_conversations(
            &ws,
            &[
                Conversation {
                    id: c1.clone(),
                    name: Some("general".into()),
                    is_channel: true,
                    is_member: true,
                    ..Conversation::default()
                },
                Conversation {
                    id: c2.clone(),
                    name: Some("ops".into()),
                    is_channel: true,
                    is_member: true,
                    ..Conversation::default()
                },
            ],
        )
        .unwrap();
    }
    {
        let mut st = fake.state.lock().unwrap();
        st.history = vec![Message {
            ts: Ts::from("1700000100.000100"),
            text: "root in general".into(),
            reply_count: Some(1),
            ..Message::default()
        }];
        st.thread = vec![
            Message {
                ts: Ts::from("1700000100.000100"),
                text: "root in general".into(),
                reply_count: Some(1),
                ..Message::default()
            },
            Message {
                ts: Ts::from("1700000101.000100"),
                thread_ts: Some(Ts::from("1700000100.000100")),
                text: "reply in general".into(),
                ..Message::default()
            },
        ];
    }

    let mut core = Core::new(
        fake,
        Arc::clone(&store),
        ws.clone(),
        events,
        test_media_tx(),
    )
    .await;

    // 1. QueryBackfillProgress before running returns Idle inventory for both channels.
    core.handle(Command::Workspace(WorkspaceCommand::QueryBackfillProgress))
        .await;
    let Event::BackfillProgress(initial) = next(&mut rx).await else {
        panic!("expected BackfillProgress on query");
    };
    assert_eq!(initial.total_channels, 2);
    assert_eq!(initial.completed_channels, 0);
    assert_eq!(initial.status, BackfillStatus::Idle);

    // 2. Pause -> Resume toggles paused flag via Event::BackfillProgress.
    core.handle(Command::Workspace(WorkspaceCommand::PauseBackfill))
        .await;
    let Event::BackfillProgress(paused) = next(&mut rx).await else {
        panic!("expected BackfillProgress on pause");
    };
    assert!(paused.paused);

    core.handle(Command::Workspace(WorkspaceCommand::ResumeBackfill))
        .await;
    let Event::BackfillProgress(resumed) = next(&mut rx).await else {
        panic!("expected BackfillProgress on resume");
    };
    assert!(!resumed.paused);

    // 3. BackfillWorkspace with include_threads=true walks both channels + thread reply.
    core.handle(Command::Workspace(WorkspaceCommand::BackfillWorkspace {
        include_threads: true,
    }))
    .await;

    let mut saw_complete = false;
    for _ in 0..32 {
        match tokio::time::timeout(Duration::from_secs(5), rx.recv()).await {
            Ok(Ok(Event::BackfillProgress(p))) if p.status == BackfillStatus::Complete => {
                assert_eq!(p.total_channels, 2);
                assert_eq!(p.completed_channels, 2);
                assert!(p.replies_stored >= 1);
                saw_complete = true;
                break;
            }
            Ok(Ok(_)) => {}
            other => panic!("unexpected event waiting for workspace backfill: {other:?}"),
        }
    }
    assert!(saw_complete, "workspace backfill should reach Complete");

    let replies = store
        .lock()
        .unwrap()
        .thread_replies(&ws, &c1, &Ts::from("1700000100.000100"))
        .unwrap();
    assert_eq!(replies.len(), 2);

    // 4. Pausing then issuing an explicit BackfillChannel clears stale paused state and completes.
    core.handle(Command::Workspace(WorkspaceCommand::PauseBackfill))
        .await;
    let Event::BackfillProgress(paused_again) = next(&mut rx).await else {
        panic!("expected BackfillProgress on second pause");
    };
    assert!(paused_again.paused);

    core.handle(Command::Workspace(WorkspaceCommand::BackfillChannel {
        channel: c2.clone(),
        include_threads: false,
    }))
    .await;
    let mut saw_ch_complete = false;
    for _ in 0..32 {
        match tokio::time::timeout(Duration::from_secs(5), rx.recv()).await {
            Ok(Ok(Event::BackfillProgress(p)))
                if !p.paused
                    && p.status == BackfillStatus::Complete
                    && p.channels.iter().any(|c| c.channel == c2 && c.complete) =>
            {
                saw_ch_complete = true;
                break;
            }
            Ok(Ok(_)) => {}
            other => panic!("unexpected event waiting for single-channel backfill: {other:?}"),
        }
    }
    assert!(
        saw_ch_complete,
        "BackfillChannel after PauseBackfill must clear stale pause and complete"
    );
}

#[tokio::test(start_paused = true)]
async fn launch_backfill_waits_for_hydration_and_keeps_the_stored_pause() {
    use crate::backfill::BACKFILL_PAUSED_KEY;
    use crate::{BackfillStatus, WorkspaceCommand};

    let fake = FakeBackend::with_history(1..=3);
    let ws = TeamId::from("T1");
    let (store, events, mut rx) = fake_core_parts();
    {
        let mut s = store.lock().unwrap();
        s.upsert_conversations(
            &ws,
            &[Conversation {
                id: c1(),
                name: Some("general".into()),
                is_channel: true,
                is_member: true,
                ..Conversation::default()
            }],
        )
        .unwrap();
        s.set_local(&ws, BACKFILL_PAUSED_KEY, "true").unwrap();
    }
    let mut core = Core::new(
        fake.clone(),
        Arc::clone(&store),
        ws.clone(),
        events,
        test_media_tx(),
    )
    .await;
    let paused_flag = |store: &SharedStore| {
        store
            .lock()
            .unwrap()
            .local(&ws, BACKFILL_PAUSED_KEY)
            .unwrap()
    };

    // 1. Nothing is fetched before hydration has listed the conversations.
    let (hydrated, hydration) = tokio::sync::oneshot::channel::<()>();
    core.spawn_workspace_backfill(true, async move {
        let _ = hydration.await;
    });
    tokio::time::sleep(Duration::from_secs(60)).await;
    assert!(fake.calls().is_empty());

    // 2. The pause stored by the last session holds the walk once it starts.
    hydrated.send(()).unwrap();
    tokio::time::sleep(Duration::from_secs(60)).await;
    while !matches!(next(&mut rx).await, Event::BackfillProgress(p) if p.status == BackfillStatus::Paused)
    {
    }
    assert!(fake.calls().is_empty());

    // 3. A channel backfill lifts the pause (stored for the next launch too), goes ahead of the
    // held workspace walk, and the workspace walk continues after it.
    core.handle(Command::Workspace(WorkspaceCommand::BackfillChannel {
        channel: c1(),
        include_threads: true,
    }))
    .await;
    assert_eq!(paused_flag(&store).as_deref(), Some("false"));
    while !matches!(next(&mut rx).await, Event::BackfillProgress(p) if p.status == BackfillStatus::Complete)
    {
    }
    assert_eq!(fake.calls().len(), 2);
    while !matches!(next(&mut rx).await, Event::BackfillProgress(p) if p.status == BackfillStatus::Running)
    {
    }
    while !matches!(next(&mut rx).await, Event::BackfillProgress(p) if p.status == BackfillStatus::Complete)
    {
    }
    assert_eq!(
        fake.calls().len(),
        3,
        "the continuation catches up with one page"
    );

    core.handle(Command::Workspace(WorkspaceCommand::PauseBackfill))
        .await;
    assert_eq!(paused_flag(&store).as_deref(), Some("true"));
}

#[tokio::test]
async fn workspace_backfill_filters_channels_isolates_close_and_aborts_cleanly_on_shutdown() {
    use crate::{BackfillStatus, WorkspaceCommand};

    let fake = FakeBackend::default();
    let ws = TeamId::from("T1");
    let c_member = ChannelId::from("C_MEM");
    let c_dir = ChannelId::from("C_DIR");
    let d_im = ChannelId::from("D_IM");
    let g_mpim = ChannelId::from("G_MPIM");

    let (store, events, mut rx) = fake_core_parts();
    {
        let mut s = store.lock().unwrap();
        s.upsert_conversations(
            &ws,
            &[
                Conversation {
                    id: c_member.clone(),
                    name: Some("general".into()),
                    is_channel: true,
                    is_member: true,
                    ..Conversation::default()
                },
                Conversation {
                    id: c_dir.clone(),
                    name: Some("unjoined".into()),
                    is_channel: true,
                    is_member: false,
                    ..Conversation::default()
                },
                Conversation {
                    id: d_im.clone(),
                    is_im: true,
                    ..Conversation::default()
                },
                Conversation {
                    id: g_mpim.clone(),
                    name: Some("mpdm-a--b".into()),
                    is_mpim: true,
                    ..Conversation::default()
                },
            ],
        )
        .unwrap();
        // Pre-seed 2 stored messages in C_MEM to verify QueryBackfillProgress sums workspace totals.
        s.upsert_messages(
            &ws,
            &c_member,
            &[
                Message {
                    ts: Ts::from("1.0"),
                    text: "seed 1".into(),
                    ..Message::default()
                },
                Message {
                    ts: Ts::from("2.0"),
                    text: "seed 2".into(),
                    ..Message::default()
                },
            ],
        )
        .unwrap();
    }
    fake.set_channel_history(
        c_member.clone(),
        (1..=6)
            .map(|i| Message {
                ts: Ts::from(format!("{i}.0")),
                text: format!("m{i}"),
                ..Message::default()
            })
            .collect(),
    );
    fake.set_channel_history(d_im.clone(), vec![]);
    fake.set_channel_history(g_mpim.clone(), vec![]);

    let mut core = Core::new(
        fake.clone(),
        Arc::clone(&store),
        ws.clone(),
        events,
        test_media_tx(),
    )
    .await;
    // Speed up inter-page delay for deterministic, fast command-loop testing.
    core.backfill.page_delay = Duration::from_millis(20);

    // 1. QueryBackfillProgress includes member channels + DMs + MPIMs, excludes unjoined channels,
    // and aggregates stored message counts at the workspace level.
    core.handle(Command::Workspace(WorkspaceCommand::QueryBackfillProgress))
        .await;
    let Event::BackfillProgress(inv) = next(&mut rx).await else {
        panic!("expected BackfillProgress on query");
    };
    let listed: Vec<ChannelId> = inv.channels.iter().map(|c| c.channel.clone()).collect();
    assert_eq!(inv.total_channels, 3);
    assert!(listed.contains(&c_member));
    assert!(listed.contains(&d_im));
    assert!(listed.contains(&g_mpim));
    assert!(!listed.contains(&c_dir));
    assert_eq!(inv.messages_stored, 2);

    // 2. Starting explicit BackfillChannel and then CloseConversation must NOT abort the explicit
    // archive backfill (explicit backfills live outside `self.backfills`).
    core.handle(Command::Workspace(WorkspaceCommand::BackfillChannel {
        channel: c_member.clone(),
        include_threads: false,
    }))
    .await;
    core.handle(Command::Channel(ChannelCommand::CloseConversation(
        c_member.clone(),
    )))
    .await;

    let mut saw_c_member_done = false;
    for _ in 0..32 {
        match tokio::time::timeout(Duration::from_secs(5), rx.recv()).await {
            Ok(Ok(Event::BackfillProgress(p)))
                if p.active_channel.is_none()
                    && p.channels
                        .iter()
                        .any(|c| c.channel == c_member && c.complete) =>
            {
                assert_eq!(
                    p.channels
                        .iter()
                        .find(|c| c.channel == c_member)
                        .unwrap()
                        .messages_stored,
                    6
                );
                saw_c_member_done = true;
                break;
            }
            Ok(Ok(_)) => {}
            other => panic!("unexpected event waiting for explicit BackfillChannel: {other:?}"),
        }
    }
    assert!(
        saw_c_member_done,
        "CloseConversation must not abort explicit BackfillChannel"
    );

    // 3. Duplicate BackfillWorkspace while paused resumes the existing run rather than starting a second one,
    // and Core::shutdown() while Running cleanly resets BackfillControl via BackfillRunGuard.
    fake.set_channel_history(
        c_member.clone(),
        (1..=40)
            .map(|i| Message {
                ts: Ts::from(format!("{i}.0")),
                text: format!("long {i}"),
                ..Message::default()
            })
            .collect(),
    );
    core.backfill.synced.lock().unwrap().clear();
    core.backfill.page_delay = Duration::from_secs(30);

    core.handle(Command::Workspace(WorkspaceCommand::BackfillWorkspace {
        include_threads: false,
    }))
    .await;
    // Wait until the workspace backfill starts running.
    for _ in 0..32 {
        match tokio::time::timeout(Duration::from_secs(5), rx.recv()).await {
            Ok(Ok(Event::BackfillProgress(p))) if p.status == BackfillStatus::Running => break,
            Ok(Ok(_)) => {}
            other => panic!("expected Running BackfillProgress: {other:?}"),
        }
    }
    core.handle(Command::Workspace(WorkspaceCommand::PauseBackfill))
        .await;
    for _ in 0..32 {
        match tokio::time::timeout(Duration::from_secs(5), rx.recv()).await {
            Ok(Ok(Event::BackfillProgress(p))) if p.status == BackfillStatus::Paused => break,
            Ok(Ok(_)) => {}
            other => panic!("expected Paused BackfillProgress: {other:?}"),
        }
    }
    // Sending BackfillWorkspace again while paused resumes the in-flight workspace backfill.
    core.handle(Command::Workspace(WorkspaceCommand::BackfillWorkspace {
        include_threads: false,
    }))
    .await;
    for _ in 0..32 {
        match tokio::time::timeout(Duration::from_secs(5), rx.recv()).await {
            Ok(Ok(Event::BackfillProgress(p))) if p.status == BackfillStatus::Running => break,
            Ok(Ok(_)) => {}
            other => panic!("expected resumed Running BackfillProgress: {other:?}"),
        }
    }

    // Shutting down while workspace backfill is mid-flight aborts it cleanly without sticking in Running.
    let control = core.backfill.control.clone();
    core.shutdown().await;
    // Yield so the aborted tokio task drops its BackfillRunGuard.
    for _ in 0..16 {
        tokio::task::yield_now().await;
        if control.snapshot().active_channel.is_none() {
            break;
        }
    }
    let snap = control.snapshot();
    assert_ne!(snap.status, BackfillStatus::Running);
    assert_ne!(snap.status, BackfillStatus::Paused);
    assert_eq!(snap.active_channel, None);
    assert!(
        snap.channels
            .iter()
            .all(|c| !matches!(c.status, BackfillStatus::Running | BackfillStatus::Paused))
    );
}

#[tokio::test]
async fn run_command_threads_app_id_and_emits_inline_response_or_failure() {
    let ws = TeamId::from("T1");
    let ch = ChannelId::from("C1");
    let (store, events, mut rx) = fake_core_parts();
    let fake = FakeBackend::default();
    fake.state.lock().expect("state").run_command_response = api::CommandResponse {
        response_type: Some("in_channel".to_owned()),
        text: Some("Deployment started".to_owned()),
    };

    let mut core = Core::new(
        fake.clone(),
        Arc::clone(&store),
        ws.clone(),
        events,
        test_media_tx(),
    )
    .await;

    core.handle(Command::Messaging(MessagingCommand::RunCommand {
        channel: ch.clone(),
        command: "/deploy".to_owned(),
        args: "prod".to_owned(),
        thread_ts: None,
        app_id: Some("A9DEPLOY".to_owned()),
    }))
    .await;

    let ev = next(&mut rx).await;
    match ev {
        Event::CommandResponse {
            channel,
            command,
            response_type,
            text,
            ..
        } => {
            assert_eq!(channel, ch);
            assert_eq!(command, "/deploy");
            assert_eq!(response_type.as_deref(), Some("in_channel"));
            assert_eq!(text, "Deployment started");
        }
        other => panic!("expected CommandResponse, got {other:?}"),
    }
    let calls = fake.state.lock().expect("state").run_command_calls.clone();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].3.as_deref(), Some("A9DEPLOY"));

    // Error path emits Event::CommandFailed with the underlying error.
    fake.state.lock().expect("state").run_command_error = Some("dispatch_failed".to_owned());
    core.handle(Command::Messaging(MessagingCommand::RunCommand {
        channel: ch.clone(),
        command: "/deploy".to_owned(),
        args: "staging".to_owned(),
        thread_ts: None,
        app_id: Some("A9DEPLOY".to_owned()),
    }))
    .await;
    let ev = next(&mut rx).await;
    match ev {
        Event::CommandFailed { command, error } => {
            assert_eq!(command, "/deploy");
            assert!(
                error.contains("dispatch_failed"),
                "unexpected error: {error}"
            );
        }
        other => panic!("expected CommandFailed, got {other:?}"),
    }
}

#[tokio::test]
async fn fetch_user_profile_surfaces_scim_and_admin_locked_fields() {
    let ws = TeamId::from("T1");
    let uid = UserId::from("U1");
    let (store, events, mut rx) = fake_core_parts();
    let fake = FakeBackend::default();
    {
        let mut st = fake.state.lock().expect("state");
        let profile = crate::types::Profile {
            pronouns: Some("they/them".to_owned()),
            fields: Some(serde_json::json!({
                "Xf1": { "value": "Platform" },
                "Xf2": { "value": "Stockholm" }
            })),
            ..Default::default()
        };
        st.user_profile_response = Some(profile);
        st.team_profile_field_defs_response = Some(vec![
            api::TeamProfileField {
                id: "Xf1".to_owned(),
                label: "Department".to_owned(),
                field_name: Some("department".to_owned()),
                is_hidden: false,
                is_locked: true,
                lock_reason: Some("Managed by SCIM / identity provider".to_owned()),
            },
            api::TeamProfileField {
                id: "Xf2".to_owned(),
                label: "Office".to_owned(),
                field_name: None,
                is_hidden: false,
                is_locked: false,
                lock_reason: None,
            },
        ]);
    }

    let mut core = Core::new(fake, Arc::clone(&store), ws, events, test_media_tx()).await;

    core.handle(Command::Workspace(WorkspaceCommand::FetchUserProfile(
        uid.clone(),
    )))
    .await;
    let ev = next(&mut rx).await;
    match ev {
        Event::UserProfileLoaded {
            user,
            pronouns,
            fields,
            locked_fields,
        } => {
            assert_eq!(user, uid);
            assert_eq!(pronouns.as_deref(), Some("they/them"));
            assert_eq!(fields.len(), 2);
            assert!(
                locked_fields.contains(&(
                    "Department".to_owned(),
                    "Managed by SCIM / identity provider".to_owned()
                )),
                "missing Department lock in {locked_fields:?}"
            );
            assert!(
                !locked_fields.iter().any(|(k, _)| k == "Office"),
                "unlocked Office field must not be reported locked"
            );
        }
        other => panic!("expected UserProfileLoaded, got {other:?}"),
    }
}

#[tokio::test]
async fn outbox_enqueues_on_transient_errors_and_rejects_permanent_slack_and_auth_errors() {
    use crate::store::{OutboxKind, OutboxStatus};

    let fake = FakeBackend::default();
    let (store, events, mut rx) = fake_core_parts();
    let ws = TeamId::from("T1");
    let mut core = Core::new(
        fake.clone(),
        Arc::clone(&store),
        ws.clone(),
        events,
        test_media_tx(),
    )
    .await;

    // 1. Transient 503 on SendMessage, ReplyThread, AddReaction, RemoveReaction -> enqueues all 4.
    {
        let mut st = fake.state.lock().unwrap();
        st.post_message_error = Some(FakeSendError::Status(503, "service unavailable"));
        st.add_reaction_error = Some(FakeSendError::RateLimited(1));
        st.remove_reaction_error = Some(FakeSendError::Status(502, "bad gateway"));
    }

    core.handle(Command::Messaging(MessagingCommand::SendMessage {
        channel: c1(),
        content: MessageContent::plain("transient msg"),
        thread_ts: None,
        broadcast: false,
    }))
    .await;
    core.handle(Command::Messaging(MessagingCommand::ReplyThread {
        channel: c1(),
        thread_ts: Ts::from("1700000001.000100"),
        content: MessageContent::plain("transient reply"),
        broadcast: true,
    }))
    .await;
    core.handle(Command::Messaging(MessagingCommand::AddReaction {
        channel: c1(),
        ts: Ts::from("1700000001.000100"),
        name: "rocket".into(),
    }))
    .await;
    core.handle(Command::Messaging(MessagingCommand::RemoveReaction {
        channel: c1(),
        ts: Ts::from("1700000001.000100"),
        name: "eyes".into(),
    }))
    .await;

    // Wait for all 4 OutboxUpdated events (avoiding any race between store insert and event emit).
    for _ in 0..4 {
        match next(&mut rx).await {
            Event::OutboxUpdated(_) => {}
            other => panic!("expected OutboxUpdated for transient error, got {other:?}"),
        }
    }

    let items = store.lock().unwrap().list_outbox(&ws).unwrap();
    assert_eq!(items.len(), 4);
    let kinds: HashSet<OutboxKind> = items.iter().map(|i| i.kind).collect();
    assert!(kinds.contains(&OutboxKind::Message));
    assert!(kinds.contains(&OutboxKind::Reply));
    assert!(kinds.contains(&OutboxKind::ReactionAdd));
    assert!(kinds.contains(&OutboxKind::ReactionRemove));
    assert!(items.iter().all(|i| i.status == OutboxStatus::Pending));
    assert!(items.iter().all(|i| i.last_error.is_some()));

    // 2. Permanent Slack errors (`channel_not_found`, `not_in_channel`, `invalid_auth`) on a fresh
    //    channel (no prior pending FIFO outbox item ahead of it) MUST NOT enqueue into outbox.
    for perm_err in [
        FakeSendError::Slack("channel_not_found"),
        FakeSendError::Slack("not_in_channel"),
        FakeSendError::AuthExpired("invalid_auth"),
    ] {
        let expect_auth = matches!(perm_err, FakeSendError::AuthExpired(_));
        fake.state.lock().unwrap().post_message_error = Some(perm_err);
        core.handle(Command::Messaging(MessagingCommand::SendMessage {
            channel: ChannelId::from("C2"),
            content: MessageContent::plain("should never queue"),
            thread_ts: None,
            broadcast: false,
        }))
        .await;
        let ev = next(&mut rx).await;
        if expect_auth {
            assert!(
                matches!(ev, Event::AuthExpired(ref code) if code == "invalid_auth"),
                "expected AuthExpired, got {ev:?}"
            );
        } else {
            assert!(
                matches!(ev, Event::Error(_)),
                "expected Event::Error for permanent Slack error, got {ev:?}"
            );
        }
    }
    assert_eq!(
        store.lock().unwrap().list_outbox(&ws).unwrap().len(),
        4,
        "permanent errors must not add rows to outbox"
    );

    // 3. Clear errors -> explicit FlushOutbox drains all 4 items idempotently.
    {
        let mut st = fake.state.lock().unwrap();
        st.post_message_error = None;
        st.add_reaction_error = Some(FakeSendError::Slack("already_reacted"));
        st.remove_reaction_error = Some(FakeSendError::Slack("no_reaction"));
    }
    core.handle(Command::Messaging(MessagingCommand::FlushOutbox))
        .await;
    wait_until("outbox drained after FlushOutbox", || {
        store.lock().unwrap().list_outbox(&ws).unwrap().is_empty()
    })
    .await;

    let st = fake.state.lock().unwrap();
    assert_eq!(st.posted_messages.len(), 2);
    assert_eq!(
        st.posted_thread_replies,
        vec![(
            c1(),
            Ts::from("1700000001.000100"),
            "transient reply".to_owned(),
            true
        )]
    );
}

#[tokio::test]
async fn outbox_concurrent_flush_is_idempotent_and_recovers_sending_rows_on_restart() {
    use crate::store::{NewOutboxItem, OutboxKind, OutboxStatus};

    let fake = FakeBackend::default();
    let gate = Arc::new(tokio::sync::Notify::new());
    fake.state.lock().unwrap().post_message_gate = Some(Arc::clone(&gate));

    let (store, events, mut rx) = fake_core_parts();
    let ws = TeamId::from("T1");

    // Pre-seed two FIFO messages AND one row stuck in `sending` from a simulated crash.
    {
        let mut s = store.lock().unwrap();
        let p1 = crate::outbox::OutboxPayload::Message {
            content: MessageContent::plain("first fifo"),
            client_msg_id: None,
        }
        .encode();
        let item1 = s
            .enqueue_outbox(
                &ws,
                &NewOutboxItem {
                    channel_id: &c1(),
                    thread_ts: None,
                    kind: OutboxKind::Message,
                    payload_json: &p1,
                    last_error: None,
                },
            )
            .unwrap();
        assert!(s.mark_outbox_sending(item1.id).unwrap());

        let p2 = crate::outbox::OutboxPayload::Message {
            content: MessageContent::plain("second fifo"),
            client_msg_id: None,
        }
        .encode();
        s.enqueue_outbox(
            &ws,
            &NewOutboxItem {
                channel_id: &c1(),
                thread_ts: None,
                kind: OutboxKind::Message,
                payload_json: &p2,
                last_error: None,
            },
        )
        .unwrap();
    }

    // Core::new resets stuck `sending` -> `pending` and emits initial OutboxUpdated.
    let mut core = Core::new(
        fake.clone(),
        Arc::clone(&store),
        ws.clone(),
        events,
        test_media_tx(),
    )
    .await;
    match next(&mut rx).await {
        Event::OutboxUpdated(items) => {
            assert_eq!(items.len(), 2);
            assert!(items.iter().all(|i| i.status == OutboxStatus::Pending));
        }
        other => panic!("expected restored OutboxUpdated, got {other:?}"),
    }

    // Fire two overlapping FlushOutbox commands while post_message is gated.
    core.handle(Command::Messaging(MessagingCommand::FlushOutbox))
        .await;
    core.handle(Command::Messaging(MessagingCommand::FlushOutbox))
        .await;

    // Wait until item 1 is claimed (`sending`), then release both sends.
    wait_until("first item claimed as sending", || {
        store
            .lock()
            .unwrap()
            .list_outbox(&ws)
            .unwrap()
            .first()
            .is_some_and(|i| i.status == OutboxStatus::Sending)
    })
    .await;
    gate.notify_one();
    wait_until("second item claimed as sending", || {
        store.lock().unwrap().list_outbox(&ws).unwrap().len() == 1
    })
    .await;
    gate.notify_one();

    wait_until("both FIFO items sent once each", || {
        store.lock().unwrap().list_outbox(&ws).unwrap().is_empty()
    })
    .await;

    // Give the second queued flush task a moment to acquire the lock and see empty pending list.
    tokio::time::sleep(Duration::from_millis(20)).await;
    let posted = fake.state.lock().unwrap().posted_messages.clone();
    assert_eq!(
        posted,
        vec![
            (c1(), "first fifo".to_owned()),
            (c1(), "second fifo".to_owned()),
        ],
        "concurrent flushes must preserve strict FIFO order and never double-send"
    );
}

#[tokio::test]
async fn outbox_retry_offline_resets_to_pending_and_discard_removes_row() {
    use crate::store::OutboxStatus;

    let fake = FakeBackend::default();
    fake.state.lock().unwrap().post_message_error = Some(FakeSendError::Status(503, "down"));
    let (store, events, mut rx) = fake_core_parts();
    let ws = TeamId::from("T1");
    let mut core = Core::new(
        fake.clone(),
        Arc::clone(&store),
        ws.clone(),
        events,
        test_media_tx(),
    )
    .await;

    core.handle(Command::Messaging(MessagingCommand::SendMessage {
        channel: c1(),
        content: MessageContent::plain("retry offline test"),
        thread_ts: None,
        broadcast: false,
    }))
    .await;
    wait_until("enqueued", || {
        store.lock().unwrap().list_outbox(&ws).unwrap().len() == 1
    })
    .await;
    let id = store.lock().unwrap().list_outbox(&ws).unwrap()[0].id;

    // A permanent rejection during an explicit flush parks the item as Failed.
    fake.state.lock().unwrap().post_message_error = Some(FakeSendError::Slack("not_in_channel"));
    core.handle(Command::Messaging(MessagingCommand::FlushOutbox))
        .await;
    wait_until("marked failed", || {
        store
            .lock()
            .unwrap()
            .get_outbox_item(id)
            .unwrap()
            .is_some_and(|i| i.status == OutboxStatus::Failed)
    })
    .await;

    // Go offline and click Retry -> resets to Pending without calling backend.
    core.on_rtm(RtmEvent::State(ConnectionState::Disconnected {
        reason: "offline".into(),
    }))
    .await;
    core.handle(Command::Messaging(MessagingCommand::RetryOutboxItem(id)))
        .await;
    let item = store.lock().unwrap().get_outbox_item(id).unwrap().unwrap();
    assert_eq!(item.status, OutboxStatus::Pending);
    assert!(fake.state.lock().unwrap().posted_messages.is_empty());

    // FlushOutbox while offline must no-op (keep item Pending, zero backend calls).
    core.handle(Command::Messaging(MessagingCommand::FlushOutbox))
        .await;
    tokio::time::sleep(Duration::from_millis(20)).await;
    let item_after_offline_flush = store.lock().unwrap().get_outbox_item(id).unwrap().unwrap();
    assert_eq!(item_after_offline_flush.status, OutboxStatus::Pending);
    assert!(fake.state.lock().unwrap().posted_messages.is_empty());

    // DiscardOutboxItem must ignore IDs belonging to a different workspace.
    let other_ws = TeamId::from("T_OTHER");
    let other_id = {
        let mut s = store.lock().unwrap();
        let payload = crate::outbox::OutboxPayload::Message {
            content: MessageContent::plain("other workspace"),
            client_msg_id: None,
        }
        .encode();
        s.enqueue_outbox(
            &other_ws,
            &crate::store::NewOutboxItem {
                channel_id: &c1(),
                thread_ts: None,
                kind: crate::store::OutboxKind::Message,
                payload_json: &payload,
                last_error: None,
            },
        )
        .unwrap()
        .id
    };
    core.handle(Command::Messaging(MessagingCommand::DiscardOutboxItem(
        other_id,
    )))
    .await;
    assert!(
        store
            .lock()
            .unwrap()
            .get_outbox_item(other_id)
            .unwrap()
            .is_some(),
        "discarding another workspace's outbox item must be ignored"
    );

    // Discard removes T1's own item and emits empty OutboxUpdated.
    while rx.try_recv().is_ok() {}
    core.handle(Command::Messaging(MessagingCommand::DiscardOutboxItem(id)))
        .await;
    assert_eq!(next(&mut rx).await, Event::OutboxUpdated(Vec::new()));
    assert!(store.lock().unwrap().list_outbox(&ws).unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn outbox_retry_reuses_the_client_msg_id_of_the_first_attempt() {
    let fake = FakeBackend::default();
    fake.state.lock().unwrap().post_message_error =
        Some(FakeSendError::Status(503, "service unavailable"));
    let (store, events, mut rx) = fake_core_parts();
    let mut core = Core::new(
        fake.clone(),
        Arc::clone(&store),
        TeamId::from("T1"),
        events,
        test_media_tx(),
    )
    .await;

    // The first attempt fails transiently (Slack may still have accepted it), so the message
    // waits in the outbox.
    core.handle(Command::Messaging(MessagingCommand::SendMessage {
        channel: c1(),
        content: MessageContent::plain("posted once"),
        thread_ts: None,
        broadcast: false,
    }))
    .await;
    match next(&mut rx).await {
        Event::OutboxUpdated(items) => assert_eq!(items.len(), 1),
        other => panic!("expected OutboxUpdated, got {other:?}"),
    }

    // Slack recovers; the parked message goes out on the scheduled re-flush, with no reconnect.
    fake.state.lock().unwrap().post_message_error = None;
    tokio::time::advance(Duration::from_secs(5)).await;
    loop {
        if let Event::OutboxUpdated(items) = next(&mut rx).await
            && items.is_empty()
        {
            break;
        }
    }

    let ids = fake
        .state
        .lock()
        .unwrap()
        .post_message_client_msg_ids
        .clone();
    assert_eq!(ids.len(), 2, "one failed attempt and one retry");
    assert!(
        ids[0].is_some(),
        "the first attempt carries a client_msg_id"
    );
    assert_eq!(
        ids[1], ids[0],
        "the retry must reuse the first attempt's client_msg_id"
    );
}

#[tokio::test]
async fn outbox_flush_stops_at_a_transient_failure_and_keeps_the_item_pending() {
    use crate::store::{NewOutboxItem, OutboxKind, OutboxStatus};

    let fake = FakeBackend::default();
    fake.state.lock().unwrap().post_message_error =
        Some(FakeSendError::Status(503, "service unavailable"));
    let (store, events, mut rx) = fake_core_parts();
    let ws = TeamId::from("T1");
    for text in ["first", "second"] {
        let payload = crate::outbox::OutboxPayload::Message {
            content: MessageContent::plain(text),
            client_msg_id: None,
        }
        .encode();
        store
            .lock()
            .unwrap()
            .enqueue_outbox(
                &ws,
                &NewOutboxItem {
                    channel_id: &c1(),
                    thread_ts: None,
                    kind: OutboxKind::Message,
                    payload_json: &payload,
                    last_error: None,
                },
            )
            .unwrap();
    }
    let mut core = Core::new(
        fake.clone(),
        Arc::clone(&store),
        ws.clone(),
        events,
        test_media_tx(),
    )
    .await;
    assert!(matches!(next(&mut rx).await, Event::OutboxUpdated(_)));

    core.handle(Command::Messaging(MessagingCommand::FlushOutbox))
        .await;
    // The first item is claimed, then the transient failure returns it to `pending`.
    for expected in [OutboxStatus::Sending, OutboxStatus::Pending] {
        match next(&mut rx).await {
            Event::OutboxUpdated(items) => assert_eq!(items[0].status, expected),
            other => panic!("expected OutboxUpdated, got {other:?}"),
        }
    }
    // A flush pass holds this lock until it ends: once acquired, the pass is over.
    drop(core.outbox_flush_lock.lock().await);

    let items = store.lock().unwrap().list_outbox(&ws).unwrap();
    assert_eq!(items.len(), 2);
    assert!(items.iter().all(|i| i.status == OutboxStatus::Pending));
    assert_eq!(items[0].attempts, 1);
    assert_eq!(
        items[1].attempts, 0,
        "a later item must not overtake the one that failed"
    );
    assert_eq!(
        fake.state.lock().unwrap().post_message_client_msg_ids.len(),
        1
    );
}

#[tokio::test(start_paused = true)]
async fn outbox_reflusses_a_transient_failure_with_backoff_while_connected() {
    use crate::store::{NewOutboxItem, OutboxKind, OutboxStatus};

    let fake = FakeBackend::default();
    fake.state.lock().unwrap().post_message_error =
        Some(FakeSendError::Status(503, "service unavailable"));
    let (store, events, mut rx) = fake_core_parts();
    let ws = TeamId::from("T1");
    let payload = crate::outbox::OutboxPayload::Message {
        content: MessageContent::plain("retry me"),
        client_msg_id: None,
    }
    .encode();
    store
        .lock()
        .unwrap()
        .enqueue_outbox(
            &ws,
            &NewOutboxItem {
                channel_id: &c1(),
                thread_ts: None,
                kind: OutboxKind::Message,
                payload_json: &payload,
                last_error: None,
            },
        )
        .unwrap();
    let mut core = Core::new(
        fake.clone(),
        Arc::clone(&store),
        ws.clone(),
        events,
        test_media_tx(),
    )
    .await;
    assert!(matches!(next(&mut rx).await, Event::OutboxUpdated(_)));

    core.handle(Command::Messaging(MessagingCommand::FlushOutbox))
        .await;
    for expected in [OutboxStatus::Sending, OutboxStatus::Pending] {
        match next(&mut rx).await {
            Event::OutboxUpdated(items) => assert_eq!(items[0].status, expected),
            other => panic!("expected OutboxUpdated, got {other:?}"),
        }
    }
    // A flush pass holds this lock until it ends: once acquired, the pass is over.
    drop(core.outbox_flush_lock.lock().await);

    // Slack recovers while the socket stays up and nobody presses flush.
    fake.state.lock().unwrap().post_message_error = None;
    tokio::time::advance(Duration::from_secs(5)).await;
    // The re-flush claims the item, stores the sent message, then reports the empty outbox.
    loop {
        if let Event::OutboxUpdated(items) = next(&mut rx).await
            && items.is_empty()
        {
            break;
        }
    }
    drop(core.outbox_flush_lock.lock().await);

    let state = fake.state.lock().unwrap();
    assert_eq!(
        state.posted_messages,
        vec![(c1(), "retry me".to_owned())],
        "the scheduled re-flush delivers the item exactly once"
    );
    let ids = &state.post_message_client_msg_ids;
    assert_eq!(ids.len(), 2, "one failed attempt, one scheduled retry");
    assert_eq!(
        ids[0], ids[1],
        "the retry reuses the first attempt's client_msg_id"
    );
    drop(state);
    assert!(store.lock().unwrap().list_outbox(&ws).unwrap().is_empty());
}

#[test]
fn outbox_reflush_backoff_doubles_from_5s_to_a_5min_cap() {
    use super::commands::next_outbox_retry_delay;

    let steps: Vec<Duration> = std::iter::successors(Some(Duration::from_secs(5)), |delay| {
        Some(next_outbox_retry_delay(*delay))
    })
    .take(8)
    .collect();
    assert_eq!(
        steps,
        [5, 10, 20, 40, 80, 160, 300, 300].map(Duration::from_secs)
    );
}

#[tokio::test]
async fn huddle_join_success_controls_leave_and_stale_generation_guard() {
    crate::huddle::install_default_crypto_provider();
    let fake = FakeBackend::default();
    fake.state.lock().unwrap().rooms_join_response = Some(api::RoomJoinResponse {
        call_id: "R0LIVE1".into(),
        chime: api::ChimeJoinData {
            attendee: api::ChimeAttendee {
                attendee_id: "att-1".into(),
                external_user_id: "T1-R0LIVE1-U1".into(),
                join_token: "tok".into(),
                ..Default::default()
            },
            meeting: api::ChimeMeeting {
                meeting_id: "M0LIVE1".into(),
                media_placement: api::ChimeMediaPlacement {
                    // Closed loopback port so the spawned Chime WS fails fast without network I/O.
                    signaling_url: "ws://127.0.0.1:1/control".into(),
                    turn_control_url: "http://127.0.0.1:1/turn".into(),
                    audio_host_url: "127.0.0.1:1".into(),
                    ..Default::default()
                },
                ..Default::default()
            },
        },
        huddle: crate::types::HuddleRoom {
            thread_root_ts: Some(Ts::from("   ")),
            huddle_link: None,
            ..Default::default()
        },
        canvas: Some(api::HuddleCanvasRef {
            root_thread_ts: Some(Ts::from("1700000111.000100")),
            thread_channel_id: Some(c1()),
            file_id: Some("F0HCANVAS".into()),
        }),
    });

    let (store, events, mut rx) = fake_core_parts();
    let mut core = Core::new(
        fake.clone(),
        Arc::clone(&store),
        TeamId::from("T1"),
        events,
        test_media_tx(),
    )
    .await;

    let trace_dir =
        std::env::temp_dir().join(format!("slackless-core-huddle-live-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&trace_dir);
    let temp_trace = trace_dir.join("huddle-last.jsonl");
    let real_trace_path = crate::huddle::default_trace_path();
    let real_trace_before = std::fs::metadata(&real_trace_path)
        .ok()
        .map(|m| (m.len(), m.modified().ok()));
    let test_audio = || crate::huddle::HuddleAudioConfig {
        trace_path: Some(temp_trace.clone()),
        ..Default::default()
    };

    // 1. Join huddle, receive Connecting snapshot, exercise live control + TestSpeaker + Leave.
    core.handle(Command::Huddle(HuddleCommand::Join {
        channel: c1(),
        audio: test_audio(),
    }))
    .await;

    let mut saw_connecting = false;
    for _ in 0..10 {
        if let Event::Huddle(HuddleEvent::SessionChanged(snap)) = next(&mut rx).await
            && snap.phase == crate::huddle::HuddlePhase::Connecting
        {
            assert_eq!(
                snap.thread_root_ts.as_ref().map(Ts::as_str),
                Some("1700000111.000100"),
                "blank huddle.thread_root_ts must fall back to canvas.root_thread_ts"
            );
            assert_eq!(snap.canvas_file_id.as_deref(), Some("F0HCANVAS"));
            assert!(
                snap.huddle_link
                    .as_deref()
                    .is_some_and(|u| u.contains("/huddle/T1/C1"))
            );
            saw_connecting = true;
            break;
        }
    }
    assert!(saw_connecting, "expected initial Connecting huddle state");

    // Forward controls while handle is active (or recently active) & exercise TestSpeaker.
    core.handle(crate::HuddleControlCommand::SetMuted(true).into())
        .await;
    core.handle(Command::Huddle(HuddleCommand::TestSpeaker {
        output_device: None,
    }))
    .await;

    // 2. Replace active handle with a second join, then leave while `rooms.join` is gated
    //    so the stale generation guard discards the late `rooms.join` result cleanly.
    let gate = Arc::new(tokio::sync::Notify::new());
    fake.state.lock().unwrap().rooms_join_gate = Some(Arc::clone(&gate));
    core.handle(Command::Huddle(HuddleCommand::Join {
        channel: c1(),
        audio: test_audio(),
    }))
    .await;
    // Duplicate concurrent join while joining == true must be ignored.
    core.handle(Command::Huddle(HuddleCommand::Join {
        channel: c1(),
        audio: test_audio(),
    }))
    .await;
    // Wait until Join #2 actually enters `rooms_join` and blocks on `gate`.
    for _ in 0..20 {
        if fake.state.lock().unwrap().rooms_join_calls.len() == 2 {
            break;
        }
        tokio::task::yield_now().await;
    }
    // Leave bumps generation while `rooms.join` is still blocked on `gate`.
    core.handle(Command::Huddle(HuddleCommand::Leave)).await;
    gate.notify_waiters();
    core.shutdown().await;
    assert_eq!(
        fake.state.lock().unwrap().rooms_join_calls.len(),
        2,
        "duplicate concurrent join while joining=true must be rejected"
    );

    let temp_jsonl =
        std::fs::read_to_string(&temp_trace).expect("huddle test must write trace to temp path");
    assert!(
        temp_jsonl.contains("\"kind\":\"session_start\""),
        "temp trace missing session_start: {temp_jsonl}"
    );
    let real_trace_after = std::fs::metadata(&real_trace_path)
        .ok()
        .map(|m| (m.len(), m.modified().ok()));
    assert_eq!(
        real_trace_after, real_trace_before,
        "test huddle session must never touch real trace path {real_trace_path:?}"
    );
    let _ = std::fs::remove_dir_all(&trace_dir);
}

#[tokio::test]
async fn offline_outbox_and_legacy_queue_edge_cases_reach_full_coverage() {
    use crate::store::{NewOutboxItem, OutboxKind, OutboxStatus};

    let fake = FakeBackend::default();
    fake.state.lock().unwrap().mark_read_ok = true;
    let (store, events, mut rx) = fake_core_parts();
    let ws = TeamId::from("T1");
    let mut core = Core::new(
        fake.clone(),
        Arc::clone(&store),
        ws.clone(),
        events,
        test_media_tx(),
    )
    .await;

    // 2. While offline, SendMessage(thread_ts), ReplyThread, RemoveReaction go to outbox;
    //    MarkRead under Stealth Mode is silently dropped.
    core.is_offline = true;
    core.handle(Command::Workspace(WorkspaceCommand::SetStealthMode(true)))
        .await;
    core.handle(Command::Messaging(MessagingCommand::MarkRead {
        channel: c1(),
        ts: Ts::from("1700000010.000100"),
    }))
    .await;
    assert!(core.offline_queue.is_empty());

    core.handle(Command::Messaging(MessagingCommand::SendMessage {
        channel: c1(),
        content: MessageContent::plain("threaded send"),
        thread_ts: Some(Ts::from("1700000001.000100")),
        broadcast: true,
    }))
    .await;
    assert!(matches!(next(&mut rx).await, Event::OutboxUpdated(v) if v.len() == 1));
    core.handle(Command::Messaging(MessagingCommand::ReplyThread {
        channel: c1(),
        thread_ts: Ts::from("1700000001.000100"),
        content: MessageContent::plain("explicit reply"),
        broadcast: false,
    }))
    .await;
    assert!(matches!(next(&mut rx).await, Event::OutboxUpdated(v) if v.len() == 2));
    core.handle(Command::Messaging(MessagingCommand::RemoveReaction {
        channel: c1(),
        ts: Ts::from("1700000001.000100"),
        name: "eyes".into(),
    }))
    .await;
    assert!(matches!(next(&mut rx).await, Event::OutboxUpdated(v) if v.len() == 3));

    // Also insert a corrupt outbox item to exercise `corrupt_outbox_payload` failure handling.
    let corrupt = store
        .lock()
        .unwrap()
        .enqueue_outbox(
            &ws,
            &NewOutboxItem {
                channel_id: &c1(),
                thread_ts: None,
                kind: OutboxKind::Message,
                payload_json: "{not valid json",
                last_error: None,
            },
        )
        .unwrap();

    // Flush while offline is a no-op; retrying a nonexistent outbox id is a no-op.
    core.handle(Command::Messaging(MessagingCommand::FlushOutbox))
        .await;
    core.handle(Command::Messaging(MessagingCommand::RetryOutboxItem(
        999_999,
    )))
    .await;

    // Come online and flush all 4 items: first 3 succeed, corrupt one becomes Failed.
    core.is_offline = false;
    core.handle(Command::Messaging(MessagingCommand::FlushOutbox))
        .await;
    // Wait until the flush task finishes leaving only the corrupt Failed item.
    for _ in 0..20 {
        match next(&mut rx).await {
            Event::OutboxUpdated(items)
                if items.len() == 1 && items[0].status == OutboxStatus::Failed =>
            {
                break;
            }
            _ => {}
        }
    }
    drop(core.outbox_flush_lock.lock().await);
    let remaining = store.lock().unwrap().list_outbox(&ws).unwrap();
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].id, corrupt.id);
    assert_eq!(remaining[0].status, OutboxStatus::Failed);
    assert!(
        remaining[0]
            .last_error
            .as_deref()
            .is_some_and(|e| e.contains("corrupt_outbox_payload"))
    );
    store
        .lock()
        .unwrap()
        .delete_outbox_item(corrupt.id)
        .unwrap();
    while rx.try_recv().is_ok() {}

    // 3. ReactionAdd & ReactionRemove non-idempotent errors + AuthExpired stopping flush.
    fake.state.lock().unwrap().add_reaction_error = Some(FakeSendError::Slack("invalid_name"));
    fake.state.lock().unwrap().remove_reaction_error = Some(FakeSendError::Slack("cant_remove"));
    let add_payload = crate::outbox::OutboxPayload::ReactionAdd {
        ts: Ts::from("1.0"),
        name: "bad".into(),
    }
    .encode();
    let rem_payload = crate::outbox::OutboxPayload::ReactionRemove {
        ts: Ts::from("1.0"),
        name: "bad".into(),
    }
    .encode();
    let auth_payload = crate::outbox::OutboxPayload::Message {
        content: MessageContent::plain("auth fail"),
        client_msg_id: None,
    }
    .encode();
    {
        let mut s = store.lock().unwrap();
        for (kind, payload) in [
            (OutboxKind::ReactionAdd, add_payload),
            (OutboxKind::ReactionRemove, rem_payload),
            (OutboxKind::Message, auth_payload),
        ] {
            s.enqueue_outbox(
                &ws,
                &NewOutboxItem {
                    channel_id: &c1(),
                    thread_ts: None,
                    kind,
                    payload_json: &payload,
                    last_error: None,
                },
            )
            .unwrap();
        }
    }
    fake.state.lock().unwrap().post_message_error =
        Some(FakeSendError::AuthExpired("token_revoked"));
    core.handle(Command::Messaging(MessagingCommand::FlushOutbox))
        .await;
    let mut saw_auth_expired = false;
    for _ in 0..20 {
        match next(&mut rx).await {
            Event::AuthExpired(c) if c == "token_revoked" => {
                saw_auth_expired = true;
                break;
            }
            _ => {}
        }
    }
    drop(core.outbox_flush_lock.lock().await);
    assert!(saw_auth_expired);
    let failed_items = store.lock().unwrap().list_outbox(&ws).unwrap();
    assert_eq!(failed_items.len(), 3);
    assert!(
        failed_items
            .iter()
            .all(|i| i.status == OutboxStatus::Failed)
    );

    // 4. A read marker queued the legacy way retries while offline and is discarded from there.
    let legacy_disc = serde_json::json!({ "MarkRead": { "channel": "C1", "ts": "2.0" } });
    let id_disc = store
        .lock()
        .unwrap()
        .enqueue_offline(&ws, &legacy_disc.to_string())
        .unwrap();
    core.is_offline = true;
    core.handle(Command::Messaging(MessagingCommand::RetryOfflineMutation(
        id_disc,
    )))
    .await;
    assert_eq!(core.offline_queue.len(), 1);
    core.handle(Command::Messaging(
        MessagingCommand::DiscardOfflineMutation(id_disc),
    ))
    .await;
    assert!(core.offline_queue.is_empty());
    core.shutdown().await;
}

#[tokio::test]
async fn legacy_offline_sends_move_into_the_outbox_at_startup() {
    use crate::store::{OutboxKind, OutboxStatus};

    let fake = FakeBackend::default();
    fake.state.lock().unwrap().mark_read_ok = true;
    let (store, events, mut rx) = fake_core_parts();
    let ws = TeamId::from("T1");
    let legacy =
        |kind: &str, body: serde_json::Value| serde_json::json!({ kind: body }).to_string();
    {
        let mut s = store.lock().unwrap();
        for payload in [
            legacy(
                "SendMessage",
                serde_json::json!({
                    "channel": "C1",
                    "content": MessageContent::plain("legacy msg"),
                    "thread_ts": null,
                    "broadcast": false
                }),
            ),
            legacy(
                "AddReaction",
                serde_json::json!({ "channel": "C1", "ts": "1.0", "name": "tada" }),
            ),
            legacy(
                "MarkRead",
                serde_json::json!({ "channel": "C1", "ts": "2.0" }),
            ),
            "{not-valid-json".to_owned(),
        ] {
            s.enqueue_offline(&ws, &payload).unwrap();
        }
    }
    let mut core = Core::new(
        fake.clone(),
        Arc::clone(&store),
        ws.clone(),
        events,
        test_media_tx(),
    )
    .await;

    // The read marker stays queued (the corrupt row is left alone); the send and the reaction
    // are pending outbox items in queue order.
    assert_eq!(next(&mut rx).await, Event::OfflineQueueChanged(1));
    let items = match next(&mut rx).await {
        Event::OutboxUpdated(items) => items,
        other => panic!("expected the migrated sends in the outbox, got {other:?}"),
    };
    let kinds: Vec<OutboxKind> = items.iter().map(|item| item.kind).collect();
    assert_eq!(kinds, [OutboxKind::Message, OutboxKind::ReactionAdd]);
    assert!(
        items
            .iter()
            .all(|item| item.status == OutboxStatus::Pending)
    );
    assert_eq!(core.offline_queue.len(), 1);
    let remaining = store.lock().unwrap().list_offline(&ws).unwrap();
    assert_eq!(
        remaining.len(),
        2,
        "the read marker and the corrupt row: {remaining:?}"
    );
    core.shutdown().await;
}

#[tokio::test]
async fn channels_tabs_dnd_presence_profile_usergroups_and_sign_out_commands() {
    let fake = FakeBackend::default();
    let u1 = UserId::from("U1");
    fake.state.lock().unwrap().user_profile_response = Some(crate::types::Profile {
        pronouns: Some("they/them".into()),
        fields: Some(serde_json::json!({
            "Xf1": { "label": "Title", "value": "Staff", "is_protected": true },
            "Xf2": { "value": "   " }
        })),
        ..Default::default()
    });
    fake.state.lock().unwrap().team_profile_field_defs_response =
        Some(vec![api::TeamProfileField {
            id: "Xf3".into(),
            label: "Department".into(),
            field_name: Some("dept".into()),
            is_hidden: false,
            is_locked: true,
            lock_reason: None,
        }]);

    let (store, events, mut rx) = fake_core_parts();
    let ws = TeamId::from("T1");
    store
        .lock()
        .unwrap()
        .upsert_conversation(
            &ws,
            &Conversation {
                id: c1(),
                name: Some("general".into()),
                is_channel: true,
                is_member: true,
                ..Default::default()
            },
        )
        .unwrap();

    let mut core = Core::new(
        fake.clone(),
        Arc::clone(&store),
        ws.clone(),
        events,
        test_media_tx(),
    )
    .await;
    *core.self_user_id.lock().unwrap() = Some(u1.clone());

    // Empty invite_to_channel is a clean no-op.
    core.handle(Command::Channel(ChannelCommand::InviteToChannel {
        channel: c1(),
        users: Vec::new(),
    }))
    .await;

    // Tabs (with conversation_info both succeeding and failing non-auth).
    core.handle(Command::Channel(ChannelCommand::AddConversationTab {
        channel: c1(),
        tab_type: "canvas".into(),
        label: Some("Notes".into()),
    }))
    .await;
    core.handle(Command::Channel(ChannelCommand::MoveConversationTab {
        channel: c1(),
        tab_id: "tab1".into(),
        after: None,
    }))
    .await;
    fake.state.lock().unwrap().fail_info = true;
    core.handle(Command::Channel(ChannelCommand::RemoveConversationTab {
        channel: c1(),
        tab_id: "tab1".into(),
    }))
    .await;

    // Global notif pref, presence active/away, user pref, photo, usergroups, profile, sign out.
    core.handle(Command::Workspace(
        WorkspaceCommand::SetGlobalNotificationPref {
            name: "highlight_words".into(),
            value: "deploy".into(),
            sync: true,
        },
    ))
    .await;
    core.handle(Command::Workspace(WorkspaceCommand::SetPresence {
        away: true,
    }))
    .await;
    core.handle(Command::Workspace(WorkspaceCommand::SetPresence {
        away: false,
    }))
    .await;
    core.handle(Command::Workspace(WorkspaceCommand::SetUserPref {
        name: "sidebar_theme".into(),
        value: "aubergine".into(),
    }))
    .await;
    core.handle(Command::Workspace(WorkspaceCommand::SetUserPhoto {
        filename: "avatar.png".into(),
        bytes: vec![1, 2, 3],
    }))
    .await;
    core.handle(Command::Workspace(WorkspaceCommand::CreateUsergroup {
        name: "Core".into(),
        handle: "core".into(),
        description: "Core team".into(),
        channels: Vec::new(),
        users: Vec::new(),
    }))
    .await;
    core.handle(Command::Workspace(WorkspaceCommand::UpdateUsergroup {
        usergroup: "S1".into(),
        name: "Core v2".into(),
        handle: "core".into(),
        description: "Updated".into(),
        channels: None,
    }))
    .await;
    core.handle(Command::Workspace(WorkspaceCommand::FetchUserProfile(
        u1.clone(),
    )))
    .await;
    core.handle(Command::Workspace(WorkspaceCommand::SignOut))
        .await;

    // BackfillWorkspace starting from a paused state clears paused cleanly.
    core.handle(Command::Workspace(WorkspaceCommand::PauseBackfill))
        .await;
    core.handle(Command::Workspace(WorkspaceCommand::BackfillWorkspace {
        include_threads: false,
    }))
    .await;

    let mut saw_profile = false;
    let mut saw_away = false;
    let mut saw_active = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline && !(saw_profile && saw_away && saw_active) {
        match tokio::time::timeout(Duration::from_millis(500), rx.recv()).await {
            Ok(Ok(Event::UserProfileLoaded {
                pronouns,
                fields,
                locked_fields,
                ..
            })) => {
                assert_eq!(pronouns.as_deref(), Some("they/them"));
                assert_eq!(fields, vec![("Title".to_owned(), "Staff".to_owned())]);
                assert!(locked_fields.iter().any(|(k, _)| k == "dept"));
                assert!(locked_fields.iter().any(|(k, _)| k == "Title"));
                saw_profile = true;
            }
            Ok(Ok(Event::Presence {
                presence: Presence::Away,
                ..
            })) => saw_away = true,
            Ok(Ok(Event::Presence {
                presence: Presence::Active,
                ..
            })) => saw_active = true,
            Ok(Ok(_)) => {}
            _ => break,
        }
    }
    assert!(saw_profile && saw_away && saw_active);
    core.shutdown().await;
}

/// A front-end query (search, catch-up, semantic hydration) that holds its read open must not
/// stall the core: `on_rtm` applies websocket events under the writer lock meanwhile.
#[tokio::test]
async fn front_end_read_in_flight_does_not_block_the_writer() {
    let dir =
        std::env::temp_dir().join(format!("slackless-core-read-store-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let ws = TeamId::from("T1");
    let mut writer = Store::open(dir.join("T1.sqlite")).unwrap();
    writer
        .upsert_team(
            &ws,
            &Team {
                id: ws.clone(),
                name: "Acme".into(),
                ..Default::default()
            },
        )
        .unwrap();
    let store: SharedStore = Arc::new(Mutex::new(writer));

    let (opened_tx, opened_rx) = std::sync::mpsc::channel();
    let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
    let query = {
        let store = Arc::clone(&store);
        let ws = ws.clone();
        std::thread::spawn(move || {
            let read = read_store(&store);
            opened_tx
                .send(read.team(&ws).unwrap().map(|team| team.name))
                .unwrap();
            // Circuit breaker: a writer stuck behind this read fails the test, not hangs it.
            let _ = done_rx.recv_timeout(Duration::from_secs(10));
        })
    };
    let seen = opened_rx.recv().unwrap();

    let event: SlackEvent = serde_json::from_str(
        r#"{"type":"message","channel":"C1","user":"U1","text":"hi","ts":"1700000000.000100"}"#,
    )
    .unwrap();
    let applied = tokio::time::timeout(
        Duration::from_secs(3),
        with_store_opt(&store, move |s| apply_event(s, &ws, event)),
    )
    .await;
    drop(done_tx);
    query.join().unwrap();

    assert_eq!(seen.as_deref(), Some("Acme"), "read the core's database");
    assert!(
        matches!(applied, Ok(Some(Some(Event::StoreChanged { .. })))),
        "apply_event waited for a front-end read to finish: {applied:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn manual_presence_change_and_channel_left_behave_without_extra_info_call() {
    let fake = FakeBackend::default();
    let (store, events, mut rx) = fake_core_parts();
    let ws = TeamId::from("T1");
    store
        .lock()
        .unwrap()
        .upsert_conversation(
            &ws,
            &Conversation {
                id: c1(),
                name: Some("private-room".into()),
                is_private: true,
                is_member: true,
                ..Default::default()
            },
        )
        .unwrap();
    let mut core = Core::new(
        fake.clone(),
        Arc::clone(&store),
        ws.clone(),
        events,
        test_media_tx(),
    )
    .await;
    *core.self_user_id.lock().unwrap() = Some(UserId::from("U_ME"));

    let away: SlackEvent =
        serde_json::from_str(r#"{"type":"manual_presence_change","presence":"away"}"#).unwrap();
    core.on_rtm(RtmEvent::Event(away)).await;
    assert_eq!(
        next(&mut rx).await,
        Event::Presence {
            users: vec![UserId::from("U_ME")],
            presence: crate::types::Presence::Away,
        }
    );

    let left: SlackEvent =
        serde_json::from_str(r#"{"type":"channel_left","channel":"C1"}"#).unwrap();
    core.on_rtm(RtmEvent::Event(left)).await;
    assert_eq!(next(&mut rx).await, Event::Conversations(vec![c1()]));
    let conv = store
        .lock()
        .unwrap()
        .conversation(&ws, &c1())
        .unwrap()
        .unwrap();
    assert!(!conv.is_member);
    assert!(
        fake.state.lock().unwrap().info_calls.is_empty(),
        "channel_left must not invoke conversations.info (fails on private channels)"
    );
    core.shutdown().await;
}

#[tokio::test]
async fn reconnect_prefetch_fetches_missed_messages_even_when_live_rtm_arrived_first() {
    let fake = FakeBackend::default();
    let missed = Message {
        ts: Ts::from("1700000002.000000"),
        text: "missed while offline".into(),
        ..Default::default()
    };
    let live = Message {
        ts: Ts::from("1700000003.000000"),
        text: "arrived live right after reconnect".into(),
        ..Default::default()
    };
    fake.state.lock().unwrap().history = vec![live.clone(), missed.clone()];
    let (store, events, mut rx) = fake_core_parts();
    let ws = TeamId::from("T1");
    // Simulate verified history up to ts=3.0 already stored before reconnect counts (latest=2.0) runs.
    store
        .lock()
        .unwrap()
        .upsert_history_page(&ws, &c1(), std::slice::from_ref(&live), 0)
        .unwrap();
    let mut core = Core::new(
        fake.clone(),
        Arc::clone(&store),
        ws.clone(),
        events,
        test_media_tx(),
    )
    .await;

    // Initial hydrate (force_recent = false) skips when local_newest >= latest_ts.
    prefetch_targets(
        core.ctx(),
        vec![(c1(), Some(Ts::from("1700000002.000000")))],
        false,
        core.conn_epoch.load(Ordering::SeqCst),
    )
    .await
    .unwrap();
    assert!(
        store
            .lock()
            .unwrap()
            .message(&ws, &c1(), &missed.ts)
            .unwrap()
            .is_none(),
        "initial hydrate should still skip when local_newest >= latest"
    );

    // Reconnect (force_recent = true) fetches recent history to close any offline gap.
    prefetch_targets(
        core.ctx(),
        vec![(c1(), Some(Ts::from("1700000002.000000")))],
        true,
        core.conn_epoch.load(Ordering::SeqCst),
    )
    .await
    .unwrap();
    assert_eq!(next(&mut rx).await, Event::StoreChanged { channel: c1() });
    let recovered = store
        .lock()
        .unwrap()
        .message(&ws, &c1(), &missed.ts)
        .unwrap()
        .expect("missed message recovered on reconnect");
    assert_eq!(recovered.message.text, "missed while offline");
    core.shutdown().await;
}

#[tokio::test]
async fn send_message_queues_behind_active_outbox_item_preserving_fifo() {
    let fake = FakeBackend::default();
    let (store, events, mut rx) = fake_core_parts();
    let ws = TeamId::from("T1");
    // Seed a pending message already in the durable outbox for C1.
    let first_payload = serde_json::to_string(&crate::outbox::OutboxPayload::Message {
        content: MessageContent::plain("first queued"),
        client_msg_id: Some("cid-1".into()),
    })
    .unwrap();
    store
        .lock()
        .unwrap()
        .enqueue_outbox(
            &ws,
            &crate::store::NewOutboxItem {
                channel_id: &c1(),
                thread_ts: None,
                kind: crate::store::OutboxKind::Message,
                payload_json: &first_payload,
                last_error: None,
            },
        )
        .unwrap();

    let mut core = Core::new(
        fake.clone(),
        Arc::clone(&store),
        ws.clone(),
        events,
        test_media_tx(),
    )
    .await;
    // Drain startup OutboxUpdated.
    assert!(matches!(next(&mut rx).await, Event::OutboxUpdated(_)));

    // Sending a second message online to the same channel must queue behind the pending one.
    core.handle(Command::Messaging(MessagingCommand::SendMessage {
        channel: c1(),
        content: MessageContent::plain("second online"),
        thread_ts: None,
        broadcast: false,
    }))
    .await;

    wait_until("both messages posted in FIFO order", || {
        fake.state.lock().unwrap().posted_messages.len() == 2
    })
    .await;
    let posted = fake.state.lock().unwrap().posted_messages.clone();
    assert_eq!(
        posted,
        vec![
            (c1(), "first queued".to_owned()),
            (c1(), "second online".to_owned()),
        ]
    );
    core.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn outbox_retry_does_not_deadlock_on_second_transient_failure() {
    let fake = FakeBackend::default();
    fake.state.lock().unwrap().post_message_error = Some(FakeSendError::Status(503, "upstream"));
    let (store, events, mut rx) = fake_core_parts();
    let ws = TeamId::from("T1");

    let mut core = Core::new(
        fake.clone(),
        Arc::clone(&store),
        ws.clone(),
        events,
        test_media_tx(),
    )
    .await;

    // Two back-to-back transient failures while online arm `OutboxRetry::ensure_scheduled` twice
    // inside the initial 5s backoff window. Before the timer_gen split, the second call bumped
    // `generation` without replacing the timer, causing the timer to self-abort without clearing
    // `pending` and deadlocking automatic retries forever. Use distinct channels and wait for the
    // first send to park so both deterministically take `park_transient_send` (not the same-channel
    // `has_queued` fast-path) and enqueue in deterministic FIFO order.
    let c2 = ChannelId::from("C2");
    core.handle(Command::Messaging(MessagingCommand::SendMessage {
        channel: c1(),
        content: MessageContent::plain("first transient"),
        thread_ts: None,
        broadcast: false,
    }))
    .await;
    wait_until("first send parked in outbox", || {
        store.lock().unwrap().list_outbox(&ws).unwrap().len() == 1
    })
    .await;
    core.handle(Command::Messaging(MessagingCommand::SendMessage {
        channel: c2.clone(),
        content: MessageContent::plain("second transient"),
        thread_ts: None,
        broadcast: false,
    }))
    .await;

    wait_until("both sends parked in outbox", || {
        store.lock().unwrap().list_outbox(&ws).unwrap().len() == 2
    })
    .await;
    // Drain initial OutboxUpdated events.
    while rx.try_recv().is_ok() {}

    // Backend recovers; advance mocked clock past the initial 5s retry delay.
    fake.state.lock().unwrap().post_message_error = None;
    tokio::time::advance(Duration::from_secs(6)).await;
    tokio::task::yield_now().await;

    wait_until("automatic retry flushes both parked messages", || {
        fake.state.lock().unwrap().posted_messages.len() == 2
    })
    .await;
    let posted = fake.state.lock().unwrap().posted_messages.clone();
    assert_eq!(
        posted,
        vec![
            (c1(), "first transient".to_owned()),
            (c2, "second transient".to_owned()),
        ]
    );
    assert!(store.lock().unwrap().list_outbox(&ws).unwrap().is_empty());
    core.shutdown().await;
}

#[tokio::test]
async fn parked_transient_send_preserves_fifo_when_later_message_sent_online() {
    let fake = FakeBackend::default();
    fake.state.lock().unwrap().post_message_error = Some(FakeSendError::Status(503, "blip"));
    let (store, events, _rx) = fake_core_parts();
    let ws = TeamId::from("T1");

    let mut core = Core::new(
        fake.clone(),
        Arc::clone(&store),
        ws.clone(),
        events,
        test_media_tx(),
    )
    .await;

    // 1. First message fails transiently and parks in outbox with `status='pending'` and
    //    `last_error = Some(...)`.
    core.handle(Command::Messaging(MessagingCommand::SendMessage {
        channel: c1(),
        content: MessageContent::plain("M1 parked"),
        thread_ts: None,
        broadcast: false,
    }))
    .await;
    wait_until("M1 parked with last_error", || {
        let items = store.lock().unwrap().list_outbox(&ws).unwrap();
        items.len() == 1 && items[0].last_error.is_some()
    })
    .await;

    // 2. Backend recovers and user sends M2 online to the same channel before the 5s retry timer.
    //    `has_active_outbox_for_target` must include parked pending rows so M2 queues behind M1.
    fake.state.lock().unwrap().post_message_error = None;
    core.handle(Command::Messaging(MessagingCommand::SendMessage {
        channel: c1(),
        content: MessageContent::plain("M2 online"),
        thread_ts: None,
        broadcast: false,
    }))
    .await;

    wait_until("both messages deliver strictly in FIFO order", || {
        fake.state.lock().unwrap().posted_messages.len() == 2
    })
    .await;
    let posted = fake.state.lock().unwrap().posted_messages.clone();
    assert_eq!(
        posted,
        vec![
            (c1(), "M1 parked".to_owned()),
            (c1(), "M2 online".to_owned()),
        ]
    );
    core.shutdown().await;
}

#[tokio::test]
async fn offline_mutation_auth_halt_discard_and_online_retry_reconcile_queue_count() {
    let fake = FakeBackend::default();
    // mark_read_ok defaults to false (returns AuthExpired).
    let (store, events, mut rx) = fake_core_parts();
    let ws = TeamId::from("T1");

    let mut core = Core::new(
        fake.clone(),
        Arc::clone(&store),
        ws.clone(),
        events,
        test_media_tx(),
    )
    .await;

    // 1. Go offline and queue two MarkRead mutations.
    core.on_rtm(RtmEvent::State(ConnectionState::Disconnected {
        reason: "net".into(),
    }))
    .await;
    let ts1 = Ts::from("1700000100.000100");
    let ts2 = Ts::from("1700000200.000200");
    core.handle(Command::Messaging(MessagingCommand::MarkRead {
        channel: c1(),
        ts: ts1.clone(),
    }))
    .await;
    core.handle(Command::Messaging(MessagingCommand::MarkRead {
        channel: ChannelId::from("C2"),
        ts: ts2.clone(),
    }))
    .await;
    let persisted = store.lock().unwrap().list_offline(&ws).unwrap();
    assert_eq!(persisted.len(), 2);
    let (id1, id2) = (persisted[0].0, persisted[1].0);
    while rx.try_recv().is_ok() {}

    // 2. Reconnect while mark_read fails with AuthExpired: batch stops after item 1 (never calling
    //    item 2) and reports OfflineQueueChanged(2).
    core.on_rtm(RtmEvent::State(ConnectionState::Connected {
        fast_reconnect: false,
    }))
    .await;
    wait_until("auth expired stops after first mark_read", || {
        fake.state.lock().unwrap().mark_calls.len() == 1
    })
    .await;
    let mut saw_auth = false;
    let mut saw_remaining_two = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while tokio::time::Instant::now() < deadline && !(saw_auth && saw_remaining_two) {
        if let Ok(Ok(ev)) = tokio::time::timeout(Duration::from_millis(50), rx.recv()).await {
            match ev {
                Event::AuthExpired(_) => saw_auth = true,
                Event::OfflineQueueChanged(2) => saw_remaining_two = true,
                _ => {}
            }
        }
    }
    assert!(saw_auth, "expected Event::AuthExpired on failing mark_read");
    assert!(
        saw_remaining_two,
        "expected Event::OfflineQueueChanged(2) while 2 SQLite rows remain"
    );
    assert_eq!(
        fake.state.lock().unwrap().mark_calls.len(),
        1,
        "AuthExpired on item 1 must halt batch before attempting item 2"
    );

    // 3. Discard item 1 while online: must emit OfflineQueueChanged(1), NOT 0.
    while rx.try_recv().is_ok() {}
    core.handle(Command::Messaging(
        MessagingCommand::DiscardOfflineMutation(id1),
    ))
    .await;
    assert_eq!(next(&mut rx).await, Event::OfflineQueueChanged(1));

    // 4. Retry item 2 online after backend recovers: must delete row AND emit OfflineQueueChanged(0).
    fake.state.lock().unwrap().mark_read_ok = true;
    core.handle(Command::Messaging(MessagingCommand::RetryOfflineMutation(
        id2,
    )))
    .await;
    let mut saw_zero = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while tokio::time::Instant::now() < deadline && !saw_zero {
        if let Ok(Ok(Event::OfflineQueueChanged(0))) =
            tokio::time::timeout(Duration::from_millis(50), rx.recv()).await
        {
            saw_zero = true;
        }
    }
    assert!(
        saw_zero,
        "successful online retry of last offline mutation must emit OfflineQueueChanged(0)"
    );
    assert!(store.lock().unwrap().list_offline(&ws).unwrap().is_empty());
    core.shutdown().await;
}

#[tokio::test]
async fn create_channel_with_purpose_merges_fields_and_update_profile_syncs_real_name() {
    let fake = FakeBackend::default();
    fake.state.lock().unwrap().profile_update_response = Some(crate::types::Profile {
        real_name: Some("Alice Updated".to_owned()),
        display_name: Some("alice".to_owned()),
        ..Default::default()
    });
    let (store, events, mut rx) = fake_core_parts();
    let ws = TeamId::from("T1");
    let me = UserId::from("U1");
    store
        .lock()
        .unwrap()
        .upsert_user(
            &ws,
            &User {
                id: me.clone(),
                name: "alice".to_owned(),
                real_name: Some("Alice Old".to_owned()),
                ..Default::default()
            },
        )
        .unwrap();

    let mut core = Core::new(
        fake.clone(),
        Arc::clone(&store),
        ws.clone(),
        events,
        test_media_tx(),
    )
    .await;
    *core.self_user_id.lock().unwrap() = Some(me.clone());

    // 1. CreateChannel with non-empty purpose: FakeBackend::set_purpose returns a partial
    //    Conversation (only id + purpose); stored row must retain name, is_private, and is_member.
    core.handle(Command::Channel(ChannelCommand::CreateChannel {
        name: "secret-ops".to_owned(),
        is_private: true,
        purpose: Some("Ops coordination".to_owned()),
    }))
    .await;
    let created_id = loop {
        if let Event::ConversationOpened(id) = next(&mut rx).await {
            break id;
        }
    };
    let stored = store
        .lock()
        .unwrap()
        .conversation(&ws, &created_id)
        .unwrap()
        .expect("created channel persisted");
    assert_eq!(stored.name.as_deref(), Some("secret-ops"));
    assert!(stored.is_private);
    assert!(stored.is_member);
    assert_eq!(
        stored.purpose.as_ref().map(|p| p.value.as_str()),
        Some("Ops coordination")
    );

    // 2. UpdateProfile changing real_name must sync top-level `user.real_name` in SQLite.
    core.handle(Command::Workspace(WorkspaceCommand::UpdateProfile {
        update: api::ProfileUpdate {
            real_name: Some("Alice Updated".to_owned()),
            ..Default::default()
        },
    }))
    .await;
    loop {
        if matches!(next(&mut rx).await, Event::UsersChanged(ids) if ids.contains(&me)) {
            break;
        }
    }
    let stored_user = store
        .lock()
        .unwrap()
        .user(&ws, &me)
        .unwrap()
        .expect("updated user persisted");
    assert_eq!(
        stored_user.profile.real_name.as_deref(),
        Some("Alice Updated")
    );
    assert_eq!(
        stored_user.real_name.as_deref(),
        Some("Alice Updated"),
        "top-level user.real_name must stay in sync with profile.real_name"
    );
    core.shutdown().await;
}

#[tokio::test]
async fn reconnect_flushes_both_persisted_sqlite_and_in_memory_offline_mutations() {
    let fake = FakeBackend::default();
    fake.state.lock().unwrap().mark_read_ok = true;
    let (store, events, _rx) = fake_core_parts();
    let ws = TeamId::from("T1");

    // Pre-seed a stranded persisted offline mutation in SQLite (e.g. from a prior failed flush).
    let older = super::QueuedMutation::MarkRead {
        channel: c1(),
        ts: Ts::from("1700000100.000100"),
    };
    store
        .lock()
        .unwrap()
        .enqueue_offline(&ws, &serde_json::to_string(&older).unwrap())
        .unwrap();

    let mut core = Core::new(
        fake.clone(),
        Arc::clone(&store),
        ws.clone(),
        events,
        test_media_tx(),
    )
    .await;

    // Go offline and queue a second mutation in-memory + SQLite.
    core.on_rtm(RtmEvent::State(ConnectionState::Disconnected {
        reason: "net".into(),
    }))
    .await;
    core.handle(Command::Messaging(MessagingCommand::MarkRead {
        channel: ChannelId::from("C2"),
        ts: Ts::from("1700000200.000100"),
    }))
    .await;

    // Reconnect: BOTH the pre-existing SQLite row AND the newly queued row must flush FIFO.
    core.on_rtm(RtmEvent::State(ConnectionState::Connected {
        fast_reconnect: false,
    }))
    .await;
    wait_until("both persisted and in-memory offline marks flushed", || {
        fake.state.lock().unwrap().mark_calls.len() == 2
            && store.lock().unwrap().list_offline(&ws).unwrap().is_empty()
    })
    .await;
    let calls = fake.state.lock().unwrap().mark_calls.clone();
    assert_eq!(calls[0], (c1(), Ts::from("1700000100.000100")));
    assert_eq!(
        calls[1],
        (ChannelId::from("C2"), Ts::from("1700000200.000100"))
    );
    core.shutdown().await;
}

#[tokio::test]
async fn hydrate_persists_membership_channels_missing_from_boot_and_skips_preview_for_unread_dm() {
    let fake = FakeBackend::default();
    let dm_id = ChannelId::from("D_UNREAD");
    let boot_omitted = ChannelId::from("C_ONLY_MEMBERSHIPS");
    {
        let mut st = fake.state.lock().unwrap();
        st.dms = vec![Conversation {
            id: dm_id.clone(),
            is_im: true,
            is_open: true,
            user: Some(UserId::from("U_PEER")),
            ..Default::default()
        }];
        st.memberships = vec![boot_omitted.clone()];
        st.counts = ClientCounts {
            ims: vec![api::ConversationCounts {
                id: dm_id.clone(),
                has_unreads: true,
                mention_count: 1,
                latest: Some(Ts::from("1700000500.000100")),
                ..Default::default()
            }],
            ..Default::default()
        };
        st.recent_by_channel.insert(
            dm_id.clone(),
            vec![
                Message {
                    ts: Ts::from("1700000400.000100"),
                    text: "older unread".into(),
                    ..Default::default()
                },
                Message {
                    ts: Ts::from("1700000500.000100"),
                    text: "latest unread".into(),
                    ..Default::default()
                },
            ],
        );
    }
    let (store, events, _rx) = fake_core_parts();
    let ws = TeamId::from("T1");
    let mut core = Core::new(
        fake.clone(),
        Arc::clone(&store),
        ws.clone(),
        events,
        test_media_tx(),
    )
    .await;

    core.spawn_hydrate().await;
    wait_until("unread DM prefetched and membership channel stored", || {
        let s = store.lock().unwrap();
        let has_ch = s
            .conversation(&ws, &boot_omitted)
            .unwrap()
            .is_some_and(|c| c.is_member);
        let dm_msgs = s.channel_history(&ws, &dm_id, None, 10).unwrap().len();
        has_ch && dm_msgs == 2
    })
    .await;
    assert!(
        !fake.state.lock().unwrap().latest_calls.contains(&dm_id),
        "unread DM queued for full recent_history prefetch must not also race with latest_message preview"
    );
    core.shutdown().await;
}

#[tokio::test]
async fn collab_error_resilience_and_profile_team_resolution() {
    let fake = FakeBackend::default();
    let ext_user = UserId::from("U_EXT_PROF");
    let ext_team = TeamId::from("T_EXT_PROF");
    {
        let mut st = fake.state.lock().unwrap();
        st.fail_gifs = true;
        st.fail_info = true;
        st.fail_files_favorites = true;
        st.user_profile_teams
            .insert(ext_user.clone(), ext_team.clone());
        st.teams.insert(
            ext_team.clone(),
            Team {
                id: ext_team.clone(),
                name: "Profile Org".into(),
                domain: "profile-org".into(),
                ..Default::default()
            },
        );
    }
    let (store, events, mut rx) = fake_core_parts();
    let ws = TeamId::from("T1");
    let mut core = Core::new(
        fake.clone(),
        Arc::clone(&store),
        ws.clone(),
        events,
        test_media_tx(),
    )
    .await;

    // 1. `search_gifs` error still emits empty `GifResults` before reporting error so UI stops loading.
    core.handle(Command::Collab(CollabCommand::SearchGifs {
        query: "cats".into(),
    }))
    .await;
    let mut saw_empty_gifs = false;
    let mut saw_error = false;
    for _ in 0..4 {
        match next(&mut rx).await {
            Event::GifResults { query, gifs } if query == "cats" && gifs.is_empty() => {
                saw_empty_gifs = true;
            }
            Event::Error(msg) if msg.contains("gif.search") => saw_error = true,
            _ => {}
        }
        if saw_empty_gifs && saw_error {
            break;
        }
    }
    assert!(saw_empty_gifs && saw_error);

    // 2. `create_channel_canvas` emits `ChannelCanvasCreated` even when follow-up `conversation_info` fails.
    core.handle(Command::Collab(CollabCommand::CreateChannelCanvas(c1())))
        .await;
    loop {
        if matches!(next(&mut rx).await, Event::ChannelCanvasCreated { channel, .. } if channel == c1())
        {
            break;
        }
    }

    // 3. `LoadFilesExtras` partial failure preserves successful sections (`Some`) with `None` for
    //    the failed endpoint AND still surfaces `Event::Error`.
    core.handle(Command::Collab(CollabCommand::LoadFilesExtras))
        .await;
    let ev1 = next(&mut rx).await;
    let ev2 = next(&mut rx).await;
    assert!(
        matches!(
            ev1,
            Event::FilesExtrasLoaded {
                favorites: None,
                collections: Some(_),
                deleted: Some(_),
            }
        ),
        "partial files extras failure must deliver successful sections with None for failed favorites, got {ev1:?}"
    );
    assert!(
        matches!(ev2, Event::Error(_)),
        "partial files extras failure must also report Error, got {ev2:?}"
    );

    // 4. `resolve_users` resolves external team from `profile.team` via `effective_team_id()`.
    core.handle(Command::Workspace(WorkspaceCommand::ResolveUsers(vec![
        ext_user.clone(),
    ])))
    .await;
    wait_until("profile.team resolved via team.info", || {
        fake.state
            .lock()
            .unwrap()
            .team_info_calls
            .contains(&ext_team)
    })
    .await;
    core.shutdown().await;
}

#[test]
fn merge_view_envelope_hoists_ids_types_and_null_fallbacks() {
    use super::rtm::merge_view_envelope;

    // Nested view missing id/type and with explicit null title/submit/app_id inherits envelope fields.
    let raw = serde_json::json!({
        "view_id": "V_ENV_1",
        "view_type": "modal",
        "title": { "type": "plain_text", "text": "Deploy" },
        "submit": { "type": "plain_text", "text": "Go" },
        "app_id": "A_DEPLOY",
        "view": {
            "title": null,
            "submit": null,
            "close": { "type": "plain_text", "text": "Keep me" },
            "app_id": null,
            "blocks": []
        }
    });
    let merged = merge_view_envelope(&raw);
    assert_eq!(merged["id"], "V_ENV_1");
    assert_eq!(merged["type"], "modal");
    assert_eq!(merged["title"]["text"], "Deploy");
    assert_eq!(merged["submit"]["text"], "Go");
    assert_eq!(merged["close"]["text"], "Keep me");
    assert_eq!(merged["app_id"], "A_DEPLOY");

    // Flat payload without nested `view` object still hoists view_id / view_type.
    let flat = serde_json::json!({
        "view_id": "V_FLAT",
        "view_type": "home"
    });
    let merged_flat = merge_view_envelope(&flat);
    assert_eq!(merged_flat["id"], "V_FLAT");
    assert_eq!(merged_flat["type"], "home");
}

#[tokio::test]
async fn transcribe_media_file_uses_sqlite_cache_and_watch_peer_presence_retries_after_error() {
    let fake = FakeBackend::default();
    let dm = ChannelId::from("D_PRES");
    let peer = UserId::from("U_PRES");
    fake.state.lock().unwrap().fail_presence = true;
    fake.state.lock().unwrap().presence.insert(
        peer.clone(),
        UserPresence {
            presence: Presence::Active,
            online: Some(true),
            auto_away: None,
            manual_away: None,
            connection_count: None,
            last_activity: None,
        },
    );

    let (store, events, mut rx) = fake_core_parts();
    let ws = TeamId::from("T1");
    let fid = crate::types::FileId::from("F_CACHED_CLIP");
    {
        let mut s = store.lock().unwrap();
        s.upsert_conversation(
            &ws,
            &Conversation {
                id: dm.clone(),
                is_im: true,
                is_open: true,
                user: Some(peer.clone()),
                ..Default::default()
            },
        )
        .unwrap();
        s.upsert_file_transcript_with_cues(
            &ws,
            &fid,
            "local",
            "Cached clip transcript",
            &[crate::types::TranscriptCue {
                start_secs: 0.0,
                end_secs: 1.5,
                text: "Cached clip transcript".into(),
            }],
        )
        .unwrap();
    }

    let mut core = Core::new(
        fake.clone(),
        Arc::clone(&store),
        ws.clone(),
        events,
        test_media_tx(),
    )
    .await;

    // 1. Cached transcript returns immediately from SQLite without touching the filesystem path.
    core.handle(Command::Collab(CollabCommand::TranscribeMediaFile {
        file_id: fid.clone(),
        local_path: std::path::PathBuf::from("/nonexistent/should/not/be/read.mp4"),
        provider: crate::huddle::TranscriptionProvider::ParakeetV3,
    }))
    .await;
    loop {
        if let Event::FileTranscriptReady {
            file_id,
            text,
            cues,
        } = next(&mut rx).await
        {
            assert_eq!(file_id, fid);
            assert_eq!(text, "Cached clip transcript");
            assert_eq!(cues.len(), 1);
            break;
        }
    }

    // 2. Transient `user_presence` failure must unmark `presence_peers` so a retry succeeds.
    core.watch_peer_presence(dm.clone());
    loop {
        if matches!(next(&mut rx).await, Event::Error(msg) if msg.contains("users.getPresence")) {
            break;
        }
    }
    assert_eq!(fake.state.lock().unwrap().presence_calls.len(), 1);

    fake.state.lock().unwrap().fail_presence = false;
    core.watch_peer_presence(dm.clone());
    loop {
        if let Event::Presence { users, presence } = next(&mut rx).await {
            assert_eq!(users, vec![peer.clone()]);
            assert_eq!(presence, Presence::Active);
            break;
        }
    }
    assert_eq!(fake.state.lock().unwrap().presence_calls.len(), 2);
    core.shutdown().await;
}

#[tokio::test]
async fn open_unknown_group_dm_persists_members_and_emits_conversations() {
    let mpim_id = ChannelId::from("C0MPIM_NEW");
    let fake = FakeBackend::default();
    fake.set_info(Conversation {
        id: mpim_id.clone(),
        name: Some("mpdm-me--alice--bob-1".into()),
        is_mpim: true,
        is_group: true,
        is_private: true,
        // Slack's `conversations.info` omits `members` on MPIMs.
        members: Vec::new(),
        ..Default::default()
    });
    fake.set_members(vec![
        UserId::from("U_ME"),
        UserId::from("U_ALICE"),
        UserId::from("U_BOB"),
    ]);
    let (store, events, mut rx) = fake_core_parts();
    let ws = TeamId::from("T1");
    let mut core = Core::new(
        fake,
        Arc::clone(&store),
        ws.clone(),
        events,
        test_media_tx(),
    )
    .await;

    core.handle(Command::Channel(ChannelCommand::OpenConversation(
        mpim_id.clone(),
    )))
    .await;

    let mut saw_info = false;
    let mut saw_conversations = false;
    while !(saw_info && saw_conversations) {
        match next(&mut rx).await {
            Event::ConversationInfo {
                channel, members, ..
            } if channel == mpim_id => {
                assert_eq!(members.len(), 3);
                saw_info = true;
            }
            Event::Conversations(ids) if ids == vec![mpim_id.clone()] => {
                saw_conversations = true;
            }
            Event::StoreChanged { .. } => {}
            other => panic!("unexpected event after opening unknown MPIM: {other:?}"),
        }
    }
    let stored = store
        .lock()
        .unwrap()
        .conversation(&ws, &mpim_id)
        .unwrap()
        .expect("opened MPIM must be stored");
    assert!(stored.is_mpim);
    assert_eq!(
        stored.members,
        vec![
            UserId::from("U_ME"),
            UserId::from("U_ALICE"),
            UserId::from("U_BOB"),
        ]
    );
    core.shutdown().await;
}

#[tokio::test]
async fn rtm_message_in_unknown_group_dm_auto_hydrates_info_and_members() {
    let mpim_id = ChannelId::from("C0MPIM_LIVE");
    let fake = FakeBackend::default();
    fake.set_info(Conversation {
        id: mpim_id.clone(),
        name: Some("mpdm-me--alice--bob-1".into()),
        is_mpim: true,
        is_group: true,
        is_private: true,
        members: Vec::new(),
        ..Default::default()
    });
    fake.set_members(vec![
        UserId::from("U_ME"),
        UserId::from("U_ALICE"),
        UserId::from("U_BOB"),
    ]);
    let (store, events, mut rx) = fake_core_parts();
    let ws = TeamId::from("T1");
    let mut core = Core::new(
        fake,
        Arc::clone(&store),
        ws.clone(),
        events,
        test_media_tx(),
    )
    .await;

    // Even without `channel_type`, an unknown `C…` group DM auto-hydrates on first live message.
    let ev: SlackEvent = serde_json::from_str(
        r#"{"type":"message","channel":"C0MPIM_LIVE","user":"U_ALICE","text":"hey everyone","ts":"1700000001.000100"}"#,
    )
    .unwrap();
    core.on_rtm(RtmEvent::Event(ev)).await;

    assert_eq!(
        next(&mut rx).await,
        Event::StoreChanged {
            channel: mpim_id.clone()
        }
    );
    assert!(matches!(
        next(&mut rx).await,
        Event::MessagePosted { channel, .. } if channel == mpim_id
    ));
    assert_eq!(
        next(&mut rx).await,
        Event::Conversations(vec![mpim_id.clone()])
    );

    let stored = store
        .lock()
        .unwrap()
        .conversation(&ws, &mpim_id)
        .unwrap()
        .expect("live group DM must land in store");
    assert!(stored.is_mpim);
    assert!(stored.is_open);
    assert_eq!(
        stored.members,
        vec![
            UserId::from("U_ME"),
            UserId::from("U_ALICE"),
            UserId::from("U_BOB"),
        ]
    );
    core.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn hydrate_fetches_missing_counts_mpims_and_empty_mpim_members() {
    let counts_only = ChannelId::from("C0COUNTS_MPIM");
    let dms_memberless = ChannelId::from("G0DMS_MPIM");
    let fake = FakeBackend::default();
    fake.set_counts(ClientCounts {
        mpims: vec![crate::api::ConversationCounts {
            id: counts_only.clone(),
            ..Default::default()
        }],
        ..Default::default()
    });
    fake.set_dms(vec![Conversation {
        id: dms_memberless.clone(),
        name: Some("mpdm-me--alice--bob-1".into()),
        is_mpim: true,
        is_open: true,
        members: Vec::new(),
        ..Default::default()
    }]);
    fake.set_info(Conversation {
        id: counts_only.clone(),
        name: Some("mpdm-me--carol--dave-1".into()),
        is_mpim: true,
        members: Vec::new(),
        ..Default::default()
    });
    fake.set_members(vec![UserId::from("U_ME"), UserId::from("U_ALICE")]);

    let (store, events, mut rx) = fake_core_parts();
    let ws = TeamId::from("T1");
    let mut core = Core::new(
        fake,
        Arc::clone(&store),
        ws.clone(),
        events,
        test_media_tx(),
    )
    .await;
    core.hydrate().await;

    let mut hydrated = HashSet::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while !(hydrated.contains(&counts_only) && hydrated.contains(&dms_memberless)) {
        let ev = tokio::time::timeout_at(deadline, next(&mut rx))
            .await
            .expect("timed out waiting for MPIM hydration");
        if let Event::Conversations(ids) = ev {
            for id in ids {
                let has_members = store
                    .lock()
                    .unwrap()
                    .conversation(&ws, &id)
                    .unwrap()
                    .is_some_and(|c| !c.members.is_empty());
                if has_members {
                    hydrated.insert(id);
                }
            }
        }
    }
    let stored_counts = store
        .lock()
        .unwrap()
        .conversation(&ws, &counts_only)
        .unwrap()
        .expect("counts-only MPIM must be hydrated");
    assert!(stored_counts.is_mpim);
    assert!(stored_counts.is_open);
    assert_eq!(
        stored_counts.members,
        vec![UserId::from("U_ME"), UserId::from("U_ALICE")]
    );
    let stored_dms = store
        .lock()
        .unwrap()
        .conversation(&ws, &dms_memberless)
        .unwrap()
        .expect("client.dms MPIM must stay stored");
    assert_eq!(
        stored_dms.members,
        vec![UserId::from("U_ME"), UserId::from("U_ALICE")]
    );
    core.shutdown().await;
}

#[tokio::test]
async fn everyday_gaps_core_bulk_invite_dialog_token_gate_and_channel_prefs() {
    let fake = FakeBackend::with_history(1..=1);
    let ch = ChannelId::from("C_ENG");
    let ug = crate::types::UsergroupId::from("S_TEAM");
    // Channel already contains U_ALICE; group has U_ALICE, U_BOB, U_CAROL.
    fake.set_members(vec![UserId::from("U_ALICE")]);
    fake.state.lock().unwrap().usergroup_users.insert(
        ug.clone(),
        vec![
            UserId::from("U_ALICE"),
            UserId::from("U_BOB"),
            UserId::from("U_CAROL"),
        ],
    );

    let (store, events, mut rx) = fake_core_parts();
    let ws = TeamId::from("T1");
    let mut core = Core::new(
        fake.clone(),
        Arc::clone(&store),
        ws,
        events,
        test_media_tx(),
    )
    .await;

    // 1. InviteUsergroupToChannel filters out existing members (U_ALICE) before inviting.
    core.handle(Command::Channel(ChannelCommand::InviteUsergroupToChannel {
        channel: ch.clone(),
        usergroup: ug.clone(),
    }))
    .await;
    let ev = tokio::time::timeout(Duration::from_secs(2), next(&mut rx))
        .await
        .expect("conversations event");
    assert!(matches!(ev, Event::Conversations(ref ids) if ids == std::slice::from_ref(&ch)));
    let invites = fake.state.lock().unwrap().invite_calls.clone();
    assert_eq!(
        invites,
        vec![(
            ch.clone(),
            vec![UserId::from("U_BOB"), UserId::from("U_CAROL")]
        )]
    );

    // 2. dialog_opened ignores missing/foreign client_token, and opens only when token matches.
    let foreign = slackless_types::SlackEvent::Unknown {
        r#type: "dialog_opened".into(),
        raw: serde_json::json!({
            "type": "dialog_opened",
            "dialog_id": "D_FOREIGN",
            "client_token": "web-someone-else",
            "dialog": { "title": "Foreign" }
        }),
    };
    core.on_rtm(RtmEvent::Event(foreign)).await;
    let missing_tok = slackless_types::SlackEvent::Unknown {
        r#type: "dialog_opened".into(),
        raw: serde_json::json!({
            "type": "dialog_opened",
            "dialog_id": "D_NOTOK",
            "dialog": { "title": "No Token" }
        }),
    };
    core.on_rtm(RtmEvent::Event(missing_tok)).await;

    let ours_token = core.mint_client_token();
    let ours = slackless_types::SlackEvent::Unknown {
        r#type: "dialog_opened".into(),
        raw: serde_json::json!({
            "type": "dialog_opened",
            "dialog_id": "D_OURS",
            "client_token": ours_token,
            "dialog": { "title": "Snooze Alert", "notify_on_cancel": true }
        }),
    };
    core.on_rtm(RtmEvent::Event(ours)).await;
    let opened = tokio::time::timeout(Duration::from_secs(2), next(&mut rx))
        .await
        .expect("dialog opened");
    assert!(matches!(
        opened,
        Event::LegacyDialogOpened { ref dialog_id, ref dialog }
            if dialog_id == "D_OURS" && dialog.title == "Snooze Alert" && dialog.notify_on_cancel
    ));

    // dialog_opened without inline `dialog` falls back to `dialog.get` and emits LegacyDialogOpened.
    let fetch_tok = core.mint_client_token();
    let without_inline = slackless_types::SlackEvent::Unknown {
        r#type: "dialog_opened".into(),
        raw: serde_json::json!({
            "type": "dialog_opened",
            "dialog_id": "D_FETCHED",
            "client_token": fetch_tok
        }),
    };
    core.on_rtm(RtmEvent::Event(without_inline)).await;
    let fetched = tokio::time::timeout(Duration::from_secs(2), next(&mut rx))
        .await
        .expect("fetched dialog opened");
    assert!(matches!(
        fetched,
        Event::LegacyDialogOpened { ref dialog_id, .. } if dialog_id == "D_FETCHED"
    ));

    // CreateUsergroup with initial users sets members and emits UsergroupUsersLoaded + Usergroups.
    core.handle(Command::Workspace(WorkspaceCommand::CreateUsergroup {
        name: "On-call".into(),
        handle: "oncall".into(),
        description: "Primary".into(),
        channels: vec![ch.clone()],
        users: vec![UserId::from("U_ONCALL")],
    }))
    .await;
    let mut saw_ug_users = false;
    let mut saw_ug_list = false;
    for _ in 0..4 {
        match tokio::time::timeout(Duration::from_secs(2), next(&mut rx))
            .await
            .expect("usergroup event")
        {
            Event::UsergroupUsersLoaded { users, .. }
                if users == vec![UserId::from("U_ONCALL")] =>
            {
                saw_ug_users = true;
            }
            Event::Usergroups(groups) if groups.iter().any(|g| g.handle == "oncall") => {
                saw_ug_list = true;
            }
            _ => {}
        }
        if saw_ug_users && saw_ug_list {
            break;
        }
    }
    assert!(
        saw_ug_users && saw_ug_list,
        "CreateUsergroup with users must emit UsergroupUsersLoaded and refreshed Usergroups"
    );

    // 3. FetchChannelPrefs emits Event::ChannelPrefs.
    core.handle(Command::Channel(ChannelCommand::FetchChannelPrefs {
        channel: ch.clone(),
    }))
    .await;
    let prefs_ev = tokio::time::timeout(Duration::from_secs(2), next(&mut rx))
        .await
        .expect("channel prefs event");
    assert!(matches!(prefs_ev, Event::ChannelPrefs { ref channel, .. } if *channel == ch));

    core.shutdown().await;
}

#[tokio::test]
async fn collab_files_lists_apps_dialogs_and_connect_commands_emit_expected_events() {
    use crate::api::{
        ActionContainer, AttachmentSuggestionPayload, MessageContent, SearchSort, UploadFile,
    };
    use crate::types::{BotId, FileId};

    let fake = FakeBackend::with_history(1..=1);
    let (store, events, mut rx) = fake_core_parts();
    let ws = TeamId::from("T1");
    let ch = c1();
    let ts = Ts::from("1700000001.000100");
    let bot = BotId::from("B1");
    let mut core = Core::new(
        fake.clone(),
        Arc::clone(&store),
        ws.clone(),
        events,
        test_media_tx(),
    )
    .await;

    // 1. Remote file search, file upload/delete/permission/favorites/collections/restore.
    core.handle(Command::Collab(CollabCommand::SearchRemoteFiles {
        query: "spec".into(),
        sort: SearchSort::Score,
        page: 1,
    }))
    .await;
    assert!(matches!(
        next(&mut rx).await,
        Event::RemoteFilesPage { ref query, page: 1, result: Ok(_), .. } if query == "spec"
    ));

    core.handle(Command::Collab(CollabCommand::UploadFiles {
        channel: ch.clone(),
        thread_ts: None,
        broadcast: false,
        content: Some(MessageContent::plain("attached")),
        files: vec![UploadFile {
            filename: "note.txt".into(),
            bytes: b"hello".to_vec().into(),
        }],
    }))
    .await;
    core.handle(Command::Collab(CollabCommand::DeleteFile {
        file_id: "F0DEL".into(),
    }))
    .await;
    assert!(matches!(
        next(&mut rx).await,
        Event::FileDeleted { ref file_id } if file_id == "F0DEL"
    ));

    core.handle(Command::Collab(CollabCommand::RequestFilePermission {
        file_id: "F0PERM".into(),
        request_type: "edit".into(),
    }))
    .await;
    assert!(matches!(
        next(&mut rx).await,
        Event::FilePermissionRequested { ref file_id } if file_id == "F0PERM"
    ));

    core.handle(Command::Collab(CollabCommand::SetFileFavorite {
        file_id: "F0FAV".into(),
        collection_id: None,
        starred: true,
    }))
    .await;
    assert!(matches!(
        next(&mut rx).await,
        Event::FilesExtrasLoaded { .. }
    ));

    core.handle(Command::Collab(CollabCommand::CreateFileCollection {
        name: "Specs".into(),
        emoji: Some("memo".into()),
    }))
    .await;
    assert!(matches!(
        next(&mut rx).await,
        Event::FilesExtrasLoaded { .. }
    ));

    core.handle(Command::Collab(CollabCommand::DeleteFileCollection {
        collection_id: "Fc1".into(),
    }))
    .await;
    assert!(matches!(
        next(&mut rx).await,
        Event::FilesExtrasLoaded { .. }
    ));

    core.handle(Command::Collab(CollabCommand::RestoreDeletedFile {
        file_id: "F0REST".into(),
    }))
    .await;
    let ev1 = next(&mut rx).await;
    let ev2 = next(&mut rx).await;
    assert!(
        matches!(ev1, Event::FileRestored { ref file_id } if file_id == "F0REST")
            || matches!(ev2, Event::FileRestored { ref file_id } if file_id == "F0REST")
    );

    // 2. Lists create / update cell / delete / add message / archive.
    core.handle(Command::Collab(CollabCommand::CreateList {
        name: "Roadmap".into(),
        description: Some("Q4".into()),
        channel: Some(ch.clone()),
    }))
    .await;
    assert!(matches!(
        next(&mut rx).await,
        Event::ListCreated { ref name, .. } if name == "Roadmap"
    ));

    core.handle(Command::Collab(CollabCommand::UpdateListCell {
        list_id: "F0LIST".into(),
        row_id: "Rec1".into(),
        cells: vec![],
    }))
    .await;
    assert!(matches!(next(&mut rx).await, Event::ListLoaded { .. }));
    assert!(matches!(next(&mut rx).await, Event::ListMetaLoaded { .. }));

    core.handle(Command::Collab(CollabCommand::DeleteListItem {
        list_id: "F0LIST".into(),
        row_id: "Rec1".into(),
    }))
    .await;
    assert!(matches!(next(&mut rx).await, Event::ListLoaded { .. }));
    assert!(matches!(next(&mut rx).await, Event::ListMetaLoaded { .. }));

    core.handle(Command::Collab(CollabCommand::AddMessageToList {
        list_id: "F0LIST".into(),
        channel: ch.clone(),
        ts: ts.clone(),
    }))
    .await;
    assert!(matches!(
        next(&mut rx).await,
        Event::MessageAddedToList { ref list_id, .. } if list_id == "F0LIST"
    ));

    core.handle(Command::Collab(CollabCommand::ArchiveListItem {
        list_id: "F0LIST".into(),
        row_id: "Rec1".into(),
    }))
    .await;
    assert!(matches!(next(&mut rx).await, Event::ListLoaded { .. }));
    assert!(matches!(next(&mut rx).await, Event::ListMetaLoaded { .. }));

    // 3. App Home open, Workflow trigger trip & info, Modal submit/close, Call info.
    core.handle(Command::Collab(CollabCommand::OpenAppHome {
        app_id: "A1".into(),
        team_id: "T1".into(),
    }))
    .await;
    core.handle(Command::Collab(CollabCommand::TripWorkflowTrigger {
        url: "https://slack.com/shortcuts/Ft1/abc".into(),
        context: serde_json::json!({}),
    }))
    .await;
    assert!(matches!(
        next(&mut rx).await,
        Event::WorkflowTripped { ref url, .. } if url.contains("Ft1")
    ));

    core.handle(Command::Collab(CollabCommand::FetchWorkflowTriggerInfo {
        trigger_id: "Ft1".into(),
    }))
    .await;
    assert!(matches!(
        next(&mut rx).await,
        Event::WorkflowTriggerInfoLoaded { ref trigger_id, info: Ok(_) } if trigger_id == "Ft1"
    ));

    core.handle(Command::Collab(CollabCommand::SubmitModal {
        view_id: "V1".into(),
        hash: Some("h1".into()),
        state_values: serde_json::json!({}),
    }))
    .await;
    assert!(matches!(
        next(&mut rx).await,
        Event::ModalSubmitResult { ref view_id, outcome: Ok(_) } if view_id == "V1"
    ));

    core.handle(Command::Collab(CollabCommand::CloseModal {
        view_id: "V1".into(),
        root_view_id: None,
        hash: None,
    }))
    .await;

    core.handle(Command::Collab(CollabCommand::FetchCallInfo {
        call_id: "R0CALL".into(),
    }))
    .await;
    assert!(matches!(
        next(&mut rx).await,
        Event::CallInfoLoaded { ref call_id, call: Ok(_) } if call_id == "R0CALL"
    ));

    // 4. Block / Attachment / Legacy Dialog suggestions, submit, and cancel.
    core.handle(Command::Collab(CollabCommand::BlockSuggestions {
        key: "k-blk".into(),
        bot: bot.clone(),
        app_id: "A1".into(),
        team: ws.clone(),
        action_id: "act".into(),
        block_id: "blk".into(),
        value: "q".into(),
        container: ActionContainer {
            channel: ch.clone(),
            message_ts: ts.clone(),
            attachment_id: None,
            is_ephemeral: false,
            view_id: None,
        },
    }))
    .await;
    assert!(matches!(
        next(&mut rx).await,
        Event::BlockSuggestions { ref key, .. } if key == "k-blk"
    ));

    core.handle(Command::Collab(CollabCommand::AttachmentSuggestions {
        key: "k-att".into(),
        service_id: bot,
        payload: AttachmentSuggestionPayload {
            channel: ch.clone(),
            message_ts: ts.clone(),
            attachment_id: "1".into(),
            callback_id: "cb".into(),
            is_ephemeral: false,
            name: "sel".into(),
            value: "q".into(),
        },
    }))
    .await;
    assert!(matches!(
        next(&mut rx).await,
        Event::BlockSuggestions { ref key, .. } if key == "k-att"
    ));

    core.handle(Command::Collab(CollabCommand::SubmitLegacyDialog {
        dialog_id: "D1".into(),
        submission: serde_json::json!({"field": "ok"}),
    }))
    .await;
    assert!(matches!(
        next(&mut rx).await,
        Event::LegacyDialogSubmitResult { ref dialog_id, outcome: Ok(_) } if dialog_id == "D1"
    ));

    core.handle(Command::Collab(CollabCommand::CancelLegacyDialog {
        dialog_id: "D1".into(),
    }))
    .await;

    core.handle(Command::Collab(CollabCommand::LegacyDialogSuggestions {
        key: "k-dlg".into(),
        dialog_id: "D1".into(),
        name: "sel".into(),
        value: "q".into(),
    }))
    .await;
    assert!(matches!(
        next(&mut rx).await,
        Event::BlockSuggestions { ref key, .. } if key == "k-dlg"
    ));

    // 5. TranscribeMediaFile: cached hit returns immediately; uncached missing file fails cleanly.
    let fid_cached = FileId::from("F0CACHED");
    store
        .lock()
        .expect("store")
        .upsert_file_transcript_with_cues(&ws, &fid_cached, "parakeet", "hello world", &[])
        .expect("upsert transcript");
    core.handle(Command::Collab(CollabCommand::TranscribeMediaFile {
        file_id: fid_cached.clone(),
        local_path: std::path::PathBuf::from("/nonexistent/cached.mp4"),
        provider: crate::huddle::TranscriptionProvider::SlackBuiltIn,
    }))
    .await;
    assert!(matches!(
        next(&mut rx).await,
        Event::FileTranscriptReady { ref file_id, ref text, .. }
            if *file_id == fid_cached && text == "hello world"
    ));

    let fid_miss = FileId::from("F0MISS");
    core.handle(Command::Collab(CollabCommand::TranscribeMediaFile {
        file_id: fid_miss.clone(),
        local_path: std::path::PathBuf::from("/nonexistent/missing.mp4"),
        provider: crate::huddle::TranscriptionProvider::SlackBuiltIn,
    }))
    .await;
    assert!(matches!(
        next(&mut rx).await,
        Event::FileTranscriptFailed { ref file_id, .. } if *file_id == fid_miss
    ));

    // 6. Slack Connect invites, bookmarks in folder / remove, scheduled messages, edit/delete, typing.
    core.handle(Command::Channel(ChannelCommand::InviteSharedChannel {
        channel: ch.clone(),
        email: "partner@example.com".into(),
        external_limited: true,
    }))
    .await;
    assert!(matches!(
        next(&mut rx).await,
        Event::SharedInviteSent { ref channel, .. } if *channel == ch
    ));

    core.handle(Command::Channel(ChannelCommand::AcceptSharedInvite {
        invite_id: "I0ACC".into(),
        channel_name: "ext-shared".into(),
        is_private: false,
    }))
    .await;
    assert!(matches!(
        next(&mut rx).await,
        Event::SharedInviteAccepted { ref invite_id, .. } if invite_id == "I0ACC"
    ));

    core.handle(Command::Channel(ChannelCommand::ListConnectInvites))
        .await;
    assert!(matches!(
        next(&mut rx).await,
        Event::ConnectInvitesLoaded(Ok(_))
    ));

    core.handle(Command::Channel(ChannelCommand::RevokeSharedInvite {
        invite_id: "I0REV".into(),
    }))
    .await;
    assert!(matches!(
        next(&mut rx).await,
        Event::SharedInviteRevoked { ref invite_id } if invite_id == "I0REV"
    ));

    core.handle(Command::Messaging(MessagingCommand::EditMessage {
        channel: ch.clone(),
        ts: ts.clone(),
        content: MessageContent::plain("edited"),
    }))
    .await;
    core.handle(Command::Messaging(MessagingCommand::DeleteMessage {
        channel: ch.clone(),
        ts: ts.clone(),
    }))
    .await;
    core.handle(Command::Messaging(MessagingCommand::AddBookmarkInFolder {
        channel: ch.clone(),
        title: "Docs".into(),
        url: "https://example.com".into(),
        parent_id: "BkF1".into(),
    }))
    .await;
    assert!(matches!(
        next(&mut rx).await,
        Event::BookmarksLoaded { ref channel, .. } if *channel == ch
    ));

    core.handle(Command::Messaging(MessagingCommand::RemoveBookmark {
        channel: ch.clone(),
        bookmark_id: "Bk1".into(),
    }))
    .await;
    assert!(matches!(
        next(&mut rx).await,
        Event::BookmarksLoaded { ref channel, .. } if *channel == ch
    ));

    core.handle(Command::Messaging(MessagingCommand::LoadScheduledMessages))
        .await;
    assert!(matches!(
        next(&mut rx).await,
        Event::ScheduledMessagesLoaded(Ok(_))
    ));

    core.handle(Command::Messaging(MessagingCommand::Typing {
        channel: ch.clone(),
        thread_ts: None,
    }))
    .await;

    core.shutdown().await;
}

#[tokio::test]
async fn transcribe_file_uses_cached_transcript_and_reports_missing_file_errors() {
    let fake = FakeBackend::with_history(1..=1);
    let (store, events, mut rx) = fake_core_parts();
    let ws = TeamId::from("T1");

    // Seed a cached transcript for F_CACHED so TranscribeMediaFile returns it immediately without STT.
    let cached_fid = FileId::from("F_CACHED");
    store
        .lock()
        .unwrap()
        .upsert_file_transcript_with_cues(
            &ws,
            &cached_fid,
            "parakeet-v3",
            "Cached meeting summary line.",
            &[slackless_types::TranscriptCue {
                start_secs: 0.0,
                end_secs: 2.5,
                text: "Cached meeting summary line.".into(),
            }],
        )
        .expect("seed cached transcript");

    let mut core = Core::new(
        fake.clone(),
        Arc::clone(&store),
        ws.clone(),
        events,
        test_media_tx(),
    )
    .await;

    let tmp_media =
        std::env::temp_dir().join(format!("slackless-tr-missing-{}.mp4", std::process::id()));
    let _ = std::fs::remove_file(&tmp_media);

    // 1. Cached transcript returns Event::FileTranscriptReady with stored cues immediately.
    core.handle(Command::Collab(CollabCommand::TranscribeMediaFile {
        file_id: cached_fid.clone(),
        local_path: tmp_media.clone(),
        provider: crate::huddle::TranscriptionProvider::SlackBuiltIn,
    }))
    .await;
    let ev_cached = tokio::time::timeout(Duration::from_secs(2), next(&mut rx))
        .await
        .expect("cached transcript event");
    assert!(
        matches!(
            ev_cached,
            Event::FileTranscriptReady { ref file_id, ref text, ref cues }
                if file_id == &cached_fid && text == "Cached meeting summary line." && cues.len() == 1
        ),
        "expected cached FileTranscriptReady, got {ev_cached:?}"
    );

    // 2. Uncached file with non-local provider emits Event::FileTranscriptFailed cleanly.
    let miss_fid = FileId::from("F_MISS");
    core.handle(Command::Collab(CollabCommand::TranscribeMediaFile {
        file_id: miss_fid.clone(),
        local_path: tmp_media,
        provider: crate::huddle::TranscriptionProvider::SlackBuiltIn,
    }))
    .await;
    let ev_fail = tokio::time::timeout(Duration::from_secs(3), next(&mut rx))
        .await
        .expect("failed transcript event");
    assert!(
        matches!(
            ev_fail,
            Event::FileTranscriptFailed { ref file_id, ref error }
                if file_id == &miss_fid && !error.is_empty()
        ),
        "expected FileTranscriptFailed, got {ev_fail:?}"
    );

    core.shutdown().await;
}

#[tokio::test]
async fn reconnect_unverified_tail_prevents_hole_inside_floor_interval_through_core_events() {
    use crate::api::ConversationCounts;

    let base = 1_700_000_000_i64;
    let mk = |ch: &ChannelId, i: i64| Message {
        ts: Ts::from(format!("{}.000100", base + i * 10)),
        channel: Some(ch.clone()),
        user: Some(UserId::from("U1")),
        text: format!("m-{i}"),
        ..Default::default()
    };
    let t = |i: i64| Ts::from(format!("{}.000100", base + i * 10));

    let ch_gap = ChannelId::from("C_RECON_GAP");
    let ch_join = ChannelId::from("C_RECON_JOIN");
    let ws = TeamId::from("T1");

    let fake = FakeBackend::default();
    let gate = Arc::new(tokio::sync::Notify::new());
    {
        let mut state = fake.state.lock().unwrap();
        state.counts_gate = Some(Arc::clone(&gate));
        // After reconnect:
        // - C_RECON_GAP missed 16..=25 while offline; live RTM 26 arrives first; Slack's newest
        //   prefetch page holds 23..=26 (strictly above old tail 15 -> gap).
        // - C_RECON_JOIN missed 16..=17 while offline; live RTM 18 arrives first; Slack's newest
        //   prefetch page holds 14..=18 (overlaps old tail 15 -> rejoin).
        state.recent_by_channel.insert(
            ch_gap.clone(),
            (23..=26_i64).map(|i| mk(&ch_gap, i)).collect(),
        );
        state.recent_by_channel.insert(
            ch_join.clone(),
            (14..=18_i64).map(|i| mk(&ch_join, i)).collect(),
        );
    }
    fake.set_counts(ClientCounts {
        channels: vec![
            ConversationCounts {
                id: ch_gap.clone(),
                latest: Some(t(26)),
                has_unreads: true,
                ..Default::default()
            },
            ConversationCounts {
                id: ch_join.clone(),
                latest: Some(t(18)),
                has_unreads: true,
                ..Default::default()
            },
        ],
        ..Default::default()
    });

    let (store, events, mut rx) = fake_core_parts();
    {
        let mut s = store.lock().unwrap();
        let pre_gap: Vec<Message> = (10..=15_i64).map(|i| mk(&ch_gap, i)).collect();
        let pre_join: Vec<Message> = (10..=15_i64).map(|i| mk(&ch_join, i)).collect();
        s.upsert_history_page(&ws, &ch_gap, &pre_gap, base + 500)
            .unwrap();
        s.upsert_history_page(&ws, &ch_join, &pre_join, base + 500)
            .unwrap();
        // Known channels: a message from an unknown channel makes the live handler spawn a
        // `conversations.info` hydration whose `Conversations` event would race these exact
        // event-order assertions.
        for ch in [&ch_gap, &ch_join] {
            s.upsert_conversation(
                &ws,
                &Conversation {
                    id: ch.clone(),
                    ..Default::default()
                },
            )
            .unwrap();
        }
    }

    let mut core = Core::new(
        fake.clone(),
        Arc::clone(&store),
        ws.clone(),
        events,
        test_media_tx(),
    )
    .await;

    // 1. Initial connect, then disconnect.
    core.on_rtm(RtmEvent::State(ConnectionState::Connected {
        fast_reconnect: false,
    }))
    .await;
    assert!(matches!(next(&mut rx).await, Event::Connection(_)));

    core.on_rtm(RtmEvent::State(ConnectionState::Disconnected {
        reason: "sleep".into(),
    }))
    .await;
    assert!(matches!(next(&mut rx).await, Event::Connection(_)));

    // 2. Reconnect: marks tails unverified synchronously and spawns reconnect counts/prefetch
    //    (held at `counts_gate` so live RTM messages arrive first).
    core.on_rtm(RtmEvent::State(ConnectionState::Connected {
        fast_reconnect: true,
    }))
    .await;
    assert!(matches!(next(&mut rx).await, Event::Connection(_)));

    // 3. Live RTM messages arrive BEFORE prefetch finishes.
    let live_gap = mk(&ch_gap, 26);
    let live_join = mk(&ch_join, 18);
    core.on_rtm(RtmEvent::Event(SlackEvent::Message(MessageEvent::Message(
        Box::new(live_gap),
    ))))
    .await;
    assert_eq!(
        next(&mut rx).await,
        Event::StoreChanged {
            channel: ch_gap.clone()
        }
    );
    assert!(matches!(next(&mut rx).await, Event::MessagePosted { .. }));

    core.on_rtm(RtmEvent::Event(SlackEvent::Message(MessageEvent::Message(
        Box::new(live_join),
    ))))
    .await;
    assert_eq!(
        next(&mut rx).await,
        Event::StoreChanged {
            channel: ch_join.clone()
        }
    );
    assert!(matches!(next(&mut rx).await, Event::MessagePosted { .. }));

    // While unverified, live messages MUST NOT advance tail_ts past the pre-disconnect tail 15.
    {
        let s = store.lock().unwrap();
        assert_eq!(
            s.history_tail(&ws, &ch_gap).unwrap(),
            Some(t(15)),
            "live RTM after reconnect must not advance unverified tail on C_RECON_GAP"
        );
        assert_eq!(
            s.history_tail(&ws, &ch_join).unwrap(),
            Some(t(15)),
            "live RTM after reconnect must not advance unverified tail on C_RECON_JOIN"
        );
    }

    // 4. Release reconnect counts + prefetch and wait for both channels' StoreChanged events.
    gate.notify_waiters();
    let mut saw_counts = false;
    let mut prefetched = HashSet::new();
    while !saw_counts || prefetched.len() < 2 {
        match tokio::time::timeout(Duration::from_secs(3), next(&mut rx))
            .await
            .expect("reconnect prefetch event")
        {
            Event::Counts(_) => saw_counts = true,
            Event::StoreChanged { channel } => {
                prefetched.insert(channel);
            }
            _ => {}
        }
    }

    // 5. Verify no hole exists inside [F, tail] for either channel.
    {
        let s = store.lock().unwrap();
        assert_eq!(
            s.history_floor(&ws, &ch_gap).unwrap(),
            Some(t(23)),
            "gapped prefetch page must raise F to page_min (23) rather than counting as overlap"
        );
        assert_eq!(s.history_tail(&ws, &ch_gap).unwrap(), Some(t(26)));
        let gap_tss: Vec<Ts> = s
            .contiguous_channel_history(&ws, &ch_gap, None, 100)
            .unwrap()
            .into_iter()
            .map(|r| r.message.ts)
            .collect();
        let expected_gap: Vec<Ts> = (23..=26_i64).map(&t).collect();
        assert_eq!(
            gap_tss, expected_gap,
            "no hole inside [F, tail] for C_RECON_GAP"
        );

        assert_eq!(
            s.history_floor(&ws, &ch_join).unwrap(),
            Some(t(10)),
            "overlapping prefetch page must rejoin seamlessly to old F (10)"
        );
        assert_eq!(s.history_tail(&ws, &ch_join).unwrap(), Some(t(18)));
        let join_tss: Vec<Ts> = s
            .contiguous_channel_history(&ws, &ch_join, None, 100)
            .unwrap()
            .into_iter()
            .map(|r| r.message.ts)
            .collect();
        let expected_join: Vec<Ts> = (10..=18_i64).map(&t).collect();
        assert_eq!(
            join_tss, expected_join,
            "overlapping prefetch must include every missed message 10..=18 with no hole"
        );
    }

    // 6. Now that the tail is verified, a new live RTM message advances tail_ts normally.
    core.on_rtm(RtmEvent::Event(SlackEvent::Message(MessageEvent::Message(
        Box::new(mk(&ch_gap, 27)),
    ))))
    .await;
    assert_eq!(
        next(&mut rx).await,
        Event::StoreChanged {
            channel: ch_gap.clone()
        }
    );
    assert!(matches!(next(&mut rx).await, Event::MessagePosted { .. }));
    assert_eq!(
        store.lock().unwrap().history_tail(&ws, &ch_gap).unwrap(),
        Some(t(27))
    );

    core.shutdown().await;
}

#[tokio::test]
async fn cold_launch_first_connect_marks_tails_unverified_and_prevents_hole() {
    let base: i64 = 1_700_000_000;
    let t = |i: i64| Ts::from(format!("{}.000100", base + i * 10));
    let mk = |ch: &ChannelId, i: i64| Message {
        ts: t(i),
        channel: Some(ch.clone()),
        user: Some(UserId::from("U1")),
        text: format!("msg-{i}"),
        ..Default::default()
    };

    let ws = TeamId::from("T1");
    let ch_gap = ChannelId::from("C_COLD_GAP");
    let ch_join = ChannelId::from("C_COLD_JOIN");
    let fake = FakeBackend::default();
    {
        let mut state = fake.state.lock().unwrap();
        state.recent_by_channel.insert(
            ch_gap.clone(),
            (23..=26_i64).map(|i| mk(&ch_gap, i)).collect(),
        );
        state.recent_by_channel.insert(
            ch_join.clone(),
            (14..=18_i64).map(|i| mk(&ch_join, i)).collect(),
        );
    }

    let (store, events, mut rx) = fake_core_parts();
    {
        let mut s = store.lock().unwrap();
        // Stored from previous run with tail_verified = 1 (older than Slack's current history).
        let pre_gap: Vec<Message> = (10..=15_i64).map(|i| mk(&ch_gap, i)).collect();
        let pre_join: Vec<Message> = (10..=15_i64).map(|i| mk(&ch_join, i)).collect();
        s.upsert_history_page(&ws, &ch_gap, &pre_gap, base + 500)
            .unwrap();
        s.upsert_history_page(&ws, &ch_join, &pre_join, base + 500)
            .unwrap();
        assert!(
            s.history_floor_state(&ws, &ch_gap)
                .unwrap()
                .unwrap()
                .tail_verified
        );
        assert!(
            s.history_floor_state(&ws, &ch_join)
                .unwrap()
                .unwrap()
                .tail_verified
        );
    }

    // Fresh process: has_connected_once == false, is_offline == false.
    let mut core = Core::new(
        fake.clone(),
        Arc::clone(&store),
        ws.clone(),
        events,
        test_media_tx(),
    )
    .await;

    // 1. Process's VERY FIRST Connected must synchronously mark every tail unverified.
    core.on_rtm(RtmEvent::State(ConnectionState::Connected {
        fast_reconnect: false,
    }))
    .await;
    assert!(matches!(next(&mut rx).await, Event::Connection(_)));
    {
        let s = store.lock().unwrap();
        assert!(
            !s.history_floor_state(&ws, &ch_gap)
                .unwrap()
                .unwrap()
                .tail_verified,
            "cold launch first Connected must mark tail_verified = false"
        );
        assert!(
            !s.history_floor_state(&ws, &ch_join)
                .unwrap()
                .unwrap()
                .tail_verified,
            "cold launch first Connected must mark tail_verified = false"
        );
    }

    // 2. Live RTM messages arrive BEFORE cold-launch hydrate prefetch runs.
    core.on_rtm(RtmEvent::Event(SlackEvent::Message(MessageEvent::Message(
        Box::new(mk(&ch_gap, 26)),
    ))))
    .await;
    loop {
        if matches!(next(&mut rx).await, Event::MessagePosted { .. }) {
            break;
        }
    }

    core.on_rtm(RtmEvent::Event(SlackEvent::Message(MessageEvent::Message(
        Box::new(mk(&ch_join, 18)),
    ))))
    .await;
    loop {
        if matches!(next(&mut rx).await, Event::MessagePosted { .. }) {
            break;
        }
    }

    // Live messages must NOT have advanced the unverified tail across the overnight gap.
    {
        let s = store.lock().unwrap();
        assert_eq!(s.history_tail(&ws, &ch_gap).unwrap(), Some(t(15)));
        assert_eq!(s.history_tail(&ws, &ch_join).unwrap(), Some(t(15)));
    }

    // 3. Initial cold-launch hydrate prefetch (`force_recent = false`) runs with counts.latest =
    //    the live message's ts: must NOT skip despite live message being in message_current, and
    //    must leave zero holes inside [F, tail].
    prefetch_targets(
        core.ctx(),
        vec![
            (ch_gap.clone(), Some(t(26))),
            (ch_join.clone(), Some(t(18))),
        ],
        false,
        core.conn_epoch.load(Ordering::SeqCst),
    )
    .await
    .unwrap();
    let mut prefetched = HashSet::new();
    while prefetched.len() < 2 {
        if let Event::StoreChanged { channel } =
            tokio::time::timeout(Duration::from_secs(3), next(&mut rx))
                .await
                .expect("cold-launch prefetch StoreChanged")
        {
            prefetched.insert(channel);
        }
    }
    assert!(prefetched.contains(&ch_gap));
    assert!(prefetched.contains(&ch_join));

    {
        let s = store.lock().unwrap();
        let gap_state = s.history_floor_state(&ws, &ch_gap).unwrap().unwrap();
        assert_eq!(gap_state.floor, t(23));
        assert_eq!(gap_state.tail, t(26));
        assert!(gap_state.tail_verified);
        let gap_tss: Vec<Ts> = s
            .contiguous_channel_history(&ws, &ch_gap, None, 100)
            .unwrap()
            .into_iter()
            .map(|r| r.message.ts)
            .collect();
        assert_eq!(gap_tss, (23..=26_i64).map(&t).collect::<Vec<_>>());

        let join_state = s.history_floor_state(&ws, &ch_join).unwrap().unwrap();
        assert_eq!(join_state.floor, t(10));
        assert_eq!(join_state.tail, t(18));
        assert!(join_state.tail_verified);
        let join_tss: Vec<Ts> = s
            .contiguous_channel_history(&ws, &ch_join, None, 100)
            .unwrap()
            .into_iter()
            .map(|r| r.message.ts)
            .collect();
        assert_eq!(join_tss, (10..=18_i64).map(&t).collect::<Vec<_>>());
    }

    core.shutdown().await;
}

/// A history request that began before the websocket's `Connected` (hello) must not prove the
/// tail: a message posted between its snapshot and the hello would otherwise stay missing inside
/// `[floor, tail]` once a later page verified the tail and live writes advanced it.
#[tokio::test]
async fn latest_history_started_before_hello_does_not_verify_the_tail() {
    let base: i64 = 1_700_000_000;
    let t = |i: i64| Ts::from(format!("{}.000100", base + i * 10));
    let mk = |ch: &ChannelId, i: i64| Message {
        ts: t(i),
        channel: Some(ch.clone()),
        user: Some(UserId::from("U1")),
        text: format!("msg-{i}"),
        ..Default::default()
    };
    let ws = TeamId::from("T1");
    let ch = ChannelId::from("C_PREHELLO");
    let fake = FakeBackend::default();
    {
        let mut state = fake.state.lock().unwrap();
        // The page the in-flight request still returns: 8..=10, overlapping the stored tail at 10
        // while message 13 (posted after its snapshot, before the hello) is absent.
        state
            .recent_by_channel
            .insert(ch.clone(), (8..=10_i64).map(|i| mk(&ch, i)).collect());
    }
    let (store, events, mut rx) = fake_core_parts();
    {
        let mut s = store.lock().unwrap();
        let early: Vec<Message> = (8..=10_i64).map(|i| mk(&ch, i)).collect();
        s.upsert_history_page(&ws, &ch, &early, base + 500).unwrap();
        assert!(
            s.history_floor_state(&ws, &ch)
                .unwrap()
                .unwrap()
                .tail_verified
        );
    }
    let mut core = Core::new(
        fake.clone(),
        Arc::clone(&store),
        ws.clone(),
        events,
        test_media_tx(),
    )
    .await;

    let gate = Arc::new(tokio::sync::Notify::new());
    let entered = Arc::new(tokio::sync::Notify::new());
    {
        let mut st = fake.state.lock().unwrap();
        st.recent_history_gate = Some(Arc::clone(&gate));
        st.recent_history_entered_notify = Some(Arc::clone(&entered));
    }
    let entered_fut = entered.notified();
    tokio::pin!(entered_fut);
    entered_fut.as_mut().enable();

    // 1. The preconnect request (as the cold-launch preload sends) is now in flight...
    core.handle(Command::Channel(ChannelCommand::FetchLatestHistory(
        ch.clone(),
    )))
    .await;
    tokio::time::timeout(Duration::from_secs(2), entered_fut)
        .await
        .expect("FetchLatestHistory must reach the backend");

    // 2. ...when the process's very first Connected marks the tail unverified.
    core.on_rtm(RtmEvent::State(ConnectionState::Connected {
        fast_reconnect: false,
    }))
    .await;
    loop {
        if matches!(next(&mut rx).await, Event::Connection(_)) {
            break;
        }
    }

    // 3. The pre-connect page lands: it must not mark the tail verified.
    fake.state.lock().unwrap().recent_history_gate = None;
    gate.notify_waiters();
    loop {
        if matches!(
            next(&mut rx).await,
            Event::StoreChanged { channel } if channel == ch
        ) {
            break;
        }
    }
    assert!(
        !store
            .lock()
            .unwrap()
            .history_floor_state(&ws, &ch)
            .unwrap()
            .unwrap()
            .tail_verified,
        "a page requested before Connected must not verify the tail"
    );

    // 4. A request started after the connect does verify it.
    core.handle(Command::Channel(ChannelCommand::FetchLatestHistory(
        ch.clone(),
    )))
    .await;
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if matches!(
                next(&mut rx).await,
                Event::StoreChanged { channel } if channel == ch
            ) {
                break;
            }
        }
    })
    .await
    .expect("post-connect FetchLatestHistory must complete");
    assert!(
        store
            .lock()
            .unwrap()
            .history_floor_state(&ws, &ch)
            .unwrap()
            .unwrap()
            .tail_verified,
        "a page requested after Connected may verify the tail"
    );
}

#[tokio::test]
async fn history_error_events_carry_typed_network_flag_not_body_substring() {
    let fake = FakeBackend::default();
    let (store, events, mut rx) = fake_core_parts();
    let ws = TeamId::from("T1");
    let ch = ChannelId::from("C_ERR_TYPED");
    let mut core = Core::new(fake.clone(), store, ws, events, test_media_tx()).await;

    // 4xx body containing "connection timeout network" MUST report network = false.
    fake.set_history_status_error(ch.clone(), 400, "bad connection timeout network");
    core.handle(Command::Channel(ChannelCommand::FetchHistoryBefore {
        channel: ch.clone(),
        before: Ts::from("1700000100.000100"),
        generation: 0,
    }))
    .await;
    let ev = loop {
        let ev = next(&mut rx).await;
        if matches!(ev, Event::HistoryOlderLoaded { .. }) {
            break ev;
        }
    };
    assert!(
        matches!(
            ev,
            Event::HistoryOlderLoaded {
                error: Some(_),
                network_error: false,
                ..
            }
        ),
        "400 error body with 'connection'/'timeout'/'network' must have network_error=false; got {ev:?}"
    );

    core.handle(Command::Channel(ChannelCommand::FetchHistoryUntil {
        channel: ch.clone(),
        since: 1_699_000_000,
    }))
    .await;
    let ev = loop {
        let ev = next(&mut rx).await;
        if matches!(ev, Event::HistoryRangeLoaded { .. }) {
            break ev;
        }
    };
    assert!(
        matches!(
            ev,
            Event::HistoryRangeLoaded {
                outcome: HistoryRangeOutcome::Failed { network: false, .. },
                ..
            }
        ),
        "400 HistoryRangeLoaded must have network=false; got {ev:?}"
    );

    // 503 outage MUST report network = true.
    fake.set_history_status_error(ch.clone(), 503, "edge unavailable");
    core.handle(Command::Channel(ChannelCommand::FetchHistoryBefore {
        channel: ch.clone(),
        before: Ts::from("1700000100.000100"),
        generation: 0,
    }))
    .await;
    let ev = loop {
        let ev = next(&mut rx).await;
        if matches!(ev, Event::HistoryOlderLoaded { .. }) {
            break ev;
        }
    };
    assert!(
        matches!(
            ev,
            Event::HistoryOlderLoaded {
                error: Some(_),
                network_error: true,
                ..
            }
        ),
        "503 HistoryOlderLoaded must have network_error=true; got {ev:?}"
    );

    core.handle(Command::Channel(ChannelCommand::FetchHistoryUntil {
        channel: ch.clone(),
        since: 1_699_000_000,
    }))
    .await;
    let ev = loop {
        let ev = next(&mut rx).await;
        if matches!(ev, Event::HistoryRangeLoaded { .. }) {
            break ev;
        }
    };
    assert!(
        matches!(
            ev,
            Event::HistoryRangeLoaded {
                outcome: HistoryRangeOutcome::Failed { network: true, .. },
                ..
            }
        ),
        "503 HistoryRangeLoaded must have network=true; got {ev:?}"
    );

    core.shutdown().await;
}

#[tokio::test]
async fn permanent_not_found_lookups_stay_quiet_and_suppress_retries() {
    let fake = FakeBackend::default();
    let missing_user = UserId::from("U_MISSING");
    let ok_user = UserId::from("U_OK");
    let missing_bot = BotId::from("B_MISSING");
    {
        let mut state = fake.state.lock().unwrap();
        state
            .user_info_errors
            .insert(missing_user.clone(), "user_not_found");
        state
            .bot_info_errors
            .insert(missing_bot.clone(), "bot_not_found");
        state.thread_mark_error = Some("message_not_found");
    }

    let (store, events, mut rx) = fake_core_parts();
    let mut core = Core::new(
        fake.clone(),
        Arc::clone(&store),
        TeamId::from("T1"),
        events,
        test_media_tx(),
    )
    .await;

    // 1. `users.info` returning `user_not_found` stays quiet, keeps the id in `users_asked`,
    //    and still resolves remaining users in the same batch.
    core.handle(Command::Workspace(WorkspaceCommand::ResolveUsers(vec![
        missing_user.clone(),
        ok_user.clone(),
    ])))
    .await;
    assert_eq!(
        next(&mut rx).await,
        Event::UsersChanged(vec![ok_user.clone()])
    );
    wait_until("first ResolveUsers finished", || {
        core.tasks.inner.lock().unwrap().handles.is_empty()
    })
    .await;
    // Second request for the same missing user must not call `users.info` again.
    core.handle(Command::Workspace(WorkspaceCommand::ResolveUsers(vec![
        missing_user.clone(),
    ])))
    .await;
    wait_until("second ResolveUsers finished", || {
        core.tasks.inner.lock().unwrap().handles.is_empty()
    })
    .await;
    assert_eq!(
        fake.user_info_calls()
            .iter()
            .filter(|id| **id == missing_user)
            .count(),
        1,
        "user_not_found must remain cached in users_asked"
    );

    // 2. `bots.info` returning `bot_not_found` stays quiet and never retries.
    core.handle(Command::Workspace(WorkspaceCommand::ResolveBots(vec![
        missing_bot.clone(),
    ])))
    .await;
    wait_until("first ResolveBots finished", || {
        core.tasks.inner.lock().unwrap().handles.is_empty()
    })
    .await;
    core.handle(Command::Workspace(WorkspaceCommand::ResolveBots(vec![
        missing_bot.clone(),
    ])))
    .await;
    wait_until("second ResolveBots finished", || {
        core.tasks.inner.lock().unwrap().handles.is_empty()
    })
    .await;
    assert_eq!(
        fake.state
            .lock()
            .unwrap()
            .bot_info_calls
            .iter()
            .filter(|id| **id == missing_bot)
            .count(),
        1,
        "bot_not_found must remain cached in bots_asked"
    );

    // 3. `subscriptions.thread.mark` returning `message_not_found` stays quiet.
    core.handle(Command::Messaging(MessagingCommand::MarkThreadRead {
        channel: c1(),
        thread_ts: Ts::from("1.0"),
        ts: Ts::from("1.1"),
    }))
    .await;
    wait_until("mark_thread_read message_not_found finished", || {
        core.tasks.inner.lock().unwrap().handles.is_empty()
    })
    .await;
    assert_eq!(fake.state.lock().unwrap().thread_mark_calls.len(), 1);

    let errors: Vec<Event> = std::iter::from_fn(|| rx.try_recv().ok())
        .filter(|e| matches!(e, Event::Error(_)))
        .collect();
    assert!(
        errors.is_empty(),
        "permanent *_not_found lookups must not emit Event::Error: {errors:?}"
    );

    // Non-`message_not_found` errors on `mark_thread_read` still report Event::Error.
    fake.state.lock().unwrap().thread_mark_error = Some("channel_not_found");
    core.handle(Command::Messaging(MessagingCommand::MarkThreadRead {
        channel: c1(),
        thread_ts: Ts::from("2.0"),
        ts: Ts::from("2.1"),
    }))
    .await;
    assert!(
        matches!(next(&mut rx).await, Event::Error(msg) if msg.contains("subscriptions.thread.mark"))
    );

    core.shutdown().await;
}

#[tokio::test]
async fn peer_dnd_and_presence_skip_slackbot_bots_and_quiet_user_not_found() {
    let fake = FakeBackend::default();
    let d_slackbot = ChannelId::from("D_SLACKBOT");
    let d_bot = ChannelId::from("D_BOT");
    let d_missing = ChannelId::from("D_MISSING");
    let d_perm = ChannelId::from("D_PERM");
    let u_bot = UserId::from("U_APP_BOT");
    let u_gone = UserId::from("U_GONE");
    let u_perm = UserId::from("U_PERM");

    {
        let mut state = fake.state.lock().unwrap();
        state.dnd_errors.insert(u_gone.clone(), "user_not_found");
        state
            .presence_errors
            .insert(u_gone.clone(), "user_not_found");
        state
            .presence_errors
            .insert(u_perm.clone(), "not_allowed_token_type");
    }

    let (store, events, mut rx) = fake_core_parts();
    let ws = TeamId::from("T1");
    {
        let mut s = store.lock().unwrap();
        for (ch, peer) in [
            (&d_slackbot, UserId::from("USLACKBOT")),
            (&d_bot, u_bot.clone()),
            (&d_missing, u_gone.clone()),
            (&d_perm, u_perm.clone()),
        ] {
            s.upsert_conversation(
                &ws,
                &Conversation {
                    id: ch.clone(),
                    is_im: true,
                    is_open: true,
                    user: Some(peer),
                    ..Default::default()
                },
            )
            .unwrap();
        }
        s.upsert_user(
            &ws,
            &User {
                id: u_bot.clone(),
                is_bot: true,
                ..Default::default()
            },
        )
        .unwrap();
    }

    let mut core = Core::new(
        fake.clone(),
        Arc::clone(&store),
        ws,
        events,
        test_media_tx(),
    )
    .await;

    // 1. USLACKBOT skips both `dnd.info` and `users.getPresence`.
    core.fetch_peer_dnd(d_slackbot.clone());
    core.watch_peer_presence(d_slackbot);
    // 2. Bot users in store skip `dnd.info`.
    core.fetch_peer_dnd(d_bot);
    wait_until("slackbot and bot peer tasks finished", || {
        core.tasks.inner.lock().unwrap().handles.is_empty()
    })
    .await;
    assert!(
        fake.dnd_calls().is_empty(),
        "must skip dnd.info for USLACKBOT and bots"
    );
    assert!(
        fake.presence_calls().is_empty(),
        "must skip users.getPresence for USLACKBOT"
    );

    // 3. `user_not_found` on `dnd.info` and `users.getPresence` stays quiet, and `presence_peers`
    //    keeps `u_gone` so revisiting the DM never loops on `users.getPresence`.
    core.fetch_peer_dnd(d_missing.clone());
    core.watch_peer_presence(d_missing.clone());
    wait_until("first missing-peer dnd/presence finished", || {
        core.tasks.inner.lock().unwrap().handles.is_empty()
    })
    .await;
    core.fetch_peer_dnd(d_missing.clone());
    core.watch_peer_presence(d_missing);
    wait_until("second missing-peer dnd/presence finished", || {
        core.tasks.inner.lock().unwrap().handles.is_empty()
    })
    .await;
    assert_eq!(fake.dnd_calls(), vec![u_gone.clone(), u_gone.clone()]);
    assert_eq!(
        fake.presence_calls(),
        vec![u_gone],
        "user_not_found must keep peer in watched set so revisiting never loops"
    );
    let quiet_errors: Vec<Event> = std::iter::from_fn(|| rx.try_recv().ok())
        .filter(|e| matches!(e, Event::Error(_)))
        .collect();
    assert!(
        quiet_errors.is_empty(),
        "skipped/user_not_found peer checks must stay quiet: {quiet_errors:?}"
    );

    // 4. Other non-transient `users.getPresence` errors emit Event::Error once but also keep
    //    the peer in `watched` so revisiting does not retry permanently failing lookups.
    core.watch_peer_presence(d_perm.clone());
    assert!(matches!(next(&mut rx).await, Event::Error(msg) if msg.contains("users.getPresence")));
    wait_until("first perm-error presence finished", || {
        core.tasks.inner.lock().unwrap().handles.is_empty()
    })
    .await;
    core.watch_peer_presence(d_perm);
    wait_until("second perm-error presence finished", || {
        core.tasks.inner.lock().unwrap().handles.is_empty()
    })
    .await;
    assert_eq!(
        fake.presence_calls()
            .iter()
            .filter(|id| **id == u_perm)
            .count(),
        1,
        "non-transient presence error must not remove peer from watched set"
    );

    core.shutdown().await;
}

#[tokio::test]
async fn load_saved_items_hydrates_saved_file_via_files_info() {
    use crate::api::{SavedItem, SavedItemState};
    use crate::types::FileId;

    let fake = FakeBackend::default();
    {
        let mut state = fake.state.lock().expect("lock fake state");
        state.saved_by_filter.insert(
            "saved",
            vec![
                SavedItem {
                    channel: ChannelId::from("F123"),
                    ts: Ts::new(String::new()),
                    state: SavedItemState::InProgress,
                    date_due: Some(1_700_005_000),
                    date_created: Some(1_700_000_000),
                    message: None,
                    file: None,
                },
                SavedItem {
                    channel: ChannelId::from("F_MISSING"),
                    ts: Ts::new(String::new()),
                    state: SavedItemState::InProgress,
                    date_due: None,
                    date_created: Some(1_700_000_001),
                    message: None,
                    file: None,
                },
            ],
        );
        state.files_info_map.insert(
            "F123".into(),
            File {
                id: FileId::from("F123"),
                name: Some("architecture.pdf".into()),
                title: Some("Architecture Spec".into()),
                ..Default::default()
            },
        );
    }

    let (store, events, mut rx) = fake_core_parts();
    let mut core = Core::new(
        fake.clone(),
        Arc::clone(&store),
        TeamId::from("T1"),
        events,
        test_media_tx(),
    )
    .await;

    core.handle(Command::Messaging(MessagingCommand::LoadSaved))
        .await;
    let Event::SavedLoaded(Ok(items)) = next(&mut rx).await else {
        panic!("expected SavedLoaded(Ok)");
    };
    assert_eq!(items.len(), 2);
    assert_eq!(items[0].channel.as_str(), "F123");
    assert_eq!(
        items[0].file.as_ref().and_then(|f| f.title.as_deref()),
        Some("Architecture Spec")
    );
    assert_eq!(
        items[0].file.as_ref().and_then(|f| f.name.as_deref()),
        Some("architecture.pdf")
    );
    // Missing/failed files.info is tolerated gracefully without failing the whole saved load.
    assert_eq!(items[1].channel.as_str(), "F_MISSING");
    assert!(items[1].file.is_none());
    assert_eq!(
        fake.state.lock().expect("lock fake state").files_info_calls,
        vec!["F123".to_owned(), "F_MISSING".to_owned()]
    );

    core.shutdown().await;
}

#[tokio::test]
async fn load_files_extras_preserves_partial_successes_and_suppresses_all_failed() {
    let fake = FakeBackend::default();
    {
        let mut state = fake.state.lock().expect("lock fake state");
        state.files_favorites = vec!["F_STAR".into()];
        state.files_deleted = vec![api::DeletedFile {
            id: "F_DEL".into(),
            title: "Old Spec".into(),
            date_delete: 456,
            file_type: "quip".into(),
        }];
        state.fail_files_collections = true;
    }

    let (store, events, mut rx) = fake_core_parts();
    let mut core = Core::new(
        fake.clone(),
        Arc::clone(&store),
        TeamId::from("T1"),
        events,
        test_media_tx(),
    )
    .await;

    // 1. collections fails while favorites and deleted succeed -> FilesExtrasLoaded carries Some/None/Some + Error.
    core.handle(Command::Collab(CollabCommand::LoadFilesExtras))
        .await;
    let loaded = next(&mut rx).await;
    let err = next(&mut rx).await;
    assert!(
        matches!(
            loaded,
            Event::FilesExtrasLoaded {
                favorites: Some(ref favs),
                collections: None,
                deleted: Some(ref del),
            } if favs == &vec!["F_STAR".to_owned()] && del.len() == 1 && del[0].id == "F_DEL"
        ),
        "expected partial FilesExtrasLoaded with favorites=Some, collections=None, deleted=Some; got {loaded:?}"
    );
    assert!(
        matches!(err, Event::Error(ref msg) if msg.contains("collections_failed")),
        "expected Error for failed collections endpoint; got {err:?}"
    );

    // 2. All 3 endpoints fail -> only Event::Error is emitted (no FilesExtrasLoaded).
    {
        let mut state = fake.state.lock().expect("lock fake state");
        state.fail_files_favorites = true;
        state.fail_files_collections = true;
        state.fail_files_deleted = true;
    }
    core.handle(Command::Collab(CollabCommand::LoadFilesExtras))
        .await;
    let only_err = next(&mut rx).await;
    assert!(
        matches!(only_err, Event::Error(_)),
        "expected only Event::Error when all 3 files extras fail, got {only_err:?}"
    );
    wait_until("all-failed load_files_extras task finished", || {
        core.tasks
            .inner
            .lock()
            .expect("lock tasks")
            .handles
            .is_empty()
    })
    .await;
    assert!(
        rx.try_recv().is_err(),
        "must not emit FilesExtrasLoaded when all 3 endpoints fail"
    );

    core.shutdown().await;
}

#[tokio::test]
async fn pref_write_failure_emits_activity_setting_failed() {
    let fake = FakeBackend::default();
    {
        let mut state = fake.state.lock().expect("lock fake state");
        state.fail_global_notification_pref = Some("not_allowed".into());
        state.fail_user_pref = Some("invalid_pref".into());
    }

    let (store, events, mut rx) = fake_core_parts();
    let mut core = Core::new(
        fake.clone(),
        Arc::clone(&store),
        TeamId::from("T1"),
        events,
        test_media_tx(),
    )
    .await;

    // 1. Global notification pref failure emits ActivitySettingFailed + Error.
    core.handle(Command::Workspace(
        WorkspaceCommand::SetGlobalNotificationPref {
            name: "thread_replies".into(),
            value: "true".into(),
            sync: true,
        },
    ))
    .await;
    let ev1 = next(&mut rx).await;
    let ev2 = next(&mut rx).await;
    assert!(
        matches!(
            ev1,
            Event::ActivitySettingFailed { ref pref, ref error }
                if pref == "thread_replies" && error.contains("not_allowed")
        ),
        "expected ActivitySettingFailed for global notification pref; got {ev1:?}"
    );
    assert!(
        matches!(ev2, Event::Error(ref msg) if msg.contains("not_allowed")),
        "expected Error alongside ActivitySettingFailed; got {ev2:?}"
    );

    // 2. User pref failure emits ActivitySettingFailed + Error.
    core.handle(Command::Workspace(WorkspaceCommand::SetUserPref {
        name: "loud_channels".into(),
        value: "C1".into(),
    }))
    .await;
    let ev3 = next(&mut rx).await;
    let ev4 = next(&mut rx).await;
    assert!(
        matches!(
            ev3,
            Event::ActivitySettingFailed { ref pref, ref error }
                if pref == "loud_channels" && error.contains("invalid_pref")
        ),
        "expected ActivitySettingFailed for user pref; got {ev3:?}"
    );
    assert!(
        matches!(ev4, Event::Error(ref msg) if msg.contains("invalid_pref")),
        "expected Error alongside ActivitySettingFailed; got {ev4:?}"
    );

    core.shutdown().await;
}

#[tokio::test]
async fn offline_edit_delete_and_set_pinned_queue_and_flush_on_reconnect() {
    let fake = FakeBackend::default();
    let (store, events, mut rx) = fake_core_parts();
    let ws = TeamId::from("T1");
    let ch = c1();
    let ts_edit = Ts::from("1700000010.000100");
    let ts_del = Ts::from("1700000011.000100");
    let ts_pin = Ts::from("1700000012.000100");
    let mut core = Core::new(
        fake.clone(),
        Arc::clone(&store),
        ws.clone(),
        events,
        test_media_tx(),
    )
    .await;

    // Go offline.
    core.on_rtm(RtmEvent::State(ConnectionState::Disconnected {
        reason: "offline".into(),
    }))
    .await;
    while rx.try_recv().is_ok() {}

    // Queue EditMessage, DeleteMessage, and SetPinned while offline.
    core.handle(Command::Messaging(MessagingCommand::EditMessage {
        channel: ch.clone(),
        ts: ts_edit.clone(),
        content: MessageContent::plain("updated body"),
    }))
    .await;
    assert!(matches!(next(&mut rx).await, Event::OfflineQueueChanged(1)));

    core.handle(Command::Messaging(MessagingCommand::DeleteMessage {
        channel: ch.clone(),
        ts: ts_del.clone(),
    }))
    .await;
    assert!(matches!(next(&mut rx).await, Event::OfflineQueueChanged(2)));

    core.handle(Command::Messaging(MessagingCommand::SetPinned {
        channel: ch.clone(),
        ts: ts_pin.clone(),
        pinned: true,
    }))
    .await;
    assert!(matches!(next(&mut rx).await, Event::OfflineQueueChanged(3)));

    // Verify all 3 mutations are persisted in SQLite and none hit the backend while offline.
    {
        let rows = store
            .lock()
            .expect("store lock")
            .list_offline(&ws)
            .expect("list offline");
        assert_eq!(rows.len(), 3);
        let st = fake.state.lock().expect("fake state");
        assert!(st.edit_calls.is_empty());
        assert!(st.delete_calls.is_empty());
        assert!(st.pin_calls.is_empty());
    }

    // Reconnect and wait for all 3 queued mutations to flush cleanly.
    core.on_rtm(RtmEvent::State(ConnectionState::Connected {
        fast_reconnect: false,
    }))
    .await;
    wait_until("offline edit/delete/pin flushed", || {
        store
            .lock()
            .expect("store lock")
            .list_offline(&ws)
            .expect("list offline")
            .is_empty()
            && fake.state.lock().expect("fake state").pin_calls.len() == 1
    })
    .await;

    {
        let st = fake.state.lock().expect("fake state");
        assert_eq!(
            st.edit_calls,
            vec![(
                ch.clone(),
                ts_edit.clone(),
                MessageContent::plain("updated body"),
            )]
        );
        assert_eq!(st.delete_calls, vec![(ch.clone(), ts_del.clone())]);
        assert_eq!(st.pin_calls, vec![(ch.clone(), ts_pin.clone(), true)]);
    }

    core.shutdown().await;
}

#[tokio::test]
async fn online_mark_read_and_mark_unread_park_transient_errors_and_reject_permanent_errors() {
    let fake = FakeBackend::default();
    let (store, events, mut rx) = fake_core_parts();
    let ws = TeamId::from("T1");
    let ch = c1();
    let ts_read = Ts::from("1700000100.000100");
    let ts_unread = Ts::from("1700000050.000100");
    let mut core = Core::new(
        fake.clone(),
        Arc::clone(&store),
        ws.clone(),
        events,
        test_media_tx(),
    )
    .await;

    // 1. Transient HTTP 503 on online MarkRead parks MarkRead in offline_queue.
    fake.state.lock().expect("fake state").mark_read_error =
        Some(FakeSendError::Status(503, "service unavailable"));
    core.handle(Command::Messaging(MessagingCommand::MarkRead {
        channel: ch.clone(),
        ts: ts_read.clone(),
    }))
    .await;
    assert!(
        matches!(next(&mut rx).await, Event::OfflineQueueChanged(1)),
        "transient 503 on online MarkRead must emit OfflineQueueChanged(1)"
    );
    {
        let rows = store
            .lock()
            .expect("store lock")
            .list_offline(&ws)
            .expect("list offline");
        assert_eq!(rows.len(), 1);
        let queued: super::QueuedMutation =
            serde_json::from_str(&rows[0].1).expect("decode queued MarkRead");
        assert!(matches!(
            queued,
            super::QueuedMutation::MarkRead { ref channel, ref ts }
                if *channel == ch && *ts == ts_read
        ));
    }

    // 2. Transient 429 on online MarkUnread replaces the channel's marker with MarkUnread.
    fake.state.lock().expect("fake state").mark_read_error = Some(FakeSendError::RateLimited(2));
    core.handle(Command::Messaging(MessagingCommand::MarkUnread {
        channel: ch.clone(),
        ts: ts_unread.clone(),
    }))
    .await;
    assert!(
        matches!(next(&mut rx).await, Event::OfflineQueueChanged(1)),
        "transient 429 on online MarkUnread must replace marker and emit OfflineQueueChanged(1)"
    );
    {
        let rows = store
            .lock()
            .expect("store lock")
            .list_offline(&ws)
            .expect("list offline");
        assert_eq!(rows.len(), 1);
        let queued: super::QueuedMutation =
            serde_json::from_str(&rows[0].1).expect("decode queued MarkUnread");
        assert!(matches!(
            queued,
            super::QueuedMutation::MarkUnread { ref channel, ref ts }
                if *channel == ch && *ts == ts_unread
        ));
    }

    // 3. Reconnect with healthy backend flushes the parked MarkUnread and clears offline_queue.
    {
        let mut st = fake.state.lock().expect("fake state");
        st.mark_read_error = None;
        st.mark_read_ok = true;
        st.mark_calls.clear();
    }
    core.on_rtm(RtmEvent::State(ConnectionState::Connected {
        fast_reconnect: false,
    }))
    .await;
    wait_until("parked MarkUnread flushed on reconnect", || {
        store
            .lock()
            .expect("store lock")
            .list_offline(&ws)
            .expect("list offline")
            .is_empty()
            && !fake.state.lock().expect("fake state").mark_calls.is_empty()
    })
    .await;
    assert_eq!(
        fake.state.lock().expect("fake state").mark_calls,
        vec![(ch.clone(), ts_unread.clone())]
    );
    while rx.try_recv().is_ok() {}

    // 4. Permanent Slack error (`channel_not_found`) must NOT enqueue into offline_queue.
    fake.state.lock().expect("fake state").mark_read_error =
        Some(FakeSendError::Slack("channel_not_found"));
    core.handle(Command::Messaging(MessagingCommand::MarkRead {
        channel: ch.clone(),
        ts: Ts::from("1700000200.000100"),
    }))
    .await;
    let ev = next(&mut rx).await;
    assert!(
        matches!(ev, Event::Error(ref msg) if msg.contains("channel_not_found")),
        "permanent mark_read error must emit Event::Error; got {ev:?}"
    );
    assert!(
        store
            .lock()
            .expect("store lock")
            .list_offline(&ws)
            .expect("list offline")
            .is_empty(),
        "permanent channel_not_found must not be persisted in offline_queue"
    );

    // 5. AuthExpired must emit Event::AuthExpired and must NOT enqueue into offline_queue.
    fake.state.lock().expect("fake state").mark_read_error =
        Some(FakeSendError::AuthExpired("invalid_auth"));
    core.handle(Command::Messaging(MessagingCommand::MarkUnread {
        channel: ch.clone(),
        ts: Ts::from("1700000010.000100"),
    }))
    .await;
    let ev = next(&mut rx).await;
    assert!(
        matches!(ev, Event::AuthExpired(ref code) if code == "invalid_auth"),
        "AuthExpired mark_unread error must emit Event::AuthExpired; got {ev:?}"
    );
    assert!(
        store
            .lock()
            .expect("store lock")
            .list_offline(&ws)
            .expect("list offline")
            .is_empty(),
        "AuthExpired must not be persisted in offline_queue"
    );

    core.shutdown().await;
}

#[tokio::test]
async fn upload_files_forwards_thread_broadcast_and_posts_staged_attachments() {
    let fake = FakeBackend::default();
    let (store, events, _rx) = fake_core_parts();
    let mut core = Core::new(
        fake.clone(),
        Arc::clone(&store),
        TeamId::from("T1"),
        events,
        test_media_tx(),
    )
    .await;

    let ch = c1();
    let root = Ts::from("1700000001.000100");
    let gif = crate::types::Attachment {
        fallback: Some("party gif".into()),
        image_url: Some("https://media.giphy.com/media/123/giphy.gif".into()),
        ..Default::default()
    };
    let mut content = MessageContent::plain("check this out");
    content.attachments.push(gif.clone());

    core.handle(Command::Collab(CollabCommand::UploadFiles {
        channel: ch.clone(),
        thread_ts: Some(root.clone()),
        broadcast: true,
        content: Some(content),
        files: vec![api::UploadFile {
            filename: "shot.png".into(),
            bytes: b"png-bytes".to_vec().into(),
        }],
    }))
    .await;

    wait_until("upload + staged attachment follow-up completed", || {
        let st = fake.state.lock().expect("fake state");
        st.upload_calls.len() == 1 && st.posted_attachments.len() == 1
    })
    .await;

    {
        let st = fake.state.lock().expect("fake state");
        assert_eq!(
            st.upload_calls,
            vec![(
                ch.clone(),
                Some(root.clone()),
                true,
                Some(MessageContent::plain("check this out")),
                vec!["shot.png".to_owned()],
            )]
        );
        assert_eq!(
            st.posted_attachments,
            vec![(ch.clone(), Some(root.clone()), true, vec![gif])]
        );
    }

    core.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn online_parked_edit_and_mark_read_auto_retry_without_reconnect() {
    let fake = FakeBackend::default();
    let (store, events, mut rx) = fake_core_parts();
    let ws = TeamId::from("T1");
    let ch = c1();
    let ts_edit = Ts::from("1700000101.000100");
    let ts_read = Ts::from("1700000200.000100");
    let mut core = Core::new(
        fake.clone(),
        Arc::clone(&store),
        ws.clone(),
        events,
        test_media_tx(),
    )
    .await;

    // Enter RTM Connected state once; subsequent transient failures happen while staying connected.
    core.on_rtm(RtmEvent::State(ConnectionState::Connected {
        fast_reconnect: false,
    }))
    .await;
    while rx.try_recv().is_ok() {}

    {
        let mut st = fake.state.lock().expect("fake state");
        st.mark_read_ok = true;
        st.edit_message_error = Some(FakeSendError::Status(503, "service unavailable"));
        st.mark_read_error = Some(FakeSendError::Status(503, "service unavailable"));
    }

    core.handle(Command::Messaging(MessagingCommand::EditMessage {
        channel: ch.clone(),
        ts: ts_edit.clone(),
        content: MessageContent::plain("auto-retried edit"),
    }))
    .await;
    wait_until("transient EditMessage parked in offline_queue", || {
        store
            .lock()
            .expect("store lock")
            .list_offline(&ws)
            .expect("list offline")
            .len()
            == 1
    })
    .await;

    core.handle(Command::Messaging(MessagingCommand::MarkRead {
        channel: ch.clone(),
        ts: ts_read.clone(),
    }))
    .await;
    wait_until("transient MarkRead parked in offline_queue", || {
        store
            .lock()
            .expect("store lock")
            .list_offline(&ws)
            .expect("list offline")
            .len()
            == 2
            && core.offline_retry.has_pending()
    })
    .await;
    while rx.try_recv().is_ok() {}

    // Backend recovers while RTM stays Connected — NO reconnect event is injected.
    {
        let mut st = fake.state.lock().expect("fake state");
        st.edit_message_error = None;
        st.mark_read_error = None;
        st.mark_calls.clear();
    }

    // Advance mocked clock past the initial 2s backoff delay.
    tokio::time::advance(Duration::from_secs(3)).await;
    tokio::task::yield_now().await;

    let mut saw_zero = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while tokio::time::Instant::now() < deadline {
        if let Ok(Some(Event::OfflineQueueChanged(0))) =
            tokio::time::timeout(Duration::from_millis(200), rx.next()).await
        {
            saw_zero = true;
            break;
        }
    }
    assert!(
        saw_zero,
        "automatic online retry must drain parked offline_queue mutations and emit OfflineQueueChanged(0)"
    );
    drop(core.offline_flush_lock.lock().await);

    assert!(
        store
            .lock()
            .expect("store lock")
            .list_offline(&ws)
            .expect("list offline")
            .is_empty(),
        "offline_queue must be empty after automatic retry"
    );
    {
        let st = fake.state.lock().expect("fake state");
        assert_eq!(
            st.edit_calls,
            vec![(
                ch.clone(),
                ts_edit.clone(),
                MessageContent::plain("auto-retried edit"),
            )]
        );
        assert_eq!(st.mark_calls, vec![(ch, ts_read)]);
    }

    core.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn online_parked_offline_queue_backs_off_and_stops_on_max_retries_or_auth_expired() {
    let fake = FakeBackend::default();
    let (store, events, mut rx) = fake_core_parts();
    let ws = TeamId::from("T1");
    let ch = c1();
    let ts1 = Ts::from("1700000100.000100");
    let ts2 = Ts::from("1700000200.000100");
    let mut core = Core::new(
        fake.clone(),
        Arc::clone(&store),
        ws.clone(),
        events,
        test_media_tx(),
    )
    .await;

    core.on_rtm(RtmEvent::State(ConnectionState::Connected {
        fast_reconnect: false,
    }))
    .await;
    while rx.try_recv().is_ok() {}

    // Case 1: persistent 503 exercises bounded backoff (2s, 5s, 15s, 30s) and stops after 4 retries.
    {
        let mut st = fake.state.lock().expect("fake state");
        st.mark_read_ok = true;
        st.mark_read_error = Some(FakeSendError::Status(503, "still down"));
    }
    core.handle(Command::Messaging(MessagingCommand::MarkRead {
        channel: ch.clone(),
        ts: ts1.clone(),
    }))
    .await;
    wait_until("initial MarkRead parked", || {
        fake.state.lock().expect("fake state").mark_calls.len() == 1
            && store
                .lock()
                .expect("store lock")
                .list_offline(&ws)
                .expect("list offline")
                .len()
                == 1
            && core.offline_retry.has_pending()
    })
    .await;
    while rx.try_recv().is_ok() {}

    for (retry_idx, delay_secs) in [2u64, 5, 15, 30].into_iter().enumerate() {
        let expected_calls = retry_idx + 2;
        tokio::time::advance(Duration::from_secs(delay_secs) + Duration::from_millis(200)).await;
        tokio::task::yield_now().await;
        wait_until("scheduled offline_queue retry attempted", || {
            fake.state.lock().expect("fake state").mark_calls.len() == expected_calls
        })
        .await;
        drop(core.offline_flush_lock.lock().await);
        let expect_next_timer = retry_idx < 3;
        wait_until("offline_retry pending timer settled", || {
            core.offline_retry.has_pending() == expect_next_timer
        })
        .await;
    }

    // Final retry exhaustion must surface OfflineMutationFailed so the user can retry/discard.
    let mut saw_failed = false;
    while let Ok(ev) = rx.try_recv() {
        if matches!(ev, Event::OfflineMutationFailed(_)) {
            saw_failed = true;
        }
    }
    assert!(
        saw_failed,
        "exhausting bounded offline_queue auto-retries must emit Event::OfflineMutationFailed"
    );

    // Advancing well past the ceiling must NOT trigger any further retries.
    tokio::time::advance(Duration::from_secs(120)).await;
    tokio::task::yield_now().await;
    assert_eq!(
        fake.state.lock().expect("fake state").mark_calls.len(),
        5,
        "auto-retry must stop after max retries (1 initial + 4 bounded retries)"
    );

    // Case 2: AuthExpired during an automatic retry halts retries immediately.
    {
        let mut st = fake.state.lock().expect("fake state");
        st.mark_calls.clear();
        st.mark_read_error = Some(FakeSendError::Status(503, "blip"));
    }
    core.handle(Command::Messaging(MessagingCommand::MarkRead {
        channel: ch.clone(),
        ts: ts2.clone(),
    }))
    .await;
    wait_until("second MarkRead parked and restarted retry budget", || {
        fake.state.lock().expect("fake state").mark_calls.len() == 1
            && core.offline_retry.has_pending()
    })
    .await;
    while rx.try_recv().is_ok() {}

    fake.state.lock().expect("fake state").mark_read_error =
        Some(FakeSendError::AuthExpired("token_revoked"));
    tokio::time::advance(Duration::from_secs(3)).await;
    tokio::task::yield_now().await;
    wait_until("retry hit AuthExpired", || {
        fake.state.lock().expect("fake state").mark_calls.len() == 2
            && !core.offline_retry.has_pending()
    })
    .await;
    drop(core.offline_flush_lock.lock().await);

    let mut saw_auth_expired = false;
    while let Ok(ev) = rx.try_recv() {
        if matches!(ev, Event::AuthExpired(ref code) if code == "token_revoked") {
            saw_auth_expired = true;
        }
    }
    assert!(
        saw_auth_expired,
        "AuthExpired during offline_queue auto-retry must emit Event::AuthExpired"
    );

    tokio::time::advance(Duration::from_secs(120)).await;
    tokio::task::yield_now().await;
    assert_eq!(
        fake.state.lock().expect("fake state").mark_calls.len(),
        2,
        "AuthExpired must halt further offline_queue auto-retries"
    );

    core.shutdown().await;
}

#[tokio::test]
async fn stale_clobber_prevention_prunes_superseded_edit_pin_and_delete_mutations() {
    let fake = FakeBackend::default();
    let (store, events, mut rx) = fake_core_parts();
    let ws = TeamId::from("T1");
    let ch = c1();
    let ts_edit = Ts::from("1700000100.000100");
    let ts_del = Ts::from("1700000200.000100");
    let ts_pin = Ts::from("1700000300.000100");
    let ts_offline = Ts::from("1700000400.000100");
    let mut core = Core::new(
        fake.clone(),
        Arc::clone(&store),
        ws.clone(),
        events,
        test_media_tx(),
    )
    .await;

    // 1. Online Edit "v1" fails transiently (parked) -> online Edit "v2" succeeds ->
    //    reconnect/flush must NOT replay "v1" to clobber "v2".
    fake.state.lock().expect("fake state").edit_message_error =
        Some(FakeSendError::Status(503, "upstream"));
    core.handle(Command::Messaging(MessagingCommand::EditMessage {
        channel: ch.clone(),
        ts: ts_edit.clone(),
        content: MessageContent::plain("v1"),
    }))
    .await;
    assert_eq!(next(&mut rx).await, Event::OfflineQueueChanged(1));
    assert_eq!(
        store
            .lock()
            .expect("store lock")
            .list_offline(&ws)
            .expect("list offline")
            .len(),
        1
    );

    fake.state.lock().expect("fake state").edit_message_error = None;
    core.handle(Command::Messaging(MessagingCommand::EditMessage {
        channel: ch.clone(),
        ts: ts_edit.clone(),
        content: MessageContent::plain("v2"),
    }))
    .await;
    assert_eq!(next(&mut rx).await, Event::OfflineQueueChanged(0));
    assert!(
        store
            .lock()
            .expect("store lock")
            .list_offline(&ws)
            .expect("list offline")
            .is_empty(),
        "successful online Edit v2 must prune parked Edit v1"
    );

    core.on_rtm(RtmEvent::State(ConnectionState::Connected {
        fast_reconnect: false,
    }))
    .await;
    wait_until("reconnect tasks settled", || core.tasks.active_count() == 0).await;
    assert_eq!(
        fake.state.lock().expect("fake state").edit_calls,
        vec![(ch.clone(), ts_edit.clone(), MessageContent::plain("v2"))],
        "reconnect must NOT replay stale parked Edit v1 after online Edit v2 succeeded"
    );
    while rx.try_recv().is_ok() {}

    // 2. Parked EditMessage + SetPinned for ts_del are both pruned when online DeleteMessage succeeds.
    {
        let mut st = fake.state.lock().expect("fake state");
        st.edit_calls.clear();
        st.pin_calls.clear();
        st.delete_calls.clear();
        st.edit_message_error = Some(FakeSendError::Status(503, "upstream"));
        st.pin_error = Some(FakeSendError::Status(503, "upstream"));
    }
    core.handle(Command::Messaging(MessagingCommand::EditMessage {
        channel: ch.clone(),
        ts: ts_del.clone(),
        content: MessageContent::plain("stale edit before delete"),
    }))
    .await;
    assert_eq!(next(&mut rx).await, Event::OfflineQueueChanged(1));
    core.handle(Command::Messaging(MessagingCommand::SetPinned {
        channel: ch.clone(),
        ts: ts_del.clone(),
        pinned: true,
    }))
    .await;
    assert_eq!(next(&mut rx).await, Event::OfflineQueueChanged(2));

    {
        let mut st = fake.state.lock().expect("fake state");
        st.edit_message_error = None;
        st.pin_error = None;
    }
    core.handle(Command::Messaging(MessagingCommand::DeleteMessage {
        channel: ch.clone(),
        ts: ts_del.clone(),
    }))
    .await;
    assert_eq!(next(&mut rx).await, Event::OfflineQueueChanged(0));
    assert!(
        store
            .lock()
            .expect("store lock")
            .list_offline(&ws)
            .expect("list offline")
            .is_empty(),
        "successful online DeleteMessage must prune parked EditMessage and SetPinned"
    );

    core.on_rtm(RtmEvent::State(ConnectionState::Connected {
        fast_reconnect: false,
    }))
    .await;
    wait_until("reconnect after delete settled", || {
        core.tasks.active_count() == 0
    })
    .await;
    {
        let st = fake.state.lock().expect("fake state");
        assert!(
            st.edit_calls.is_empty(),
            "pruned EditMessage must not replay after DeleteMessage"
        );
        assert!(
            st.pin_calls.is_empty(),
            "pruned SetPinned must not replay after DeleteMessage"
        );
        assert_eq!(st.delete_calls, vec![(ch.clone(), ts_del.clone())]);
    }
    while rx.try_recv().is_ok() {}

    // 3. Parked SetPinned(true) is pruned when online SetPinned(false) succeeds.
    fake.state.lock().expect("fake state").pin_error = Some(FakeSendError::Status(503, "upstream"));
    core.handle(Command::Messaging(MessagingCommand::SetPinned {
        channel: ch.clone(),
        ts: ts_pin.clone(),
        pinned: true,
    }))
    .await;
    assert_eq!(next(&mut rx).await, Event::OfflineQueueChanged(1));

    fake.state.lock().expect("fake state").pin_error = None;
    core.handle(Command::Messaging(MessagingCommand::SetPinned {
        channel: ch.clone(),
        ts: ts_pin.clone(),
        pinned: false,
    }))
    .await;
    let mut saw_zero = false;
    let mut saw_pins = false;
    while !(saw_zero && saw_pins) {
        match next(&mut rx).await {
            Event::OfflineQueueChanged(0) => saw_zero = true,
            Event::PinsLoaded { .. } => saw_pins = true,
            _ => {}
        }
    }
    assert!(
        store
            .lock()
            .expect("store lock")
            .list_offline(&ws)
            .expect("list offline")
            .is_empty()
    );
    core.on_rtm(RtmEvent::State(ConnectionState::Connected {
        fast_reconnect: false,
    }))
    .await;
    wait_until("reconnect after unpin settled", || {
        core.tasks.active_count() == 0
    })
    .await;
    assert_eq!(
        fake.state.lock().expect("fake state").pin_calls,
        vec![(ch.clone(), ts_pin, false)],
        "reconnect must not replay stale SetPinned(true) after online SetPinned(false) succeeded"
    );
    while rx.try_recv().is_ok() {}

    // 4. Offline coalescing: Edit v1 -> Edit v2 -> Pin -> Delete leaves ONLY DeleteMessage.
    {
        let mut st = fake.state.lock().expect("fake state");
        st.edit_calls.clear();
        st.pin_calls.clear();
        st.delete_calls.clear();
    }
    core.on_rtm(RtmEvent::State(ConnectionState::Disconnected {
        reason: "offline".into(),
    }))
    .await;
    while rx.try_recv().is_ok() {}

    core.handle(Command::Messaging(MessagingCommand::EditMessage {
        channel: ch.clone(),
        ts: ts_offline.clone(),
        content: MessageContent::plain("offline v1"),
    }))
    .await;
    assert_eq!(next(&mut rx).await, Event::OfflineQueueChanged(1));

    core.handle(Command::Messaging(MessagingCommand::EditMessage {
        channel: ch.clone(),
        ts: ts_offline.clone(),
        content: MessageContent::plain("offline v2"),
    }))
    .await;
    assert_eq!(next(&mut rx).await, Event::OfflineQueueChanged(1));

    core.handle(Command::Messaging(MessagingCommand::SetPinned {
        channel: ch.clone(),
        ts: ts_offline.clone(),
        pinned: true,
    }))
    .await;
    assert_eq!(next(&mut rx).await, Event::OfflineQueueChanged(2));

    core.handle(Command::Messaging(MessagingCommand::DeleteMessage {
        channel: ch.clone(),
        ts: ts_offline.clone(),
    }))
    .await;
    assert_eq!(next(&mut rx).await, Event::OfflineQueueChanged(1));

    core.on_rtm(RtmEvent::State(ConnectionState::Connected {
        fast_reconnect: false,
    }))
    .await;
    wait_until("offline delete flushed", || {
        store
            .lock()
            .expect("store lock")
            .list_offline(&ws)
            .expect("list offline")
            .is_empty()
            && fake.state.lock().expect("fake state").delete_calls.len() == 1
    })
    .await;
    {
        let st = fake.state.lock().expect("fake state");
        assert!(st.edit_calls.is_empty());
        assert!(st.pin_calls.is_empty());
        assert_eq!(st.delete_calls, vec![(ch, ts_offline)]);
    }

    core.shutdown().await;
}

#[tokio::test]
async fn retry_offline_mutation_while_offline_emits_persisted_sqlite_count() {
    let fake = FakeBackend::default();
    let (store, events, mut rx) = fake_core_parts();
    let ws = TeamId::from("T1");
    let ch = c1();
    let mut core = Core::new(
        fake.clone(),
        Arc::clone(&store),
        ws.clone(),
        events,
        test_media_tx(),
    )
    .await;

    // Seed two stranded persisted mutations in SQLite while `core.offline_queue` is empty.
    let (id1, _id2) = {
        let mut s = store.lock().expect("store lock");
        let p1 = serde_json::to_string(&super::QueuedMutation::MarkRead {
            channel: ch.clone(),
            ts: Ts::from("1700000010.000100"),
        })
        .expect("encode p1");
        let p2 = serde_json::to_string(&super::QueuedMutation::MarkRead {
            channel: ChannelId::from("C2"),
            ts: Ts::from("1700000020.000100"),
        })
        .expect("encode p2");
        (
            s.enqueue_offline(&ws, &p1).expect("enqueue p1"),
            s.enqueue_offline(&ws, &p2).expect("enqueue p2"),
        )
    };
    assert!(core.offline_queue.is_empty());

    core.on_rtm(RtmEvent::State(ConnectionState::Disconnected {
        reason: "offline".into(),
    }))
    .await;
    while rx.try_recv().is_ok() {}

    core.handle(Command::Messaging(MessagingCommand::RetryOfflineMutation(
        id1,
    )))
    .await;
    assert_eq!(
        next(&mut rx).await,
        Event::OfflineQueueChanged(2),
        "retrying one stranded offline mutation while offline must emit persisted SQLite count (2), not in-memory len (1)"
    );

    core.shutdown().await;
}
