//! The blocking [`Store`]. Drive it from a dedicated thread or `spawn_blocking`.

mod archive;
mod bots;
mod catchup;
mod file_transcripts;
mod maintenance;
mod memberships;
mod messages;
mod offline;
mod outbox;
mod search;
#[cfg(test)]
mod tests;
mod transcripts;

pub use archive::{ConversationSummary, DigestChannel, UserSummary};
pub use catchup::RecentFileTranscript;
pub use file_transcripts::{
    StoredFileTranscript, WorkspaceFileTranscript, extract_inline_file_body,
    extract_inline_file_transcript,
};
pub use maintenance::{IntegrityMode, IntegrityReport, StoreFileInfo};
pub use messages::HistoryFloorState;
pub use outbox::{NewOutboxItem, OutboxItem, OutboxKind, OutboxStatus};
pub use search::WorkspaceStoredMessage;
#[cfg(test)]
pub use transcripts::WorkspaceHuddleTranscriptSegment;
pub use transcripts::{
    HuddleTranscriptSegment, HuddleTranscriptSession, NewHuddleTranscriptSegment,
};

pub(crate) use messages::decode_json_value;

use std::collections::{HashMap, HashSet};
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
#[cfg(test)]
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use flate2::Compression;
use flate2::read::ZlibDecoder;
use flate2::write::ZlibEncoder;
use rusqlite::types::{Value as SqlValue, ValueRef};
use rusqlite::{
    Connection, ErrorCode, OpenFlags, OptionalExtension, Transaction, TransactionBehavior, params,
    params_from_iter,
};

use crate::query::{Has, SearchQuery};
use crate::types::time::now_epoch_secs;
use crate::types::{
    BotId, BotProfile, ChannelId, ChannelSection, Conversation, ConversationKind, Message,
    MessageSubtype, Team, TeamId, Ts, User, UserId,
};
use crate::{Result, StoreError, schema};

/// How long a connection waits on another connection's lock before failing with `SQLITE_BUSY`.
pub(crate) const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// Switches `conn` to WAL mode. Switching a rollback-journal file (e.g. a brand-new one) reads the
/// header and then takes a write lock; if another connection already holds RESERVED, SQLite
/// answers `SQLITE_BUSY` at once (deadlock avoidance) instead of calling the busy handler, so
/// retry until [`BUSY_TIMEOUT`] runs out.
pub(crate) fn enable_wal(conn: &Connection) -> Result<()> {
    let deadline = Instant::now() + BUSY_TIMEOUT;
    loop {
        match conn.pragma_update_and_check(None, "journal_mode", "WAL", |_| Ok(())) {
            Err(err)
                if err.sqlite_error_code() == Some(ErrorCode::DatabaseBusy)
                    && Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(5));
            }
            result => return Ok(result?),
        }
    }
}

fn is_sqlite_uri_or_memory(path: &Path) -> bool {
    path.to_str()
        .is_some_and(|s| s == ":memory:" || s.starts_with("file:"))
}

/// `db` with `suffix` appended to its file name (`T1.sqlite` + `-wal` -> `T1.sqlite-wal`).
pub(crate) fn sidecar_path(db: &Path, suffix: &str) -> PathBuf {
    let mut raw = db.as_os_str().to_owned();
    raw.push(suffix);
    PathBuf::from(raw)
}

/// Creates missing parent directories of `path` with owner-only (`0700`) permissions on Unix.
/// Existing directories (including shared system dirs like `/tmp`) are left untouched, and
/// SQLite URIs / `:memory:` paths are skipped.
pub(crate) fn ensure_private_parent_dir(path: &Path) -> std::io::Result<()> {
    if is_sqlite_uri_or_memory(path) {
        return Ok(());
    }
    let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) else {
        return Ok(());
    };
    if parent.exists() {
        return Ok(());
    }
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        builder.mode(0o700);
    }
    builder.create(parent)
}

/// Pre-creates a brand-new SQLite file with owner-only (`0600`) permissions on Unix so it is
/// never momentarily world-readable before `set_private_db_permissions` runs. Existing files,
/// directories, symlinks, SQLite URIs, and `:memory:` paths are left untouched.
#[cfg(unix)]
pub(crate) fn precreate_private_db_file(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt as _;
    if is_sqlite_uri_or_memory(path) {
        return Ok(());
    }
    match std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(path)
    {
        Ok(_) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(err) => Err(err),
    }
}

#[cfg(not(unix))]
pub(crate) fn precreate_private_db_file(_path: &Path) -> std::io::Result<()> {
    Ok(())
}

/// Locks a single file down to owner-only (`0600`) permissions on Unix.
pub(crate) fn set_private_file_permissions(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Ok(())
    }
}

/// Locks a SQLite database file and any existing `-wal` / `-shm` sidecars down to owner-only
/// (`0600`) permissions on Unix. Missing sidecars (`ErrorKind::NotFound`) are ignored.
pub(crate) fn set_private_db_permissions(db_path: &Path) -> std::io::Result<()> {
    set_private_file_permissions(db_path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        for suffix in ["-wal", "-shm"] {
            let sidecar = sidecar_path(db_path, suffix);
            match std::fs::set_permissions(&sidecar, std::fs::Permissions::from_mode(0o600)) {
                Ok(()) => {}
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => return Err(err),
            }
        }
    }
    Ok(())
}

/// A message as the store currently renders it.
#[derive(Debug, Clone, PartialEq)]
pub struct StoredMessage {
    pub channel: ChannelId,
    /// Latest revision. For a deleted message this is the last content seen before deletion.
    pub message: Message,
    /// Slack deleted the message; render a tombstone (the content is kept locally).
    pub deleted: bool,
}

/// Human and app members of a conversation, as Slack's header counts them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct MemberCounts {
    /// Human members: neither bots nor deactivated people (and not `USLACKBOT`). A member
    /// with no stored profile counts as a human whose identity is merely unknown.
    pub humans: u32,
    /// App/bot members that are still active (not deactivated, not `USLACKBOT`).
    pub apps: u32,
}

/// Resolved target of one workspace `custom_emoji` row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CustomEmoji {
    /// Image URL (stored directly, or reached by following custom-emoji aliases).
    Image(String),
    /// Standard emoji shortcode reached when an `alias:<name>` chain leaves the custom table.
    Alias(String),
}

/// One entry of a message's append-only revision log.
#[derive(Debug, Clone, PartialEq)]
pub struct Revision {
    /// `""` for the original post, `edited.ts` for an edit, the deletion event ts for a tombstone.
    pub edit_ts: String,
    pub deleted: bool,
    pub message: Message,
}

/// Summary metrics for the local SQLite database (`Preferences -> Advanced -> Local storage`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StoreStats {
    pub messages: u64,
    pub revisions: u64,
    pub conversations: u64,
    pub users: u64,
    pub offline_queued: u64,
    pub page_count: u64,
    pub page_size: u64,
}

impl StoreStats {
    /// Total allocated SQLite database bytes (`page_count * page_size`).
    pub fn db_bytes(&self) -> u64 {
        self.page_count.saturating_mul(self.page_size)
    }
}

/// Detailed per-table row counts and largest channels for `slackless stats --breakdown`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StorageBreakdown {
    pub tables: Vec<(String, u64)>,
    pub top_channels: Vec<(String, Option<String>, u64)>,
}

impl Drop for Store {
    fn drop(&mut self) {
        if !self.read_only {
            let _ = self.conn.execute_batch("PRAGMA optimize;");
        }
    }
}

/// Monotonic revision bumped whenever message, transcript, or conversation rows are mutated in
/// any [`Store`] instance; the test probe behind [`Store::message_revision`].
#[cfg(test)]
static MESSAGE_REVISION: AtomicU64 = AtomicU64::new(1);

/// Durable local-first message store; the rendering source of truth.
pub struct Store {
    pub(crate) conn: Connection,
    read_only: bool,
    /// Per-handle revision, read only by the test probe [`Store::local_message_revision`].
    #[cfg(test)]
    local_revision: AtomicU64,
}

impl Store {
    /// Current global monotonic mutation revision (O(1) atomic read, zero SQLite I/O); a
    /// test probe, since nothing outside the store's tests reads it.
    #[cfg(test)]
    pub fn message_revision() -> u64 {
        MESSAGE_REVISION.load(Ordering::Acquire)
    }

    /// Monotonic mutation revision scoped to this [`Store`] handle alone, so concurrent stores
    /// (and parallel tests) can observe exact local bumps without cross-store interference.
    #[cfg(test)]
    pub fn local_message_revision(&self) -> u64 {
        self.local_revision.load(Ordering::Acquire)
    }

    #[inline]
    pub(super) fn bump_message_revision(&self) {
        #[cfg(test)]
        {
            self.local_revision.fetch_add(1, Ordering::Release);
            MESSAGE_REVISION.fetch_add(1, Ordering::Release);
        }
    }

    /// Rejects mutations on handles opened via [`Store::open_read_only`].
    #[inline]
    pub(super) fn ensure_writable(&self) -> Result<()> {
        if self.read_only {
            return Err(StoreError::ReadOnly);
        }
        Ok(())
    }

    /// Runs `f` inside a `DEFERRED` read transaction so multi-query reads observe a single
    /// consistent WAL snapshot.
    pub(super) fn with_read_tx<T>(
        &self,
        f: impl FnOnce(&Transaction<'_>) -> Result<T>,
    ) -> Result<T> {
        let tx = self.conn.unchecked_transaction()?;
        let out = f(&tx)?;
        tx.commit()?;
        Ok(out)
    }

    /// Opens (creating if needed) the database at `path` and migrates it.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        ensure_private_parent_dir(path)?;
        precreate_private_db_file(path)?;
        // `Store` is `!Sync` and always externally synchronized, so disable SQLite's internal
        // per-statement mutex to avoid double locking.
        let flags = OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_CREATE
            | OpenFlags::SQLITE_OPEN_URI
            | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let conn = Connection::open_with_flags(path, flags)?;
        let db_path = conn.path().filter(|p| !p.is_empty()).map(PathBuf::from);
        if let Some(db_path) = db_path.as_deref() {
            set_private_db_permissions(db_path)?;
        }
        // Configure busy_timeout BEFORE any PRAGMA that requires a database lock (such as
        // `journal_mode = WAL`) so concurrent CLI/GUI opens wait instead of failing with SQLITE_BUSY;
        // `enable_wal` retries the one switch the busy handler cannot cover.
        conn.busy_timeout(BUSY_TIMEOUT)?;
        enable_wal(&conn)?;
        if let Some(db_path) = db_path.as_deref() {
            set_private_db_permissions(db_path)?;
        }
        let _ = conn.execute_batch(
            "PRAGMA synchronous = NORMAL;
             PRAGMA temp_store = MEMORY;
             PRAGMA cache_size = -4000;
             PRAGMA mmap_size = 16777216;",
        );
        let store = Self::init(conn)?;
        if let Some(db_path) = db_path.as_deref() {
            set_private_db_permissions(db_path)?;
        }
        Ok(store)
    }

    /// Opens an existing archive for reading: read-only when possible, falling back to read-write
    /// when an existing database needs schema migration or WAL `-shm` recovery. Never creates a
    /// new database file on missing paths and never bypasses [`StoreError::FutureSchema`].
    pub fn open_for_reading(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        match Self::open_read_only(path) {
            Ok(store) => Ok(store),
            Err(StoreError::OutdatedSchema { found, .. }) if found > 0 => Self::open(path),
            Err(StoreError::Sqlite(_)) if path.exists() => Self::open(path),
            Err(err) => Err(err),
        }
    }

    /// Opens a read-only WAL connection to an existing database at `path`, allowing UI reads to
    /// run concurrently with background write transactions without waiting on the writer mutex.
    pub fn open_read_only(path: impl AsRef<Path>) -> Result<Self> {
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let conn = Connection::open_with_flags(path, flags)?;
        conn.busy_timeout(BUSY_TIMEOUT)?;
        let _ = conn.execute_batch(
            "PRAGMA query_only = ON;
             PRAGMA temp_store = MEMORY;
             PRAGMA cache_size = -2000;
             PRAGMA mmap_size = 8388608;",
        );
        // Probe header/schema readability eagerly so WAL-without-shm databases fail here instead
        // of returning a broken handle, and refuse databases whose schema version mismatches.
        let found = schema::schema_version(&conn)?;
        if found > schema::SCHEMA_VERSION {
            return Err(StoreError::FutureSchema {
                found,
                supported: schema::SCHEMA_VERSION,
            });
        }
        if found < schema::SCHEMA_VERSION {
            return Err(StoreError::OutdatedSchema {
                found,
                required: schema::SCHEMA_VERSION,
            });
        }
        Ok(Self {
            conn,
            read_only: true,
            #[cfg(test)]
            local_revision: AtomicU64::new(0),
        })
    }

    /// A fresh in-memory store (tests, ephemeral sessions).
    pub fn open_in_memory() -> Result<Self> {
        let flags = OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_CREATE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let conn = Connection::open_in_memory_with_flags(flags)?;
        let _ = conn.execute_batch("PRAGMA temp_store = MEMORY; PRAGMA cache_size = -8000;");
        Self::init(conn)
    }

    fn init(conn: Connection) -> Result<Self> {
        conn.busy_timeout(BUSY_TIMEOUT)?;
        let mut store = Self {
            conn,
            read_only: false,
            #[cfg(test)]
            local_revision: AtomicU64::new(0),
        };
        store.migrate()?;
        Ok(store)
    }

    /// Applies pending schema migrations. Idempotent; `open*` already calls it.
    pub fn migrate(&mut self) -> Result<()> {
        self.ensure_writable()?;
        schema::migrate(&mut self.conn)
    }

    /// The applied schema version (`PRAGMA user_version`).
    pub fn schema_version(&self) -> Result<u32> {
        schema::schema_version(&self.conn)
    }

    /// Test helper: strip the V15/V16 `channel_history_floor` table and rewind `user_version` to
    /// 14 so cross-crate upgrade tests can reopen the file through [`Store::open`] and exercise
    /// the real V14 -> V15 -> V16 migration path end to end.
    #[doc(hidden)]
    pub fn downgrade_to_v14_for_migration_test(&mut self) -> Result<()> {
        self.ensure_writable()?;
        self.conn.execute_batch(
            "DROP TABLE IF EXISTS channel_history_floor; PRAGMA user_version = 14;",
        )?;
        Ok(())
    }

    /// The database file this store reads and writes; `None` for an in-memory store.
    pub fn path(&self) -> Option<&Path> {
        self.conn
            .path()
            .filter(|path| !path.is_empty())
            .map(Path::new)
    }

    pub fn upsert_conversation(&mut self, workspace: &TeamId, conv: &Conversation) -> Result<()> {
        self.upsert_conversations(workspace, std::slice::from_ref(conv))
    }

    /// Upsert a batch of conversations in a single SQLite transaction.
    pub fn upsert_conversations(
        &mut self,
        workspace: &TeamId,
        conversations: &[Conversation],
    ) -> Result<()> {
        self.ensure_writable()?;
        if conversations.is_empty() {
            return Ok(());
        }
        let tx = self.conn.transaction()?;
        let ts = now_epoch_secs();
        for conv in conversations {
            upsert_conversation_in_tx(&tx, workspace, conv, ts)?;
        }
        tx.commit()?;
        self.bump_message_revision();
        Ok(())
    }

    pub fn upsert_user(&mut self, workspace: &TeamId, user: &User) -> Result<()> {
        self.upsert_users(workspace, std::slice::from_ref(user))
    }

    /// Upsert a batch of users in a single SQLite transaction.
    pub fn upsert_users(&mut self, workspace: &TeamId, users: &[User]) -> Result<()> {
        self.ensure_writable()?;
        if users.is_empty() {
            return Ok(());
        }
        let tx = self.conn.transaction()?;
        let ts = now_epoch_secs();
        {
            let mut stmt = tx.prepare_cached(
                r#"INSERT INTO "user"
                       (workspace_id, id, name, real_name, display_name, is_bot, deleted, json,
                        updated_at)
                   VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
                   ON CONFLICT (workspace_id, id) DO UPDATE SET
                       name = excluded.name, real_name = excluded.real_name,
                       display_name = excluded.display_name, is_bot = excluded.is_bot,
                       deleted = excluded.deleted, json = excluded.json,
                       updated_at = excluded.updated_at"#,
            )?;
            for user in users {
                stmt.execute(params![
                    workspace.as_str(),
                    user.id.as_str(),
                    user.name,
                    user.real_name
                        .as_deref()
                        .filter(|s| !s.is_empty())
                        .or_else(|| user.profile.real_name.as_deref().filter(|s| !s.is_empty())),
                    user.profile.display_name,
                    user.is_bot,
                    user.deleted,
                    serde_json::to_string(user)?,
                    ts,
                ])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// One stored conversation by id, as last written.
    pub fn conversation(&self, workspace: &TeamId, id: &ChannelId) -> Result<Option<Conversation>> {
        load_conversation(&self.conn, workspace, id)
    }

    /// Updates `last_read` on an already-stored conversation inside a single `IMMEDIATE` write
    /// transaction, preserving all other stored fields and preventing lost updates against
    /// concurrent writers. Returns `Ok(true)` if the row existed and was updated, or `Ok(false)`
    /// without inserting when no conversation row exists for `(workspace, channel)`.
    pub fn set_conversation_last_read(
        &mut self,
        workspace: &TeamId,
        channel: &ChannelId,
        ts: &Ts,
    ) -> Result<bool> {
        self.ensure_writable()?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let Some(mut conv) = load_conversation(&tx, workspace, channel)? else {
            tx.commit()?;
            return Ok(false);
        };
        conv.last_read = Some(ts.clone());
        upsert_conversation_in_tx(&tx, workspace, &conv, now_epoch_secs())?;
        tx.commit()?;
        self.bump_message_revision();
        Ok(true)
    }

    /// A `conversations.info` refresh of a stored conversation: overlays `fresh` without
    /// clobbering richer stored fields ([`Conversation::merge`]). A conversation not yet
    /// stored is inserted as-is.
    pub fn merge_conversation(&mut self, workspace: &TeamId, fresh: &Conversation) -> Result<()> {
        self.ensure_writable()?;
        // One IMMEDIATE transaction holds the write lock from before the read: the GUI and the
        // CLI write the same file, and a merge based on a row another writer replaced in between
        // would silently revert that write.
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let merged = match load_conversation(&tx, workspace, &fresh.id) {
            Ok(Some(mut stored)) => {
                stored.merge(fresh);
                stored
            }
            Ok(None) => fresh.clone(),
            Err(StoreError::Json(error)) => {
                tracing::warn!(
                    %error,
                    channel = %fresh.id,
                    "overwriting corrupt stored conversation during merge"
                );
                fresh.clone()
            }
            Err(e) => return Err(e),
        };
        upsert_conversation_in_tx(&tx, workspace, &merged, now_epoch_secs())?;
        tx.commit()?;
        self.bump_message_revision();
        Ok(())
    }

    /// Batch version of [`Self::merge_conversation`]: overlays each conversation in `conversations`
    /// onto its stored row (preserving richer fields like `last_read`, `unread_count_display`,
    /// `num_members`, and `properties`) inside a single `IMMEDIATE` transaction.
    pub fn merge_conversations(
        &mut self,
        workspace: &TeamId,
        conversations: &[Conversation],
    ) -> Result<()> {
        self.ensure_writable()?;
        if conversations.is_empty() {
            return Ok(());
        }
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let ts = now_epoch_secs();
        for fresh in conversations {
            let merged = match load_conversation(&tx, workspace, &fresh.id) {
                Ok(Some(mut stored)) => {
                    stored.merge(fresh);
                    stored
                }
                Ok(None) => fresh.clone(),
                Err(StoreError::Json(error)) => {
                    tracing::warn!(
                        %error,
                        channel = %fresh.id,
                        "overwriting corrupt stored conversation during batch merge"
                    );
                    fresh.clone()
                }
                Err(e) => return Err(e),
            };
            upsert_conversation_in_tx(&tx, workspace, &merged, ts)?;
        }
        tx.commit()?;
        self.bump_message_revision();
        Ok(())
    }

    /// Every stored conversation of `workspace`, by name, as last upserted. A row whose JSON no
    /// longer decodes is logged and skipped, so one stale row cannot fail the whole list.
    pub fn conversations(&self, workspace: &TeamId) -> Result<Vec<Conversation>> {
        self.decode_json_rows(
            "SELECT json FROM conversation WHERE workspace_id = ?1 ORDER BY name",
            workspace,
            "conversation",
        )
    }

    /// One stored user by id, as last written (single primary-key lookup).
    pub fn user(&self, workspace: &TeamId, id: &UserId) -> Result<Option<User>> {
        let json: Option<String> = self
            .conn
            .query_row(
                r#"SELECT json FROM "user" WHERE workspace_id = ?1 AND id = ?2"#,
                params![workspace.as_str(), id.as_str()],
                |r| r.get(0),
            )
            .optional()?;
        Ok(json.map(|j| serde_json::from_str(&j)).transpose()?)
    }

    /// One stored message by `(workspace, channel, ts)` (single primary-key lookup).
    pub fn message(
        &self,
        workspace: &TeamId,
        channel: &ChannelId,
        ts: &Ts,
    ) -> Result<Option<StoredMessage>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT channel_id, json, deleted FROM message_current
             WHERE workspace_id = ?1 AND channel_id = ?2 AND ts = ?3",
        )?;
        let row = stmt
            .query_row(
                params![workspace.as_str(), channel.as_str(), ts.as_str()],
                raw_row,
            )
            .optional()?;
        row.map(decode_stored_message).transpose()
    }

    /// Whether the store holds the message `(workspace, channel, ts)`; an index probe that
    /// decodes nothing.
    pub fn has_message(&self, workspace: &TeamId, channel: &ChannelId, ts: &Ts) -> Result<bool> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT EXISTS (SELECT 1 FROM message_current
             WHERE workspace_id = ?1 AND channel_id = ?2 AND ts = ?3)",
        )?;
        Ok(stmt.query_row(
            params![workspace.as_str(), channel.as_str(), ts.as_str()],
            |row| row.get(0),
        )?)
    }

    /// Every stored user of `workspace`, as last upserted. A row whose JSON no longer decodes
    /// (a field type tightened by an upgrade, say) is logged and skipped, so one stale row cannot
    /// fail the whole list.
    pub fn users(&self, workspace: &TeamId) -> Result<Vec<User>> {
        self.decode_json_rows(
            r#"SELECT json FROM "user" WHERE workspace_id = ?1"#,
            workspace,
            "user",
        )
    }

    /// Stores the workspace's team record (`client.userBoot.team`).
    pub fn upsert_team(&mut self, workspace: &TeamId, team: &Team) -> Result<()> {
        self.ensure_writable()?;
        self.conn.execute(
            "INSERT INTO team (workspace_id, id, json, updated_at)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT (workspace_id, id) DO UPDATE SET
                 json = excluded.json, updated_at = excluded.updated_at",
            params![
                workspace.as_str(),
                team.id.as_str(),
                serde_json::to_string(team)?,
                now_epoch_secs(),
            ],
        )?;
        Ok(())
    }

    /// The workspace's own team record (`client.userBoot.team`, whose id is the workspace
    /// id), if hydrated. Connected organizations of shared channels are stored under the same
    /// workspace with their own ids, so the id pin keeps the own record answerable.
    pub fn team(&self, workspace: &TeamId) -> Result<Option<Team>> {
        let json = self
            .conn
            .query_row(
                "SELECT json FROM team WHERE workspace_id = ?1 AND id = ?1",
                params![workspace.as_str()],
                |r| r.get::<_, String>(0),
            )
            .optional()?;
        Ok(json.map(|json| serde_json::from_str(&json)).transpose()?)
    }

    /// Every stored team of `workspace`: its own record first, then the connected
    /// organizations Slack Connect shared channels introduced, by name. Undecodable rows are
    /// logged and skipped so one stale record cannot break the whole list.
    pub fn teams(&self, workspace: &TeamId) -> Result<Vec<Team>> {
        let mut sorted: Vec<Team> = self.decode_json_rows(
            "SELECT json FROM team WHERE workspace_id = ?1",
            workspace,
            "team",
        )?;
        sorted.sort_by(|a, b| {
            let own = |team: &Team| team.id == *workspace;
            own(b).cmp(&own(a)).then_with(|| a.name.cmp(&b.name))
        });
        Ok(sorted)
    }

    /// The distinct team ids, other than `workspace`, that the stored profiles of `members`
    /// belong to: the organizations a shared channel's external people are from.
    pub fn member_team_ids(&self, workspace: &TeamId, members: &[UserId]) -> Result<Vec<TeamId>> {
        let ask: Vec<&UserId> = members
            .iter()
            .filter(|id| id.as_str() != "USLACKBOT")
            .collect();
        if ask.is_empty() {
            return Ok(Vec::new());
        }
        // `team_id` lives in the stored JSON blob, not a column, so the rows parse here;
        // unreadable profiles read as own-team (a missing profile never invents an org).
        let mut teams: Vec<TeamId> = Vec::new();
        query_in_chunks(
            &self.conn,
            workspace,
            &ask,
            |id| id.as_str(),
            r#"SELECT json FROM "user" WHERE workspace_id = ?1 AND id"#,
            |r| r.get::<_, String>(0),
            |raw| {
                let Ok(user) = serde_json::from_str::<User>(&raw) else {
                    return;
                };
                if let Some(team) = user.effective_team_id()
                    && team != workspace
                    && !teams.contains(team)
                {
                    teams.push(team.clone());
                }
            },
        )?;
        Ok(teams)
    }

    /// Replaces the workspace's sidebar sections wholesale: `users.channelSections.list`
    /// returns the complete set, so a stale section disappears by omission.
    pub fn replace_sections(
        &mut self,
        workspace: &TeamId,
        sections: &[ChannelSection],
    ) -> Result<()> {
        self.ensure_writable()?;
        let tx = self.conn.transaction()?;
        let ts = now_epoch_secs();
        {
            let mut del =
                tx.prepare_cached("DELETE FROM channel_section WHERE workspace_id = ?1")?;
            del.execute(params![workspace.as_str()])?;
            let mut ins = tx.prepare_cached(
                "INSERT INTO channel_section (workspace_id, id, seq, json, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(workspace_id, id) DO UPDATE SET
                   seq = excluded.seq,
                   json = excluded.json,
                   updated_at = excluded.updated_at",
            )?;
            for (seq, section) in sections.iter().enumerate() {
                ins.execute(params![
                    workspace.as_str(),
                    section.id,
                    seq as i64,
                    serde_json::to_string(section)?,
                    ts,
                ])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// The sidebar sections in display order: the `next_id` chain starting at the section no
    /// other section points to, then any leftovers in stored order. Undecodable rows are logged
    /// and skipped.
    pub fn sections(&self, workspace: &TeamId) -> Result<Vec<ChannelSection>> {
        let stored: Vec<ChannelSection> = self.decode_json_rows(
            "SELECT json FROM channel_section WHERE workspace_id = ?1 ORDER BY seq",
            workspace,
            "channel_section",
        )?;
        Ok(display_order(stored))
    }

    /// Replaces the workspace's custom emoji (`emoji.list`); `alias:<name>` values are stored
    /// as received and resolved on read.
    pub fn replace_custom_emoji(
        &mut self,
        workspace: &TeamId,
        emoji: &[(String, String)],
    ) -> Result<()> {
        self.ensure_writable()?;
        let tx = self.conn.transaction()?;
        {
            let mut del = tx.prepare_cached("DELETE FROM custom_emoji WHERE workspace_id = ?1")?;
            del.execute(params![workspace.as_str()])?;
            let mut ins = tx.prepare_cached(
                "INSERT INTO custom_emoji (workspace_id, name, url) VALUES (?1, ?2, ?3)
                 ON CONFLICT(workspace_id, name) DO UPDATE SET url = excluded.url",
            )?;
            for (name, url) in emoji {
                ins.execute(params![workspace.as_str(), name, url])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Custom emoji as `(name, image_url)` pairs, by name; `alias:<name>` values are resolved
    /// to their target's URL and non-image or unresolvable aliases are dropped.
    pub fn custom_emoji(&self, workspace: &TeamId) -> Result<Vec<(String, String)>> {
        Ok(self
            .custom_emoji_entries(workspace, |_| false)?
            .into_iter()
            .filter_map(|(name, target)| match target {
                CustomEmoji::Image(url) => Some((name, url)),
                CustomEmoji::Alias(_) => None,
            })
            .collect())
    }

    /// Custom emoji for `workspace` in name order, resolving `alias:<target>` chains to either
    /// a custom image URL or a standard emoji accepted by `is_standard` (matching
    /// [`Self::has_custom_emoji`]); dangling and cyclic aliases are dropped.
    pub fn custom_emoji_entries(
        &self,
        workspace: &TeamId,
        is_standard: impl Fn(&str) -> bool,
    ) -> Result<Vec<(String, CustomEmoji)>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT name, url FROM custom_emoji WHERE workspace_id = ?1 ORDER BY name",
        )?;
        let rows = stmt.query_map(params![workspace.as_str()], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?;
        let raw: Vec<(String, String)> = rows.collect::<rusqlite::Result<_>>()?;
        let by_name: HashMap<&str, &str> = raw
            .iter()
            .map(|(name, url)| (name.as_str(), url.as_str()))
            .collect();
        Ok(raw
            .iter()
            .filter_map(|(name, url)| {
                resolve_alias(&by_name, name, url, &is_standard).map(|resolved| {
                    let target = match resolved {
                        ResolvedEmoji::Image(url) => CustomEmoji::Image(url.to_owned()),
                        ResolvedEmoji::Alias(alias) => CustomEmoji::Alias(alias.to_owned()),
                    };
                    (name.clone(), target)
                })
            })
            .collect())
    }

    /// Whether `name` is an emoji `workspace` shows: a custom emoji, or an `alias:<target>` chain
    /// (followed by primary-key lookups, without loading the table) ending at one or at a standard
    /// emoji (`is_standard`, the caller's table; the store has none). Dangling and cyclic aliases
    /// are not; [`Self::custom_emoji_entries`] resolves the same way.
    pub fn has_custom_emoji(
        &self,
        workspace: &TeamId,
        name: &str,
        is_standard: impl Fn(&str) -> bool,
    ) -> Result<bool> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT url FROM custom_emoji WHERE workspace_id = ?1 AND name = ?2")?;
        let mut current = std::borrow::Cow::Borrowed(name);
        let mut visited: HashSet<String> = HashSet::new();
        loop {
            let url: Option<String> = stmt
                .query_row(params![workspace.as_str(), current.as_ref()], |r| r.get(0))
                .optional()?;
            let Some(url) = url else {
                return Ok(current.as_ref() != name && is_standard(current.as_ref()));
            };
            let Some(target) = url.strip_prefix("alias:") else {
                return Ok(true);
            };
            if target.is_empty()
                || target == current.as_ref()
                || !visited.insert(current.into_owned())
            {
                return Ok(false);
            }
            current = std::borrow::Cow::Owned(target.to_owned());
        }
    }

    /// Stores the signed-in user's prefs blob (`client.userBoot.prefs`).
    pub fn replace_prefs(&mut self, workspace: &TeamId, prefs: &serde_json::Value) -> Result<()> {
        self.ensure_writable()?;
        self.conn.execute(
            "INSERT INTO prefs (workspace_id, json, updated_at) VALUES (?1, ?2, ?3)
             ON CONFLICT (workspace_id) DO UPDATE SET
                 json = excluded.json, updated_at = excluded.updated_at",
            params![
                workspace.as_str(),
                serde_json::to_string(prefs)?,
                now_epoch_secs()
            ],
        )?;
        Ok(())
    }

    /// A slackless-local value for `workspace` (state Slack does not keep for this client).
    pub fn local(&self, workspace: &TeamId, key: &str) -> Result<Option<String>> {
        read_local(&self.conn, workspace, key)
    }

    /// Reads every slackless-local key/value for `workspace` in one query (avoids N separate
    /// lock + SQLite round-trips at startup).
    pub fn all_local(&self, workspace: &TeamId) -> Result<HashMap<String, String>> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT key, value FROM local_state WHERE workspace_id = ?1")?;
        let rows = stmt.query_map(params![workspace.as_str()], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?;
        let mut out = HashMap::new();
        for row in rows {
            let (k, v) = row?;
            out.insert(k, v);
        }
        Ok(out)
    }

    /// Sets a slackless-local value for `workspace`, replacing any previous one.
    pub fn set_local(&mut self, workspace: &TeamId, key: &str, value: &str) -> Result<()> {
        self.ensure_writable()?;
        write_local(&self.conn, workspace, key, value)
    }

    /// Rewrites `key` from its stored value in one write transaction: a writer in another
    /// process (the CLI beside the app, say) waits instead of landing between the read and the
    /// write and being overwritten.
    pub fn update_local(
        &mut self,
        workspace: &TeamId,
        key: &str,
        update: impl FnOnce(Option<String>) -> Result<String>,
    ) -> Result<()> {
        self.ensure_writable()?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let value = update(read_local(&tx, workspace, key)?)?;
        write_local(&tx, workspace, key, &value)?;
        tx.commit()?;
        Ok(())
    }

    /// The signed-in user's prefs blob, if hydrated (e.g. `display_real_names`).
    pub fn prefs(&self, workspace: &TeamId) -> Result<Option<serde_json::Value>> {
        let json = self
            .conn
            .query_row(
                "SELECT json FROM prefs WHERE workspace_id = ?1",
                params![workspace.as_str()],
                |r| r.get::<_, String>(0),
            )
            .optional()?;
        Ok(json.map(|json| serde_json::from_str(&json)).transpose()?)
    }

    /// Decodes the `json` column of every row returned by `sql` (`?1` bound to `workspace`),
    /// logging and skipping any row whose JSON no longer decodes so one stale record cannot fail
    /// a multi-row read.
    fn decode_json_rows<T: serde::de::DeserializeOwned>(
        &self,
        sql: &str,
        workspace: &TeamId,
        kind: &'static str,
    ) -> Result<Vec<T>> {
        let mut stmt = self.conn.prepare_cached(sql)?;
        let rows = stmt.query_map(params![workspace.as_str()], |r| r.get::<_, String>(0))?;
        let mut out = Vec::new();
        for row in rows {
            let raw = row?;
            match serde_json::from_str(&raw) {
                Ok(item) => out.push(item),
                Err(error) => {
                    tracing::warn!(%error, %workspace, kind, "skipping stored row that no longer decodes");
                }
            }
        }
        Ok(out)
    }
}

/// Converts a `usize` row limit into a non-negative SQLite `LIMIT` integer, saturating at
/// `i64::MAX` so values above `i64::MAX` never wrap to negative (`LIMIT -1` = unlimited rows).
pub(super) fn sql_limit(limit: usize) -> i64 {
    i64::try_from(limit).unwrap_or(i64::MAX)
}

/// Joins each `file_transcript ft` row with the newest live message carrying its file
/// (`message_file` -> `message_current`) as `carrier`, whose columns are NULL when no live message
/// carries the file, and excludes transcripts linked in `message_file` ONLY to deleted messages.
/// One correlated lookup per row, on `message_file`'s primary key.
const NEWEST_FILE_CARRIER_JOIN: &str = "LEFT JOIN message_current carrier ON carrier.id = (
        SELECT mf.message_id
        FROM message_file mf
        JOIN message_current mc ON mc.id = mf.message_id
        WHERE mf.workspace_id = ft.workspace_id AND mf.file_id = ft.file_id AND mc.deleted = 0
        ORDER BY mc.ts_key DESC
        LIMIT 1)
    JOIN (SELECT 1) AS _live_carrier_guard ON (
        carrier.id IS NOT NULL
        OR NOT EXISTS (
            SELECT 1 FROM message_file mf
            WHERE mf.workspace_id = ft.workspace_id AND mf.file_id = ft.file_id
        ))";

use self::messages::*;
pub(crate) use self::messages::{parse_ts_key, ts_key};

fn read_local(conn: &Connection, workspace: &TeamId, key: &str) -> Result<Option<String>> {
    Ok(conn
        .query_row(
            "SELECT value FROM local_state WHERE workspace_id = ?1 AND key = ?2",
            params![workspace.as_str(), key],
            |r| r.get::<_, String>(0),
        )
        .optional()?)
}

fn write_local(conn: &Connection, workspace: &TeamId, key: &str, value: &str) -> Result<()> {
    conn.execute(
        "INSERT INTO local_state (workspace_id, key, value) VALUES (?1, ?2, ?3)
         ON CONFLICT (workspace_id, key) DO UPDATE SET value = excluded.value",
        params![workspace.as_str(), key, value],
    )?;
    Ok(())
}

/// The stored JSON of one conversation, decoded.
fn load_conversation(
    conn: &Connection,
    workspace: &TeamId,
    id: &ChannelId,
) -> Result<Option<Conversation>> {
    let json: Option<String> = conn
        .query_row(
            "SELECT json FROM conversation WHERE workspace_id = ?1 AND id = ?2",
            params![workspace.as_str(), id.as_str()],
            |r| r.get(0),
        )
        .optional()?;
    Ok(json.map(|j| serde_json::from_str(&j)).transpose()?)
}

/// Inserts `conv` or replaces its row wholesale, stamped `updated_at = ts`.
fn upsert_conversation_in_tx(
    tx: &Transaction<'_>,
    workspace: &TeamId,
    conv: &Conversation,
    ts: i64,
) -> Result<()> {
    let kind = match conv.kind() {
        ConversationKind::PublicChannel => "public_channel",
        ConversationKind::PrivateChannel => "private_channel",
        ConversationKind::Im => "im",
        ConversationKind::Mpim => "mpim",
    };
    let mut stmt = tx.prepare_cached(
        "INSERT INTO conversation
             (workspace_id, id, name, kind, is_archived, is_member, json, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
         ON CONFLICT (workspace_id, id) DO UPDATE SET
             name = excluded.name, kind = excluded.kind, is_archived = excluded.is_archived,
             is_member = excluded.is_member, json = excluded.json,
             updated_at = excluded.updated_at",
    )?;
    stmt.execute(params![
        workspace.as_str(),
        conv.id.as_str(),
        conv.name,
        kind,
        conv.is_archived,
        conv.is_member,
        serde_json::to_string(conv)?,
        ts,
    ])?;
    Ok(())
}

/// Builds `?, ?, ...` with `n` positional SQL placeholders.
pub(super) fn placeholders(n: usize) -> String {
    let mut out = String::with_capacity(n.saturating_mul(3));
    for i in 0..n {
        if i > 0 {
            out.push_str(", ");
        }
        out.push('?');
    }
    out
}

/// Runs a workspace-scoped `... IN (?, ...)` query across chunks of at most [`SQL_IN_CHUNK`]
/// values, passing each mapped row to `on_row`. `sql_before_in` must bind `?1` to `workspace_id`
/// and end immediately before `IN (...)`.
pub(super) fn query_in_chunks<T, R>(
    conn: &Connection,
    workspace: &TeamId,
    items: &[T],
    as_str: impl Fn(&T) -> &str,
    sql_before_in: &str,
    mut map_row: impl FnMut(&rusqlite::Row<'_>) -> rusqlite::Result<R>,
    mut on_row: impl FnMut(R),
) -> Result<()> {
    for chunk in items.chunks(SQL_IN_CHUNK) {
        let sql = format!("{sql_before_in} IN ({})", placeholders(chunk.len()));
        let mut args = Vec::with_capacity(chunk.len() + 1);
        args.push(SqlValue::Text(workspace.as_str().to_owned()));
        args.extend(
            chunk
                .iter()
                .map(|item| SqlValue::Text(as_str(item).to_owned())),
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(args), &mut map_row)?;
        for row in rows {
            on_row(row?);
        }
    }
    Ok(())
}

/// Orders sections for display: the `next_id` chain starting at the section no other section
/// points to, then every remaining section in stored order.
fn display_order(stored: Vec<ChannelSection>) -> Vec<ChannelSection> {
    let referenced: HashSet<&str> = stored
        .iter()
        .filter_map(|section| section.next_id.as_deref())
        .filter(|id| !id.is_empty())
        .collect();
    let head = stored.iter().find(|s| !referenced.contains(s.id.as_str()));
    let Some(head) = head else {
        return stored; // every section is pointed at (a cycle): stored order is the fallback
    };
    let head_id = head.id.clone();
    let index_by_id: HashMap<&str, usize> = stored
        .iter()
        .enumerate()
        .map(|(index, s)| (s.id.as_str(), index))
        .collect();
    let mut emitted = vec![false; stored.len()];
    let mut order: Vec<usize> = Vec::with_capacity(stored.len());
    let mut cursor = Some(head_id.as_str());
    while let Some(id) = cursor {
        let Some(&index) = index_by_id.get(id) else {
            break; // next_id points at a section that is not stored
        };
        if emitted[index] {
            break; // cycle guard
        }
        emitted[index] = true;
        cursor = stored[index].next_id.as_deref();
        order.push(index);
    }
    order
        .into_iter()
        .chain((0..stored.len()).filter(|&index| !emitted[index]))
        .map(|index| stored[index].clone())
        .collect()
}

enum ResolvedEmoji<'a> {
    Image(&'a str),
    Alias(&'a str),
}

/// Follows an `alias:<name>` chain starting from `name -> url`: a plain URL or custom target
/// resolves to [`ResolvedEmoji::Image`], a chain ending at a non-empty target accepted by
/// `is_standard` resolves to [`ResolvedEmoji::Alias`], and empty, dangling, or cyclic aliases
/// return `None`.
fn resolve_alias<'a>(
    by_name: &HashMap<&'a str, &'a str>,
    name: &'a str,
    url: &'a str,
    is_standard: &impl Fn(&str) -> bool,
) -> Option<ResolvedEmoji<'a>> {
    let Some(mut target) = url.strip_prefix("alias:") else {
        return Some(ResolvedEmoji::Image(url));
    };
    let mut visited: HashSet<&str> = HashSet::new();
    visited.insert(name);
    loop {
        if target.is_empty() || !visited.insert(target) {
            return None; // empty target or alias cycle
        }
        match by_name.get(target) {
            Some(&next) => match next.strip_prefix("alias:") {
                Some(next_target) => target = next_target,
                None => return Some(ResolvedEmoji::Image(next)),
            },
            None => return is_standard(target).then_some(ResolvedEmoji::Alias(target)),
        }
    }
}

#[cfg(test)]
mod conversation_last_read_tests {
    use super::*;
    use crate::types::TopicPurpose;

    #[test]
    fn set_conversation_last_read_updates_in_place_and_noops_when_absent() {
        let mut store = Store::open_in_memory().expect("in-memory store");
        let ws = TeamId::from("T1");
        let ch = ChannelId::from("C_ENG");
        let ts = Ts::from("1700000123.000100");

        // Absent row: returns false and does not insert a synthetic conversation.
        assert!(
            !store
                .set_conversation_last_read(&ws, &ch, &ts)
                .expect("absent noop")
        );
        assert!(store.conversation(&ws, &ch).expect("read absent").is_none());

        // Existing row: updates `last_read` while preserving every other stored field.
        let seeded = Conversation {
            id: ch.clone(),
            name: Some("eng".to_owned()),
            is_channel: true,
            is_member: true,
            num_members: Some(42),
            unread_count_display: Some(3),
            topic: Some(TopicPurpose {
                value: "Release train".to_owned(),
                creator: None,
                last_set: None,
            }),
            ..Conversation::default()
        };
        store
            .upsert_conversation(&ws, &seeded)
            .expect("seed conversation");

        assert!(
            store
                .set_conversation_last_read(&ws, &ch, &ts)
                .expect("update last_read")
        );
        let updated = store
            .conversation(&ws, &ch)
            .expect("read updated")
            .expect("row exists");
        assert_eq!(updated.last_read, Some(ts));
        assert_eq!(updated.name.as_deref(), Some("eng"));
        assert!(updated.is_member);
        assert_eq!(updated.num_members, Some(42));
        assert_eq!(updated.unread_count_display, Some(3));
        assert_eq!(
            updated.topic.as_ref().map(|t| t.value.as_str()),
            Some("Release train")
        );
    }
}

#[cfg(all(test, unix))]
mod unix_permissions_tests {
    use std::os::unix::fs::PermissionsExt as _;

    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos());
            let dir = std::env::temp_dir().join(format!(
                "slackless-store-perms-{label}-{}-{}-{nanos}",
                std::process::id(),
                SEQ.fetch_add(1, Ordering::Relaxed),
            ));
            std::fs::create_dir_all(&dir).expect("create test temp dir");
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn mode(path: &Path) -> u32 {
        std::fs::metadata(path)
            .expect("read file metadata")
            .permissions()
            .mode()
            & 0o777
    }

    #[test]
    fn store_open_enforces_0600_on_db_and_wal_shm_and_0700_on_created_parent_dirs() {
        let root = TempDir::new("store-open");
        let created_parent = root.0.join("private-archive");
        let db_path = created_parent.join("T1.sqlite");
        let wal_path = sidecar_path(&db_path, "-wal");
        let shm_path = sidecar_path(&db_path, "-shm");

        {
            let mut store = Store::open(&db_path).expect("open file-backed store");
            assert_eq!(
                mode(&created_parent),
                0o700,
                "newly created archive parent directory must be 0700"
            );

            // Write a row so SQLite materializes active `-wal` and `-shm` sidecars.
            let ws = TeamId::from("T1");
            let conv = Conversation {
                id: ChannelId::from("C1"),
                name: Some("general".to_owned()),
                is_channel: true,
                is_member: true,
                ..Conversation::default()
            };
            store
                .upsert_conversation(&ws, &conv)
                .expect("write conversation row");

            assert_eq!(mode(&db_path), 0o600, "SQLite DB must be 0600");
            assert!(wal_path.exists(), "expected -wal sidecar after write");
            assert_eq!(mode(&wal_path), 0o600, "-wal sidecar must be 0600");
            if shm_path.exists() {
                assert_eq!(mode(&shm_path), 0o600, "-shm sidecar must be 0600");
            }

            // Simulate a pre-existing world-readable DB and sidecars, then reopen to verify
            // `Store::open` tightens all of them back to 0600.
            std::fs::set_permissions(&db_path, std::fs::Permissions::from_mode(0o644))
                .expect("loosen db perms");
            std::fs::set_permissions(&wal_path, std::fs::Permissions::from_mode(0o644))
                .expect("loosen wal perms");
            if shm_path.exists() {
                std::fs::set_permissions(&shm_path, std::fs::Permissions::from_mode(0o644))
                    .expect("loosen shm perms");
            }

            let _reopened = Store::open(&db_path).expect("reopen file-backed store");
            assert_eq!(mode(&db_path), 0o600, "reopened SQLite DB must be 0600");
            if wal_path.exists() {
                assert_eq!(mode(&wal_path), 0o600, "reopened -wal sidecar must be 0600");
            }
            if shm_path.exists() {
                assert_eq!(mode(&shm_path), 0o600, "reopened -shm sidecar must be 0600");
            }
        }

        // Opening inside an already-existing directory must not alter that directory's mode.
        let existing_dir = root.0.join("shared-existing");
        std::fs::create_dir_all(&existing_dir).expect("create existing dir");
        std::fs::set_permissions(&existing_dir, std::fs::Permissions::from_mode(0o755))
            .expect("set existing dir to 0755");
        let existing_db = existing_dir.join("T2.sqlite");
        let _store = Store::open(&existing_db).expect("open in existing dir");
        assert_eq!(
            mode(&existing_dir),
            0o755,
            "existing parent directory permissions must not be modified"
        );
        assert_eq!(mode(&existing_db), 0o600, "DB in existing dir must be 0600");
    }
}
