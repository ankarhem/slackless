//! Message upserts, deletions, history/thread queries, revisions, and zlib JSON storage.

use std::cmp::Ordering;

use super::*;

/// Persisted contiguous history bounds for one channel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryFloorState {
    /// Oldest `ts` of the proven contiguous interval `[floor, tail]`.
    pub floor: Ts,
    /// Newest `ts` of the proven contiguous interval `[floor, tail]`.
    pub tail: Ts,
    /// Whether `tail` has been confirmed on the current connection (false after upgrade,
    /// cold launch, or reconnect until a `conversations.history` page or `client.counts` confirms it).
    pub tail_verified: bool,
}

/// Parameters shared by [`insert_revision`] and [`write_current`].
struct MessageWrite<'a> {
    workspace: &'a TeamId,
    channel: &'a ChannelId,
    message: &'a Message,
    edit_ts: &'a str,
    deleted: bool,
    json: &'a SqlValue,
}

/// What one stored `conversations.history` page does beyond storing its rows.
struct PageOptions<'a> {
    reconcile_deletions: bool,
    contiguous_anchor: Option<&'a Ts>,
    may_verify_tail: bool,
}

impl Store {
    /// Records a message observed from a live event: the websocket, a `chat.*` echo, or a
    /// local rewrite of a stored message (reaction toggle, bot profile).
    ///
    /// For a `message_changed` event pass its inner `message`: the edit is keyed by `edited.ts`
    /// and appended as a new revision. The current state follows the newest revision, and the
    /// same revision key replaces the row (that is how a reaction or reply count changes);
    /// once a message is deleted, later (stale) observations are logged but never resurrect it.
    /// Pages fetched from `conversations.*` go through [`Self::upsert_history_page`] instead.
    pub fn upsert_message(
        &mut self,
        workspace: &TeamId,
        channel: &ChannelId,
        message: &Message,
    ) -> Result<()> {
        self.upsert_messages(workspace, channel, std::slice::from_ref(message))
    }

    /// Records a batch of live observations for `channel` in a single SQLite transaction (one
    /// WAL commit and one revision bump for the whole batch), with [`Self::upsert_message`]
    /// semantics per message.
    pub fn upsert_messages(
        &mut self,
        workspace: &TeamId,
        channel: &ChannelId,
        messages: &[Message],
    ) -> Result<()> {
        self.ensure_writable()?;
        if messages.is_empty() {
            return Ok(());
        }
        // Acquire the write lock up front (`IMMEDIATE`) so reading `message_current` before
        // upserting cannot fail with `SQLITE_BUSY_SNAPSHOT` under concurrent WAL writers.
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let channel_bounds = channel_level_ts_bounds(messages);
        let prev_floor = if channel_bounds.is_some() {
            read_history_floor_in_tx(&tx, workspace, channel)?
        } else {
            None
        };
        let prev_newest = if channel_bounds.is_some() && prev_floor.is_none() {
            newest_channel_message_in_tx(&tx, workspace, channel)?
        } else {
            None
        };
        for message in messages {
            upsert_message_in_tx(&tx, workspace, channel, message, SameRevision::Replace)?;
        }
        if let Some((min_ts, max_ts)) = channel_bounds {
            match prev_floor {
                None => {
                    // Live observations and single-message previews cannot prove a gap-free
                    // contiguous span back from the tail; record an unverified floor so live
                    // appends still stay bounded until a `conversations.history` page verifies it.
                    if prev_newest.as_ref().is_none_or(|pn| min_ts >= pn) {
                        write_history_floor_in_tx(
                            &tx,
                            workspace,
                            channel,
                            &HistoryFloorRow {
                                floor: min_ts.clone(),
                                tail: max_ts.clone(),
                                prev: None,
                                tail_verified: false,
                            },
                        )?;
                    }
                }
                Some(cur) => {
                    if cur.tail_verified && max_ts > &cur.tail {
                        write_history_floor_in_tx(
                            &tx,
                            workspace,
                            channel,
                            &HistoryFloorRow {
                                floor: cur.floor,
                                tail: max_ts.clone(),
                                prev: cur.prev,
                                tail_verified: true,
                            },
                        )?;
                    }
                }
            }
        }
        tx.commit()?;
        self.bump_message_revision();
        Ok(())
    }

    /// Records a `conversations.history` page of `channel`, requested at `fetched_at` (unix
    /// seconds, read before the request was sent), in a single SQLite transaction.
    ///
    /// The page is a snapshot that can predate live events already applied: when the stored
    /// copy carries the same `edited.ts` but was updated at or after `fetched_at`, the page's
    /// copy is skipped, so a reaction, reply count or pin change that arrived over the websocket
    /// while the page was in flight survives. A newer `edited.ts` always wins, as for live writes.
    ///
    /// The page is also a complete view of the channel-level messages between its oldest and
    /// newest `ts`, and `conversations.history` simply omits deleted messages: a stored, undeleted
    /// top-level message in that span that the page omits was deleted while no `message_deleted`
    /// reached this client, and is tombstoned with [`Self::record_deletion`] semantics (content
    /// kept, nothing removed). Thread replies (never in such a page), ephemeral and hidden rows,
    /// rows updated at or after `fetched_at`, and empty pages are never reconciled. Returns the
    /// number of messages tombstoned.
    pub fn upsert_history_page(
        &mut self,
        workspace: &TeamId,
        channel: &ChannelId,
        messages: &[Message],
        fetched_at: i64,
    ) -> Result<usize> {
        self.upsert_history_page_with_verification(workspace, channel, messages, fetched_at, true)
    }

    /// Like [`Self::upsert_history_page`], for a request that began before the current websocket
    /// connection when `may_verify_tail` is `false`: the page still stores its rows and moves the
    /// contiguous bounds, but it never marks the tail verified, because its snapshot may predate
    /// messages the connect revealed.
    pub fn upsert_history_page_with_verification(
        &mut self,
        workspace: &TeamId,
        channel: &ChannelId,
        messages: &[Message],
        fetched_at: i64,
        may_verify_tail: bool,
    ) -> Result<usize> {
        self.upsert_page(
            workspace,
            channel,
            messages,
            fetched_at,
            PageOptions {
                reconcile_deletions: true,
                contiguous_anchor: None,
                may_verify_tail,
            },
        )
    }

    /// Like [`Self::upsert_history_page`], for a `conversations.history` page fetched strictly
    /// older than `contiguous_anchor` (e.g. `latest = F` or a cursor continuing from `F`). When
    /// `contiguous_anchor >= current_floor`, Slack guarantees no channel-level messages exist
    /// between the page's newest row and `current_floor`, so the contiguous floor lowers to the
    /// page's oldest row atomically in the same transaction.
    pub fn upsert_contiguous_history_page(
        &mut self,
        workspace: &TeamId,
        channel: &ChannelId,
        messages: &[Message],
        fetched_at: i64,
        contiguous_anchor: Option<&Ts>,
    ) -> Result<usize> {
        self.upsert_contiguous_history_page_with_verification(
            workspace,
            channel,
            messages,
            fetched_at,
            contiguous_anchor,
            true,
        )
    }

    /// Like [`Self::upsert_contiguous_history_page`], with explicit control over whether the page
    /// may mark the channel's tail verified (`false` for non-top pages or requests that began
    /// before the current websocket connection epoch).
    pub fn upsert_contiguous_history_page_with_verification(
        &mut self,
        workspace: &TeamId,
        channel: &ChannelId,
        messages: &[Message],
        fetched_at: i64,
        contiguous_anchor: Option<&Ts>,
        may_verify_tail: bool,
    ) -> Result<usize> {
        self.upsert_page(
            workspace,
            channel,
            messages,
            fetched_at,
            PageOptions {
                reconcile_deletions: true,
                contiguous_anchor,
                may_verify_tail,
            },
        )
    }

    /// Extends `channel`'s contiguous history floor downward when an archive backfill `Coverage`
    /// span `[span_oldest, span_newest]` overlaps or adjoins the current contiguous interval
    /// `[floor, tail]`. Disjoint spans strictly below `floor` are ignored.
    pub fn extend_history_floor_with_span(
        &mut self,
        workspace: &TeamId,
        channel: &ChannelId,
        span_oldest: &Ts,
        span_newest: &Ts,
    ) -> Result<()> {
        self.ensure_writable()?;
        if parse_ts_key(span_oldest).is_none()
            || parse_ts_key(span_newest).is_none()
            || span_oldest > span_newest
        {
            return Ok(());
        }
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        match read_history_floor_in_tx(&tx, workspace, channel)? {
            Some(cur) => {
                if span_newest >= &cur.floor && span_oldest <= &cur.tail {
                    let raw_floor = std::cmp::min(span_oldest, &cur.floor).clone();
                    let (next_floor, next_prev) = merge_prev_run(raw_floor, cur.prev.clone());
                    let next_tail = std::cmp::max(span_newest, &cur.tail).clone();
                    let next_tail_verified = cur.tail_verified && span_newest <= &cur.tail;
                    let next = HistoryFloorRow {
                        floor: next_floor,
                        tail: next_tail,
                        prev: next_prev,
                        tail_verified: next_tail_verified,
                    };
                    if next != cur {
                        write_history_floor_in_tx(&tx, workspace, channel, &next)?;
                    }
                }
            }
            None => {
                let prev_newest = newest_channel_message_in_tx(&tx, workspace, channel)?;
                if prev_newest.as_ref().is_none_or(|pn| span_newest >= pn) {
                    write_history_floor_in_tx(
                        &tx,
                        workspace,
                        channel,
                        &HistoryFloorRow {
                            floor: span_oldest.clone(),
                            tail: span_newest.clone(),
                            prev: None,
                            tail_verified: false,
                        },
                    )?;
                }
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Records a `conversations.replies` page requested at `fetched_at` (unix seconds) with the
    /// live-event protection of [`Self::upsert_history_page`] but without deletion
    /// reconciliation: the page covers one thread, so absence from it says nothing about the rest
    /// of the channel. Never modifies `channel_history_floor`.
    pub fn upsert_replies_page(
        &mut self,
        workspace: &TeamId,
        channel: &ChannelId,
        messages: &[Message],
        fetched_at: i64,
    ) -> Result<()> {
        self.upsert_page(
            workspace,
            channel,
            messages,
            fetched_at,
            PageOptions {
                reconcile_deletions: false,
                contiguous_anchor: None,
                may_verify_tail: false,
            },
        )
        .map(|_| ())
    }

    fn upsert_page(
        &mut self,
        workspace: &TeamId,
        channel: &ChannelId,
        messages: &[Message],
        fetched_at: i64,
        opts: PageOptions<'_>,
    ) -> Result<usize> {
        let PageOptions {
            reconcile_deletions,
            contiguous_anchor,
            may_verify_tail,
        } = opts;
        self.ensure_writable()?;
        if messages.is_empty() {
            return Ok(0);
        }
        // IMMEDIATE: the page reads `message_current` before writing it while the GUI and the
        // CLI share the file; holding the write lock from the start turns a concurrent live write
        // into a short wait instead of a `SQLITE_BUSY_SNAPSHOT` failure that would drop the page.
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let prev_floor = if reconcile_deletions {
            read_history_floor_in_tx(&tx, workspace, channel)?
        } else {
            None
        };
        let same = SameRevision::SkipIfUpdatedSince(fetched_at);
        for message in messages {
            upsert_message_in_tx(&tx, workspace, channel, message, same)?;
        }
        let tombstoned = if reconcile_deletions {
            tombstone_absent_from_page(&tx, workspace, channel, messages, fetched_at)?
        } else {
            0
        };
        if reconcile_deletions && let Some((page_min, page_max)) = channel_level_ts_bounds(messages)
        {
            match prev_floor {
                None => {
                    write_history_floor_in_tx(
                        &tx,
                        workspace,
                        channel,
                        &HistoryFloorRow {
                            floor: page_min.clone(),
                            tail: page_max.clone(),
                            prev: None,
                            tail_verified: may_verify_tail,
                        },
                    )?;
                }
                Some(cur) => {
                    if contiguous_anchor.is_some_and(|anchor| {
                        anchor >= &cur.floor && (page_min <= &cur.tail || anchor <= &cur.tail)
                    }) {
                        let raw_floor = if page_min < &cur.floor {
                            page_min.clone()
                        } else {
                            cur.floor.clone()
                        };
                        let (next_floor, next_prev) = merge_prev_run(raw_floor, cur.prev);
                        let next_tail = if page_max > &cur.tail {
                            page_max.clone()
                        } else {
                            cur.tail.clone()
                        };
                        let tail_verified = if next_tail > cur.tail {
                            cur.tail_verified && may_verify_tail
                        } else {
                            cur.tail_verified
                        };
                        write_history_floor_in_tx(
                            &tx,
                            workspace,
                            channel,
                            &HistoryFloorRow {
                                floor: next_floor,
                                tail: next_tail,
                                prev: next_prev,
                                tail_verified,
                            },
                        )?;
                    } else if page_min > &cur.tail {
                        // Offline gap: the newest page's oldest row is strictly newer than the
                        // previously known contiguous tail, so older stored rows fall below the
                        // floor and will not be crossed silently. Remember the previous proven run
                        // `[cur.floor, cur.tail]` so paging back to `cur.tail` drops `floor` to
                        // `cur.floor` in one step.
                        write_history_floor_in_tx(
                            &tx,
                            workspace,
                            channel,
                            &HistoryFloorRow {
                                floor: page_min.clone(),
                                tail: page_max.clone(),
                                prev: Some((cur.floor, cur.tail)),
                                tail_verified: may_verify_tail,
                            },
                        )?;
                    } else if page_max >= &cur.floor {
                        // Overlaps `[cur.floor, cur.tail]`: union is contiguous, and verifies the
                        // tail only when fetched as an unanchored recent history page that reaches
                        // at least `cur.tail` (an older overlapping page ending before `cur.tail`
                        // cannot prove the tail is gap-free).
                        let raw_floor = if page_min < &cur.floor {
                            page_min.clone()
                        } else {
                            cur.floor.clone()
                        };
                        let (next_floor, next_prev) = merge_prev_run(raw_floor, cur.prev.clone());
                        let next_tail = if page_max > &cur.tail {
                            page_max.clone()
                        } else {
                            cur.tail.clone()
                        };
                        let next_verified = if next_tail > cur.tail {
                            may_verify_tail && (cur.tail_verified || contiguous_anchor.is_none())
                        } else {
                            cur.tail_verified
                                || (contiguous_anchor.is_none()
                                    && may_verify_tail
                                    && page_max >= &cur.tail)
                        };
                        if next_floor != cur.floor
                            || next_tail != cur.tail
                            || next_prev != cur.prev
                            || next_verified != cur.tail_verified
                        {
                            write_history_floor_in_tx(
                                &tx,
                                workspace,
                                channel,
                                &HistoryFloorRow {
                                    floor: next_floor,
                                    tail: next_tail,
                                    prev: next_prev,
                                    tail_verified: next_verified,
                                },
                            )?;
                        }
                    } else if !cur.tail_verified
                        && cur.floor == cur.tail
                        && contiguous_anchor.is_none()
                        && may_verify_tail
                    {
                        // A single unverified live/preview message (e.g. a deleted preview) must
                        // not strand a fresh top-of-channel history page whose newest row is older.
                        write_history_floor_in_tx(
                            &tx,
                            workspace,
                            channel,
                            &HistoryFloorRow {
                                floor: page_min.clone(),
                                tail: page_max.clone(),
                                prev: None,
                                tail_verified: true,
                            },
                        )?;
                    }
                    // Otherwise (`page_max < cur.floor` without a contiguous anchor): disjoint
                    // older page; keep `[cur.floor, cur.tail]` unchanged.
                }
            }
        }
        tx.commit()?;
        self.bump_message_revision();
        Ok(tombstoned)
    }

    /// Forgets the current state of ephemeral messages ("Only visible to you", like Giphy's
    /// preview): Slack keeps no copy, so one left from a past session would otherwise show
    /// forever. Their revisions stay in the log. Returns how many were dropped.
    pub fn drop_ephemeral(&mut self, workspace: &TeamId) -> Result<usize> {
        self.ensure_writable()?;
        let n = self.conn.execute(
            "DELETE FROM message_current
             WHERE workspace_id = ?1 AND typeof(json) = 'text'
               AND json_valid(json) = 1
               AND json_extract(json, '$.is_ephemeral') = 1",
            params![workspace.as_str()],
        )?;
        if n > 0 {
            self.bump_message_revision();
        }
        Ok(n)
    }

    /// Records a `message_deleted` as a tombstone revision carrying the prior content
    /// (`previous`, else the current stored state). Nothing is removed.
    ///
    /// `event_ts` keys the tombstone; when absent the current time is used.
    pub fn record_deletion(
        &mut self,
        workspace: &TeamId,
        channel: &ChannelId,
        deleted_ts: &Ts,
        event_ts: Option<&Ts>,
        previous: Option<&Message>,
    ) -> Result<()> {
        self.ensure_writable()?;
        // Acquire the write lock up front (`IMMEDIATE`) so reading `message_current` before
        // upserting cannot fail with `SQLITE_BUSY_SNAPSHOT` under concurrent WAL writers.
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        record_deletion_in_tx(&tx, workspace, channel, deleted_ts, event_ts, previous)?;
        tx.commit()?;
        self.bump_message_revision();
        Ok(())
    }

    /// Up to `limit` channel-level messages (roots, plain messages, thread broadcasts) older
    /// than `before` (newest when `None`), oldest first. Deleted messages are included.
    pub fn channel_history(
        &self,
        workspace: &TeamId,
        channel: &ChannelId,
        before: Option<&Ts>,
        limit: usize,
    ) -> Result<Vec<StoredMessage>> {
        let before_key = before.map_or(i64::MAX, ts_key);
        let mut stmt = self.conn.prepare_cached(
            "SELECT channel_id, json, deleted FROM (
                 SELECT channel_id, json, deleted, ts_key FROM message_current
                 WHERE workspace_id = ?1 AND channel_id = ?2 AND ts_key < ?3
                   AND (thread_ts IS NULL OR thread_ts = ts OR subtype IN (?4, ?5))
                 ORDER BY ts_key DESC LIMIT ?6)
             ORDER BY ts_key ASC",
        )?;
        let rows = stmt.query_map(
            params![
                workspace.as_str(),
                channel.as_str(),
                before_key,
                MessageSubtype::ThreadBroadcast.as_str(),
                MessageSubtype::ReplyBroadcast.as_str(),
                super::sql_limit(limit),
            ],
            raw_row,
        )?;
        collect(rows)
    }

    /// Up to `limit` channel-level messages (roots, plain messages, thread broadcasts) strictly
    /// newer than `after`, oldest first. Deleted messages are included.
    pub fn channel_history_after(
        &self,
        workspace: &TeamId,
        channel: &ChannelId,
        after: &Ts,
        limit: usize,
    ) -> Result<Vec<StoredMessage>> {
        let after_key = ts_key(after);
        let mut stmt = self.conn.prepare_cached(
            "SELECT channel_id, json, deleted FROM message_current
             WHERE workspace_id = ?1 AND channel_id = ?2 AND ts_key > ?3
               AND (thread_ts IS NULL OR thread_ts = ts OR subtype IN (?4, ?5))
             ORDER BY ts_key ASC LIMIT ?6",
        )?;
        let rows = stmt.query_map(
            params![
                workspace.as_str(),
                channel.as_str(),
                after_key,
                MessageSubtype::ThreadBroadcast.as_str(),
                MessageSubtype::ReplyBroadcast.as_str(),
                super::sql_limit(limit),
            ],
            raw_row,
        )?;
        collect(rows)
    }

    /// The oldest stored channel-level message `ts` in `channel` (roots, plain messages, thread
    /// broadcasts; deleted rows included so deletion tombstones stay part of the contiguous span).
    pub fn oldest_channel_message(
        &self,
        workspace: &TeamId,
        channel: &ChannelId,
    ) -> Result<Option<Ts>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT ts FROM message_current
             WHERE workspace_id = ?1 AND channel_id = ?2
               AND (thread_ts IS NULL OR thread_ts = ts OR subtype IN (?3, ?4))
             ORDER BY ts_key ASC LIMIT 1",
        )?;
        let row: Option<String> = stmt
            .query_row(
                params![
                    workspace.as_str(),
                    channel.as_str(),
                    MessageSubtype::ThreadBroadcast.as_str(),
                    MessageSubtype::ReplyBroadcast.as_str(),
                ],
                |r| r.get(0),
            )
            .optional()?;
        Ok(row.map(Ts::from))
    }

    /// The newest stored channel-level message `ts` in `channel` (roots, plain messages, thread
    /// broadcasts; deleted rows included).
    pub fn newest_channel_message(
        &self,
        workspace: &TeamId,
        channel: &ChannelId,
    ) -> Result<Option<Ts>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT ts FROM message_current
             WHERE workspace_id = ?1 AND channel_id = ?2
               AND (thread_ts IS NULL OR thread_ts = ts OR subtype IN (?3, ?4))
             ORDER BY ts_key DESC LIMIT 1",
        )?;
        let row: Option<String> = stmt
            .query_row(
                params![
                    workspace.as_str(),
                    channel.as_str(),
                    MessageSubtype::ThreadBroadcast.as_str(),
                    MessageSubtype::ReplyBroadcast.as_str(),
                ],
                |r| r.get(0),
            )
            .optional()?;
        Ok(row.map(Ts::from))
    }

    /// The persisted contiguous history floor `F` of `channel`, if known: every channel-level
    /// message Slack has with `ts >= F` (up to the verified tail) is stored. `None` when no
    /// contiguous history page has been written (e.g. only stray thread roots or tombstones exist).
    pub fn history_floor(&self, workspace: &TeamId, channel: &ChannelId) -> Result<Option<Ts>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT floor_ts FROM channel_history_floor
             WHERE workspace_id = ?1 AND channel_id = ?2",
        )?;
        let row: Option<String> = stmt
            .query_row(params![workspace.as_str(), channel.as_str()], |r| r.get(0))
            .optional()?;
        Ok(row.map(Ts::from))
    }

    /// The persisted verified contiguous tail `ts` of `channel`, if known.
    pub fn history_tail(&self, workspace: &TeamId, channel: &ChannelId) -> Result<Option<Ts>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT tail_ts FROM channel_history_floor
             WHERE workspace_id = ?1 AND channel_id = ?2",
        )?;
        let row: Option<String> = stmt
            .query_row(params![workspace.as_str(), channel.as_str()], |r| r.get(0))
            .optional()?;
        Ok(row.map(Ts::from))
    }

    /// The persisted contiguous history bounds (`floor`, `tail`, `tail_verified`) of `channel`,
    /// if known. `None` when no contiguous history page has been written.
    pub fn history_floor_state(
        &self,
        workspace: &TeamId,
        channel: &ChannelId,
    ) -> Result<Option<HistoryFloorState>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT floor_ts, tail_ts, tail_verified FROM channel_history_floor
             WHERE workspace_id = ?1 AND channel_id = ?2",
        )?;
        let row = stmt
            .query_row(params![workspace.as_str(), channel.as_str()], |r| {
                let floor: String = r.get(0)?;
                let tail: String = r.get(1)?;
                let verified: i64 = r.get(2)?;
                Ok(HistoryFloorState {
                    floor: Ts::from(floor),
                    tail: Ts::from(tail),
                    tail_verified: verified != 0,
                })
            })
            .optional()?;
        Ok(row)
    }

    /// Marks every verified channel in `workspace` as having an unverified tail (called on every
    /// RTM `Connected`): until a `conversations.history` page (or `client.counts` confirmation)
    /// verifies a channel, live [`Self::upsert_messages`] calls will not advance its `tail_ts`
    /// across a disconnect/restart gap.
    pub fn mark_history_tails_unverified(&mut self, workspace: &TeamId) -> Result<()> {
        self.ensure_writable()?;
        let mut stmt = self.conn.prepare_cached(
            "UPDATE channel_history_floor SET tail_verified = 0
             WHERE workspace_id = ?1 AND tail_verified = 1",
        )?;
        stmt.execute(params![workspace.as_str()])?;
        Ok(())
    }

    /// Marks `channel`'s persisted `tail_ts` as verified (e.g. `client.counts` confirmed no
    /// messages newer than `tail_ts` arrived while disconnected).
    pub fn mark_history_tail_verified(
        &mut self,
        workspace: &TeamId,
        channel: &ChannelId,
    ) -> Result<()> {
        self.ensure_writable()?;
        let mut stmt = self.conn.prepare_cached(
            "UPDATE channel_history_floor SET tail_verified = 1
             WHERE workspace_id = ?1 AND channel_id = ?2",
        )?;
        stmt.execute(params![workspace.as_str(), channel.as_str()])?;
        Ok(())
    }

    /// Like [`Self::channel_history`], bounded below by the channel's contiguous floor `F` so
    /// live-transcript paging stops at `F` and never silently crosses gaps into stray thread
    /// roots, tombstones, or older backfill spans. Returns empty when no floor is known.
    pub fn contiguous_channel_history(
        &self,
        workspace: &TeamId,
        channel: &ChannelId,
        before: Option<&Ts>,
        limit: usize,
    ) -> Result<Vec<StoredMessage>> {
        let Some(floor_key) = self.history_floor_key(workspace, channel)? else {
            return Ok(Vec::new());
        };
        let before_key = before.map_or(i64::MAX, ts_key);
        if before_key <= floor_key {
            return Ok(Vec::new());
        }
        let mut stmt = self.conn.prepare_cached(
            "SELECT channel_id, json, deleted FROM (
                 SELECT channel_id, json, deleted, ts_key FROM message_current
                 WHERE workspace_id = ?1 AND channel_id = ?2
                   AND ts_key >= ?3 AND ts_key < ?4
                   AND (thread_ts IS NULL OR thread_ts = ts OR subtype IN (?5, ?6))
                 ORDER BY ts_key DESC LIMIT ?7)
             ORDER BY ts_key ASC",
        )?;
        let rows = stmt.query_map(
            params![
                workspace.as_str(),
                channel.as_str(),
                floor_key,
                before_key,
                MessageSubtype::ThreadBroadcast.as_str(),
                MessageSubtype::ReplyBroadcast.as_str(),
                super::sql_limit(limit),
            ],
            raw_row,
        )?;
        collect(rows)
    }

    /// Like [`Self::channel_history_after`], bounded below by the channel's contiguous floor `F`
    /// so detached local forward paging never reads stored islands below `F`.
    pub fn contiguous_channel_history_after(
        &self,
        workspace: &TeamId,
        channel: &ChannelId,
        after: &Ts,
        limit: usize,
    ) -> Result<Vec<StoredMessage>> {
        let Some(floor_key) = self.history_floor_key(workspace, channel)? else {
            return Ok(Vec::new());
        };
        let after_key = ts_key(after);
        let mut stmt = self.conn.prepare_cached(
            "SELECT channel_id, json, deleted FROM message_current
             WHERE workspace_id = ?1 AND channel_id = ?2
               AND ts_key >= ?3 AND ts_key > ?4
               AND (thread_ts IS NULL OR thread_ts = ts OR subtype IN (?5, ?6))
             ORDER BY ts_key ASC LIMIT ?7",
        )?;
        let rows = stmt.query_map(
            params![
                workspace.as_str(),
                channel.as_str(),
                floor_key,
                after_key,
                MessageSubtype::ThreadBroadcast.as_str(),
                MessageSubtype::ReplyBroadcast.as_str(),
                super::sql_limit(limit),
            ],
            raw_row,
        )?;
        collect(rows)
    }

    /// Like [`Self::count_channel_messages_in_range`], counting only channel-level rows at or
    /// above the channel's contiguous floor `F`. Returns `0` when no floor is known.
    pub fn count_contiguous_channel_messages_in_range(
        &self,
        workspace: &TeamId,
        channel: &ChannelId,
        min_ts: &Ts,
        before: Option<&Ts>,
        limit: usize,
    ) -> Result<usize> {
        let Some(floor_key) = self.history_floor_key(workspace, channel)? else {
            return Ok(0);
        };
        let min_key = ts_key(min_ts).max(floor_key);
        let before_key = before.map_or(i64::MAX, ts_key);
        if before_key <= min_key {
            return Ok(0);
        }
        let mut stmt = self.conn.prepare_cached(
            "SELECT COUNT(*) FROM (
                 SELECT 1 FROM message_current
                 WHERE workspace_id = ?1 AND channel_id = ?2
                   AND ts_key >= ?3 AND ts_key < ?4
                   AND (thread_ts IS NULL OR thread_ts = ts OR subtype IN (?5, ?6))
                 LIMIT ?7
             )",
        )?;
        let count: i64 = stmt.query_row(
            params![
                workspace.as_str(),
                channel.as_str(),
                min_key,
                before_key,
                MessageSubtype::ThreadBroadcast.as_str(),
                MessageSubtype::ReplyBroadcast.as_str(),
                super::sql_limit(limit),
            ],
            |r| r.get(0),
        )?;
        Ok(usize::try_from(count).unwrap_or(0))
    }

    fn history_floor_key(&self, workspace: &TeamId, channel: &ChannelId) -> Result<Option<i64>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT floor_key FROM channel_history_floor
             WHERE workspace_id = ?1 AND channel_id = ?2",
        )?;
        Ok(stmt
            .query_row(params![workspace.as_str(), channel.as_str()], |r| r.get(0))
            .optional()?)
    }

    /// Count stored channel-level messages with `min_ts <= ts < before`, capped at `limit`,
    /// without decoding JSON payloads.
    pub fn count_channel_messages_in_range(
        &self,
        workspace: &TeamId,
        channel: &ChannelId,
        min_ts: &Ts,
        before: Option<&Ts>,
        limit: usize,
    ) -> Result<usize> {
        let min_key = ts_key(min_ts);
        let before_key = before.map_or(i64::MAX, ts_key);
        let mut stmt = self.conn.prepare_cached(
            "SELECT COUNT(*) FROM (
                 SELECT 1 FROM message_current
                 WHERE workspace_id = ?1 AND channel_id = ?2
                   AND ts_key >= ?3 AND ts_key < ?4
                   AND (thread_ts IS NULL OR thread_ts = ts OR subtype IN (?5, ?6))
                 LIMIT ?7
             )",
        )?;
        let count: i64 = stmt.query_row(
            params![
                workspace.as_str(),
                channel.as_str(),
                min_key,
                before_key,
                MessageSubtype::ThreadBroadcast.as_str(),
                MessageSubtype::ReplyBroadcast.as_str(),
                super::sql_limit(limit),
            ],
            |r| r.get(0),
        )?;
        Ok(usize::try_from(count).unwrap_or(0))
    }

    /// Read the current stored rows for `tss` in `channel` (deleted tombstones included),
    /// used to refresh visible rows of a detached local window on `StoreChanged`.
    pub fn messages_by_ts(
        &self,
        workspace: &TeamId,
        channel: &ChannelId,
        tss: &[Ts],
    ) -> Result<Vec<StoredMessage>> {
        if tss.is_empty() {
            return Ok(Vec::new());
        }
        let mut out = Vec::with_capacity(tss.len());
        self.with_read_tx(|tx| {
            for chunk in tss.chunks(500) {
                let mut sql = String::from(
                    "SELECT channel_id, json, deleted FROM message_current
                     WHERE workspace_id = ?1 AND channel_id = ?2 AND ts IN (",
                );
                for (i, _) in chunk.iter().enumerate() {
                    if i > 0 {
                        sql.push(',');
                    }
                    use std::fmt::Write as _;
                    let _ = write!(sql, "?{}", i + 3);
                }
                sql.push(')');
                let mut stmt = tx.prepare(&sql)?;
                let mut values: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(chunk.len() + 2);
                let ws_s = workspace.as_str();
                let ch_s = channel.as_str();
                values.push(&ws_s);
                values.push(&ch_s);
                let ts_strs: Vec<&str> = chunk.iter().map(Ts::as_str).collect();
                for ts_s in &ts_strs {
                    values.push(ts_s);
                }
                let rows = stmt.query_map(rusqlite::params_from_iter(values), raw_row)?;
                for row in rows {
                    if let Some(msg) = decode_or_skip(row?) {
                        out.push(msg);
                    }
                }
            }
            Ok(())
        })?;
        Ok(out)
    }

    /// Each of `channels`' newest undeleted channel-level message (roots, plain messages and
    /// thread broadcasts; replies excluded), using the `(workspace_id, channel_id, ts_key)` index
    /// directly (`ORDER BY ts_key DESC LIMIT 1` per channel) inside a single read snapshot so
    /// large DM histories are never scanned by a window function.
    pub fn latest_messages(
        &self,
        workspace: &TeamId,
        channels: &[ChannelId],
    ) -> Result<HashMap<ChannelId, StoredMessage>> {
        if channels.is_empty() {
            return Ok(HashMap::new());
        }
        self.with_read_tx(|tx| {
            let mut stmt = tx.prepare_cached(
                "SELECT channel_id, json, deleted FROM message_current
                 WHERE workspace_id = ?1 AND channel_id = ?2
                   AND deleted = 0
                   AND (thread_ts IS NULL OR thread_ts = ts OR subtype IN (?3, ?4))
                 ORDER BY ts_key DESC LIMIT 1",
            )?;
            let thread_broadcast = MessageSubtype::ThreadBroadcast.as_str();
            let reply_broadcast = MessageSubtype::ReplyBroadcast.as_str();
            let ws = workspace.as_str();
            let mut out = HashMap::with_capacity(channels.len());
            for channel in channels {
                let row = stmt
                    .query_row(
                        params![ws, channel.as_str(), thread_broadcast, reply_broadcast],
                        raw_row,
                    )
                    .optional()?;
                if let Some(message) = row.and_then(decode_or_skip) {
                    out.insert(channel.clone(), message);
                }
            }
            Ok(out)
        })
    }

    /// Up to `limit` newest undeleted messages sent by `user` across all conversations in
    /// `workspace`, newest first (used to populate Drafts & sent -> Sent across restarts).
    pub fn recent_messages_by_user(
        &self,
        workspace: &TeamId,
        user: &UserId,
        limit: usize,
    ) -> Result<Vec<StoredMessage>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT channel_id, json, deleted FROM message_current
             WHERE workspace_id = ?1 AND user_id = ?2 AND deleted = 0
             ORDER BY ts_key DESC LIMIT ?3",
        )?;
        let rows = stmt.query_map(
            params![workspace.as_str(), user.as_str(), super::sql_limit(limit)],
            raw_row,
        )?;
        collect(rows)
    }

    /// Which of `channels` have at least one stored message, deleted ones included: the
    /// DM-list preview backfill fetches only the conversations this leaves out.
    pub fn channels_with_messages(
        &self,
        workspace: &TeamId,
        channels: &[ChannelId],
    ) -> Result<HashSet<ChannelId>> {
        if channels.is_empty() {
            return Ok(HashSet::new());
        }
        let mut out = HashSet::new();
        query_in_chunks(
            &self.conn,
            workspace,
            channels,
            ChannelId::as_str,
            "SELECT DISTINCT channel_id FROM message_current
             WHERE workspace_id = ?1 AND channel_id",
            |r| r.get::<_, String>(0),
            |ch| {
                out.insert(ChannelId::from(ch));
            },
        )?;
        Ok(out)
    }

    /// A thread's root and replies, oldest first.
    pub fn thread_replies(
        &self,
        workspace: &TeamId,
        channel: &ChannelId,
        thread_ts: &Ts,
    ) -> Result<Vec<StoredMessage>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT channel_id, json, deleted FROM message_current
             WHERE workspace_id = ?1 AND channel_id = ?2 AND (ts = ?3 OR thread_ts = ?3)
             ORDER BY ts_key ASC",
        )?;
        let rows = stmt.query_map(
            params![workspace.as_str(), channel.as_str(), thread_ts.as_str()],
            raw_row,
        )?;
        collect(rows)
    }

    /// Every revision of a message, in the order observed.
    pub fn revisions(
        &self,
        workspace: &TeamId,
        channel: &ChannelId,
        ts: &Ts,
    ) -> Result<Vec<Revision>> {
        self.with_read_tx(|conn| {
            let mut stmt = conn.prepare_cached(
                "SELECT edit_ts, deleted, json FROM message_revision
                 WHERE workspace_id = ?1 AND channel_id = ?2 AND ts = ?3
                 ORDER BY recorded_at, edit_ts",
            )?;
            let rows = stmt.query_map(
                params![workspace.as_str(), channel.as_str(), ts.as_str()],
                raw_revision_row,
            )?;
            let mut out = Vec::new();
            for row in rows {
                if let Some(rev) = decode_revision_or_skip(row?) {
                    out.push(rev);
                }
            }
            if out.is_empty() {
                let mut cur_stmt = conn.prepare_cached(
                    "SELECT edit_ts, deleted, json FROM message_current
                     WHERE workspace_id = ?1 AND channel_id = ?2 AND ts = ?3",
                )?;
                let current = cur_stmt
                    .query_row(
                        params![workspace.as_str(), channel.as_str(), ts.as_str()],
                        raw_revision_row,
                    )
                    .optional()?;
                if let Some(raw) = current
                    && let Some(rev) = decode_revision_or_skip(raw)
                {
                    out.push(rev);
                }
            }
            Ok(out)
        })
    }

    /// Archived thread roots (`reply_count > 0`, undeleted), newest first, optionally scoped
    /// to a single `channel`.
    pub fn recent_threads(
        &self,
        workspace: &TeamId,
        channel: Option<&ChannelId>,
        limit: usize,
    ) -> Result<Vec<StoredMessage>> {
        // Use bare `reply_count > 0` (not `COALESCE(reply_count, 0) > 0`) so SQLite uses
        // V8's partial index `message_current_threads (workspace_id, ts_key DESC) WHERE
        // reply_count > 0 AND deleted = 0`.
        match channel {
            Some(ch) => {
                let mut stmt = self.conn.prepare_cached(
                    "SELECT channel_id, json, deleted FROM message_current
                     WHERE workspace_id = ?1 AND channel_id = ?2 AND deleted = 0
                       AND reply_count > 0
                     ORDER BY ts_key DESC LIMIT ?3",
                )?;
                let rows = stmt.query_map(
                    params![workspace.as_str(), ch.as_str(), super::sql_limit(limit)],
                    raw_row,
                )?;
                collect(rows)
            }
            None => {
                let mut stmt = self.conn.prepare_cached(RECENT_THREADS_WORKSPACE_SQL)?;
                let rows = stmt.query_map(
                    params![workspace.as_str(), super::sql_limit(limit)],
                    raw_row,
                )?;
                collect(rows)
            }
        }
    }
}

/// [`Store::record_deletion`] inside `tx`; the caller's transaction bumps the revision once.
fn record_deletion_in_tx(
    tx: &Transaction<'_>,
    workspace: &TeamId,
    channel: &ChannelId,
    deleted_ts: &Ts,
    event_ts: Option<&Ts>,
    previous: Option<&Message>,
) -> Result<()> {
    archive_current_as_revision(tx, workspace, channel, deleted_ts)?;
    let mut prior = match previous {
        Some(m) => m.clone(),
        None => {
            let mut stmt = tx.prepare_cached(
                "SELECT json FROM message_current
                     WHERE workspace_id = ?1 AND channel_id = ?2 AND ts = ?3",
            )?;
            let stored: Option<rusqlite::Result<String>> = stmt
                .query_row(
                    params![workspace.as_str(), channel.as_str(), deleted_ts.as_str()],
                    |r| Ok(decode_json_value(r.get_ref(0)?)),
                )
                .optional()?;
            match stored {
                Some(Ok(json)) => match serde_json::from_str(&json) {
                    Ok(message) => message,
                    Err(error) => {
                        tracing::warn!(
                            %error,
                            channel = %channel,
                            ts = %deleted_ts,
                            "corrupt stored message JSON during deletion; recording tombstone"
                        );
                        Message::default()
                    }
                },
                Some(Err(error)) => {
                    tracing::warn!(
                        %error,
                        channel = %channel,
                        ts = %deleted_ts,
                        "corrupt stored message payload during deletion; recording tombstone"
                    );
                    Message::default()
                }
                None => Message::default(),
            }
        }
    };
    prior.ts = deleted_ts.clone();
    let edit_ts = event_ts.map_or_else(now_ts, |t| t.as_str().to_owned());
    let json = serde_json::to_string(&prior)?;
    let stored_json = encode_json_value(&json, is_ephemeral_message(&prior));
    let write = MessageWrite {
        workspace,
        channel,
        message: &prior,
        edit_ts: &edit_ts,
        deleted: true,
        json: &stored_json,
    };
    insert_revision(tx, &write)?;
    write_current(tx, &write, true)?;
    Ok(())
}

/// What a write does with the current row when the incoming message carries the same revision
/// key (`edited.ts`) as the stored copy.
#[derive(Clone, Copy)]
enum SameRevision {
    /// A live observation: the incoming copy replaces the row.
    Replace,
    /// A page requested at `fetched_at` (unix seconds): a row updated at or after that moment
    /// was written by a live event the page predates, so the page's copy is skipped. Rows updated
    /// within the request's own second are skipped too: `updated_at` has second resolution, and
    /// keeping an equally fresh copy costs nothing while the next fetch still corrects it.
    SkipIfUpdatedSince(i64),
}

impl SameRevision {
    /// Whether the incoming copy (revision key `edit_ts`) replaces the stored, undeleted row
    /// (revision key `current_edit`, last written at `updated_at`).
    fn replaces(&self, edit_ts: &str, current_edit: &str, updated_at: i64) -> bool {
        match Ts::from(edit_ts).cmp(&Ts::from(current_edit)) {
            Ordering::Less => false,
            Ordering::Greater => true,
            Ordering::Equal => match self {
                Self::Replace => true,
                Self::SkipIfUpdatedSince(fetched_at) => updated_at < *fetched_at,
            },
        }
    }
}

/// Tombstones the stored top-level messages inside the page's `[oldest, newest]` span that the
/// page omits (see [`Store::upsert_history_page`]). Rows written at or after `fetched_at` are
/// left alone, as are rows whose JSON no longer parses (nothing is tombstoned on a guess).
/// Returns how many were tombstoned.
fn tombstone_absent_from_page(
    tx: &Transaction<'_>,
    workspace: &TeamId,
    channel: &ChannelId,
    page: &[Message],
    fetched_at: i64,
) -> Result<usize> {
    // Only compute the reconciliation span from valid timestamps; an empty or malformed `ts`
    // must never collapse `oldest` to 0 and mass-tombstone older channel history.
    let mut keys = page.iter().filter_map(|m| parse_ts_key(&m.ts));
    let Some(first) = keys.next() else {
        return Ok(0);
    };
    let (oldest, newest) = keys.fold((first, first), |(lo, hi), key| (lo.min(key), hi.max(key)));
    let in_page: HashSet<&str> = page.iter().map(|m| m.ts.as_str()).collect();
    let absent: Vec<String> = {
        let mut stmt = tx.prepare_cached(
            "SELECT ts FROM message_current
             WHERE workspace_id = ?1 AND channel_id = ?2 AND deleted = 0
               AND ts_key BETWEEN ?3 AND ?4
               AND (thread_ts IS NULL OR thread_ts = ts OR subtype IN ('thread_broadcast', 'reply_broadcast'))
               AND updated_at < ?5",
        )?;
        let rows = stmt.query_map(
            params![
                workspace.as_str(),
                channel.as_str(),
                oldest,
                newest,
                fetched_at
            ],
            |r| r.get::<_, String>(0),
        )?;
        let mut out = Vec::new();
        for ts in rows {
            let ts = ts?;
            if !in_page.contains(ts.as_str()) {
                out.push(ts);
            }
        }
        out
    };
    let mut tombstoned = 0;
    for ts in absent {
        let stored = stored_message_json(tx, workspace, channel, &ts)?;
        let Ok(message) = serde_json::from_str::<Message>(&stored) else {
            continue;
        };
        if message.hidden || is_ephemeral_message(&message) {
            continue;
        }
        record_deletion_in_tx(tx, workspace, channel, &Ts::from(ts), None, Some(&message))?;
        tombstoned += 1;
    }
    Ok(tombstoned)
}

/// The decoded `json` of one stored message (empty when the row is gone).
fn stored_message_json(
    tx: &Transaction<'_>,
    workspace: &TeamId,
    channel: &ChannelId,
    ts: &str,
) -> Result<String> {
    let mut stmt = tx.prepare_cached(
        "SELECT json FROM message_current
         WHERE workspace_id = ?1 AND channel_id = ?2 AND ts = ?3",
    )?;
    Ok(stmt
        .query_row(params![workspace.as_str(), channel.as_str(), ts], |r| {
            Ok(decode_json_value(r.get_ref(0)?).unwrap_or_default())
        })
        .optional()?
        .unwrap_or_default())
}

/// Workspace-wide `recent_threads` query, shared with tests to assert `EXPLAIN QUERY PLAN`
/// hits the V8 partial index `message_current_threads`.
pub(super) const RECENT_THREADS_WORKSPACE_SQL: &str =
    "SELECT channel_id, json, deleted FROM message_current
 WHERE workspace_id = ?1 AND deleted = 0
   AND reply_count > 0
 ORDER BY ts_key DESC LIMIT ?2";

pub(super) fn is_ephemeral_message(message: &Message) -> bool {
    message.is_ephemeral
        || message
            .extra
            .get("is_ephemeral")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
}

/// Compress JSON payloads >= 160 bytes with fast zlib when it saves space (unless `force_text`,
/// used for ephemeral messages so `json_extract(json, '$.is_ephemeral')` stays index-free).
pub(super) fn encode_json_value(json: &str, force_text: bool) -> SqlValue {
    if !force_text && json.len() >= 160 {
        let mut enc = ZlibEncoder::new(Vec::with_capacity(json.len() / 2), Compression::fast());
        if enc.write_all(json.as_bytes()).is_ok()
            && let Ok(compressed) = enc.finish()
            && compressed.len() + 16 < json.len()
        {
            return SqlValue::Blob(compressed);
        }
    }
    SqlValue::Text(json.to_owned())
}

/// Decode a `json` column stored as either legacy UTF-8 `TEXT` or zlib-compressed `BLOB`.
pub(crate) fn decode_json_value(val: ValueRef<'_>) -> rusqlite::Result<String> {
    match val {
        ValueRef::Text(bytes) => std::str::from_utf8(bytes)
            .map(str::to_owned)
            .map_err(|e| rusqlite::Error::Utf8Error(0, e)),
        ValueRef::Blob(bytes) => {
            let mut dec = ZlibDecoder::new(bytes);
            let mut out = String::new();
            dec.read_to_string(&mut out).map_err(|e| {
                rusqlite::Error::FromSqlConversionFailure(
                    0,
                    rusqlite::types::Type::Blob,
                    Box::new(e),
                )
            })?;
            Ok(out)
        }
        other => Err(rusqlite::Error::InvalidColumnType(
            0,
            "json".to_owned(),
            other.data_type(),
        )),
    }
}

/// Snapshot the existing `message_current` row into `message_revision` before an edit or deletion
/// replaces it, preserving the original content verbatim in the append-only log.
fn archive_current_as_revision(
    tx: &Transaction<'_>,
    workspace: &TeamId,
    channel: &ChannelId,
    ts: &Ts,
) -> Result<()> {
    let mut stmt = tx.prepare_cached(
        "INSERT OR IGNORE INTO message_revision
             (workspace_id, channel_id, ts, edit_ts, user_id, thread_ts, subtype, text, deleted,
              json, created_at, recorded_at)
         SELECT workspace_id, channel_id, ts, edit_ts, user_id, thread_ts, subtype, text, deleted,
                json, created_at, updated_at
         FROM message_current
         WHERE workspace_id = ?1 AND channel_id = ?2 AND ts = ?3",
    )?;
    stmt.execute(params![workspace.as_str(), channel.as_str(), ts.as_str()])?;
    Ok(())
}

fn insert_revision(tx: &Transaction<'_>, w: &MessageWrite<'_>) -> Result<()> {
    let mut stmt = tx.prepare_cached(
        "INSERT OR IGNORE INTO message_revision
             (workspace_id, channel_id, ts, edit_ts, user_id, thread_ts, subtype, text, deleted,
              json, created_at, recorded_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
    )?;
    stmt.execute(params![
        w.workspace.as_str(),
        w.channel.as_str(),
        w.message.ts.as_str(),
        w.edit_ts,
        w.message.user.as_ref().map(|u| u.as_str()),
        w.message.thread_ts.as_ref().map(|t| t.as_str()),
        w.message.subtype.as_ref().map(|s| s.as_str()),
        w.message.text,
        w.deleted,
        w.json,
        w.message.ts.secs(),
        now_epoch_secs(),
    ])?;
    Ok(())
}

fn write_current(tx: &Transaction<'_>, w: &MessageWrite<'_>, existed: bool) -> Result<()> {
    let file_names = w
        .message
        .files
        .iter()
        .flat_map(|f| [f.name.as_deref(), f.title.as_deref()])
        .flatten()
        .collect::<Vec<_>>()
        .join(" ");
    let file_transcripts =
        file_transcripts::compute_message_file_transcripts(tx, w.workspace, &w.message.files)?;
    let has_link = w.message.text.contains("http://")
        || w.message.text.contains("https://")
        || w.message
            .attachments
            .iter()
            .any(|a| a.from_url.is_some() || a.title_link.is_some());
    let has_reaction = !w.message.reactions.is_empty();
    let message_id: i64 = {
        let mut stmt = tx.prepare_cached(
            "INSERT INTO message_current
                 (workspace_id, channel_id, ts, ts_key, edit_ts, user_id, thread_ts, subtype, text,
                  file_names, file_transcripts, deleted, has_link, has_file, has_reaction,
                  is_pinned, reply_count, json, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17,
                     ?18, ?19, ?20)
             ON CONFLICT (workspace_id, channel_id, ts) DO UPDATE SET
                 ts_key = excluded.ts_key, edit_ts = excluded.edit_ts, user_id = excluded.user_id,
                 thread_ts = excluded.thread_ts, subtype = excluded.subtype, text = excluded.text,
                 file_names = excluded.file_names, file_transcripts = excluded.file_transcripts,
                 deleted = excluded.deleted, has_link = excluded.has_link,
                 has_file = excluded.has_file, has_reaction = excluded.has_reaction,
                 is_pinned = excluded.is_pinned, reply_count = excluded.reply_count,
                 json = excluded.json, created_at = excluded.created_at,
                 updated_at = excluded.updated_at
             RETURNING id",
        )?;
        stmt.query_row(
            params![
                w.workspace.as_str(),
                w.channel.as_str(),
                w.message.ts.as_str(),
                ts_key(&w.message.ts),
                w.edit_ts,
                w.message.user.as_ref().map(|u| u.as_str()),
                w.message.thread_ts.as_ref().map(|t| t.as_str()),
                w.message.subtype.as_ref().map(|s| s.as_str()),
                w.message.text,
                file_names,
                file_transcripts,
                w.deleted,
                has_link,
                !w.message.files.is_empty(),
                has_reaction,
                !w.message.pinned_to.is_empty(),
                w.message.reply_count,
                w.json,
                w.message.ts.secs(),
                now_epoch_secs(),
            ],
            |r| r.get(0),
        )?
    };
    if existed || !w.message.files.is_empty() {
        let mut del = tx.prepare_cached("DELETE FROM message_file WHERE message_id = ?1")?;
        del.execute(params![message_id])?;
        if !w.message.files.is_empty() {
            let mut ins = tx.prepare_cached(
                "INSERT OR IGNORE INTO message_file (workspace_id, file_id, message_id)
                 VALUES (?1, ?2, ?3)",
            )?;
            for file in &w.message.files {
                if !file.id.as_str().is_empty() {
                    ins.execute(params![w.workspace.as_str(), file.id.as_str(), message_id])?;
                }
            }
        }
    }
    Ok(())
}

/// Maximum number of bind parameters per SQL `IN (?, ...)` chunk (well below SQLite's limit).
pub(super) const SQL_IN_CHUNK: usize = 500;

fn upsert_message_in_tx(
    tx: &Transaction<'_>,
    workspace: &TeamId,
    channel: &ChannelId,
    message: &Message,
    same: SameRevision,
) -> Result<()> {
    let edit_ts = message.edited.as_ref().map_or("", |e| e.ts.as_str());
    let ephemeral = is_ephemeral_message(message);
    // Normalize `extra["is_ephemeral"] = true` onto the typed field so SQLite's
    // `json_extract(json, '$.is_ephemeral')` never sees a duplicate leading `"is_ephemeral":false`.
    let json = if ephemeral && !message.is_ephemeral {
        let mut normalized = message.clone();
        normalized.is_ephemeral = true;
        normalized.extra.remove("is_ephemeral");
        serde_json::to_string(&normalized)?
    } else {
        serde_json::to_string(message)?
    };
    let stored_json = encode_json_value(&json, ephemeral);
    let current: Option<(String, bool, i64)> = {
        let mut stmt = tx.prepare_cached(
            "SELECT edit_ts, deleted, updated_at FROM message_current
             WHERE workspace_id = ?1 AND channel_id = ?2 AND ts = ?3",
        )?;
        stmt.query_row(
            params![workspace.as_str(), channel.as_str(), message.ts.as_str()],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?
    };
    let newest = match &current {
        None => true,
        Some((_, true, _)) => false,
        Some((current_edit, false, updated_at)) => {
            same.replaces(edit_ts, current_edit, *updated_at)
        }
    };
    // Avoid duplicating untouched originals in `message_revision` (cuts archive size ~65%):
    // whenever a message is edited, tombstoned, or re-observed with a different revision key,
    // archive the existing `message_current` row first and append the incoming revision.
    let needs_revision = match &current {
        None => false,
        Some((_, true, _)) => true,
        Some((current_edit, false, _)) => current_edit.as_str() != edit_ts,
    };
    let write = MessageWrite {
        workspace,
        channel,
        message,
        edit_ts,
        deleted: false,
        json: &stored_json,
    };
    if needs_revision {
        if current.is_some() {
            archive_current_as_revision(tx, workspace, channel, &message.ts)?;
        }
        insert_revision(tx, &write)?;
    }
    if newest {
        write_current(tx, &write, current.is_some())?;
    }
    Ok(())
}

pub(super) type RawRow = (String, rusqlite::Result<String>, bool);
type RawRevisionRow = (String, bool, rusqlite::Result<String>);

pub(super) fn raw_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<RawRow> {
    Ok((r.get(0)?, decode_json_value(r.get_ref(1)?), r.get(2)?))
}

pub(super) fn decode_stored_message(raw: RawRow) -> Result<StoredMessage> {
    let (channel, json, deleted) = raw;
    let json = json?;
    Ok(stored_message(
        channel,
        serde_json::from_str(&json)?,
        deleted,
    ))
}

/// [`decode_stored_message`] for reads that return many messages: a row whose zlib payload or
/// JSON no longer decodes is logged and skipped, so one stale or corrupt row cannot fail a whole
/// channel, digest or search. [`Store::message`] stays strict.
pub(super) fn decode_or_skip(raw: RawRow) -> Option<StoredMessage> {
    let (channel, json, deleted) = raw;
    let json = match json {
        Ok(json) => json,
        Err(error) => {
            tracing::warn!(%error, %channel, "skipping stored message with undecodable payload");
            return None;
        }
    };
    match serde_json::from_str(&json) {
        Ok(message) => Some(stored_message(channel, message, deleted)),
        Err(error) => {
            tracing::warn!(%error, %channel, "skipping stored message that no longer decodes");
            None
        }
    }
}

fn stored_message(channel: String, mut message: Message, deleted: bool) -> StoredMessage {
    let channel = ChannelId::from(channel);
    message.channel.get_or_insert_with(|| channel.clone());
    StoredMessage {
        channel,
        message,
        deleted,
    }
}

pub(super) fn collect(
    rows: impl Iterator<Item = rusqlite::Result<RawRow>>,
) -> Result<Vec<StoredMessage>> {
    let mut out = Vec::new();
    for row in rows {
        if let Some(message) = decode_or_skip(row?) {
            out.push(message);
        }
    }
    Ok(out)
}

fn raw_revision_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<RawRevisionRow> {
    Ok((
        r.get::<_, String>(0)?,
        r.get::<_, bool>(1)?,
        decode_json_value(r.get_ref(2)?),
    ))
}

fn decode_revision_or_skip(raw: RawRevisionRow) -> Option<Revision> {
    let (edit_ts, deleted, json) = raw;
    let json = match json {
        Ok(json) => json,
        Err(error) => {
            tracing::warn!(%error, %edit_ts, "skipping stored revision with undecodable payload");
            return None;
        }
    };
    match serde_json::from_str(&json) {
        Ok(message) => Some(Revision {
            edit_ts,
            deleted,
            message,
        }),
        Err(error) => {
            tracing::warn!(%error, %edit_ts, "skipping stored revision that no longer decodes");
            None
        }
    }
}

/// Strictly parses a Slack timestamp (`"<secs>[.<frac>]"`) into a microsecond sort key, returning
/// `None` when the seconds component is empty or non-numeric (avoiding combining an invalid
/// seconds prefix with a numeric fraction). A malformed fractional part falls back to `0` micros.
pub(crate) fn parse_ts_key(ts: &Ts) -> Option<i64> {
    let raw = ts.as_str();
    let (secs_str, frac) = raw.split_once('.').unwrap_or((raw, ""));
    if secs_str.is_empty() || !secs_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let secs: i64 = secs_str.parse().ok()?;
    let mut micros: i64 = 0;
    let mut digits = 0u32;
    for ch in frac.chars().take(6) {
        if let Some(d) = ch.to_digit(10) {
            micros = micros * 10 + i64::from(d);
            digits += 1;
        } else {
            micros = 0;
            digits = 6;
            break;
        }
    }
    while digits < 6 {
        micros *= 10;
        digits += 1;
    }
    Some(secs.saturating_mul(1_000_000).saturating_add(micros))
}

/// Whether `m` appears in the channel-level transcript (plain message, thread root, or thread
/// broadcast).
fn is_channel_level(m: &Message) -> bool {
    m.thread_ts.as_ref().is_none_or(|t| t == &m.ts)
        || matches!(
            m.subtype,
            Some(MessageSubtype::ThreadBroadcast | MessageSubtype::ReplyBroadcast)
        )
}

#[derive(Debug, PartialEq, Eq)]
struct HistoryFloorRow {
    floor: Ts,
    tail: Ts,
    prev: Option<(Ts, Ts)>,
    tail_verified: bool,
}

/// If lowering `floor` reached or crossed a remembered pre-gap proven run
/// `[prev_floor, prev_tail]`, merge the two runs at once so `floor` drops straight to
/// `min(floor, prev_floor)`.
fn merge_prev_run(floor: Ts, prev: Option<(Ts, Ts)>) -> (Ts, Option<(Ts, Ts)>) {
    match prev {
        Some((prev_floor, prev_tail)) if floor <= prev_tail => (floor.min(prev_floor), None),
        other => (floor, other),
    }
}

fn channel_level_ts_bounds(messages: &[Message]) -> Option<(&Ts, &Ts)> {
    let mut min_ts: Option<&Ts> = None;
    let mut max_ts: Option<&Ts> = None;
    for m in messages {
        if !is_channel_level(m) || is_ephemeral_message(m) || parse_ts_key(&m.ts).is_none() {
            continue;
        }
        min_ts = Some(match min_ts {
            Some(cur) if cur <= &m.ts => cur,
            _ => &m.ts,
        });
        max_ts = Some(match max_ts {
            Some(cur) if cur >= &m.ts => cur,
            _ => &m.ts,
        });
    }
    min_ts.zip(max_ts)
}

fn read_history_floor_in_tx(
    conn: &Connection,
    workspace: &TeamId,
    channel: &ChannelId,
) -> Result<Option<HistoryFloorRow>> {
    let mut stmt = conn.prepare_cached(
        "SELECT floor_ts, tail_ts, prev_floor_ts, prev_tail_ts, tail_verified
         FROM channel_history_floor
         WHERE workspace_id = ?1 AND channel_id = ?2",
    )?;
    let row = stmt
        .query_row(params![workspace.as_str(), channel.as_str()], |r| {
            let floor: String = r.get(0)?;
            let tail: String = r.get(1)?;
            let prev_floor: Option<String> = r.get(2)?;
            let prev_tail: Option<String> = r.get(3)?;
            let verified: i64 = r.get(4)?;
            Ok(HistoryFloorRow {
                floor: Ts::from(floor),
                tail: Ts::from(tail),
                prev: prev_floor
                    .zip(prev_tail)
                    .map(|(pf, pt)| (Ts::from(pf), Ts::from(pt))),
                tail_verified: verified != 0,
            })
        })
        .optional()?;
    Ok(row)
}

fn write_history_floor_in_tx(
    conn: &Connection,
    workspace: &TeamId,
    channel: &ChannelId,
    row: &HistoryFloorRow,
) -> Result<()> {
    let mut stmt = conn.prepare_cached(
        "INSERT INTO channel_history_floor
             (workspace_id, channel_id, floor_ts, floor_key, tail_ts,
              prev_floor_ts, prev_tail_ts, tail_verified)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
         ON CONFLICT (workspace_id, channel_id) DO UPDATE SET
             floor_ts = excluded.floor_ts,
             floor_key = excluded.floor_key,
             tail_ts = excluded.tail_ts,
             prev_floor_ts = excluded.prev_floor_ts,
             prev_tail_ts = excluded.prev_tail_ts,
             tail_verified = excluded.tail_verified",
    )?;
    let (prev_floor, prev_tail) = match &row.prev {
        Some((pf, pt)) => (Some(pf.as_str()), Some(pt.as_str())),
        None => (None, None),
    };
    stmt.execute(params![
        workspace.as_str(),
        channel.as_str(),
        row.floor.as_str(),
        ts_key(&row.floor),
        row.tail.as_str(),
        prev_floor,
        prev_tail,
        i64::from(row.tail_verified),
    ])?;
    Ok(())
}

fn newest_channel_message_in_tx(
    conn: &Connection,
    workspace: &TeamId,
    channel: &ChannelId,
) -> Result<Option<Ts>> {
    let mut stmt = conn.prepare_cached(
        "SELECT ts FROM message_current
         WHERE workspace_id = ?1 AND channel_id = ?2
           AND (thread_ts IS NULL OR thread_ts = ts OR subtype IN (?3, ?4))
         ORDER BY ts_key DESC LIMIT 1",
    )?;
    let row: Option<String> = stmt
        .query_row(
            params![
                workspace.as_str(),
                channel.as_str(),
                MessageSubtype::ThreadBroadcast.as_str(),
                MessageSubtype::ReplyBroadcast.as_str(),
            ],
            |r| r.get(0),
        )
        .optional()?;
    Ok(row.map(Ts::from))
}

/// Numeric sort key: microseconds since the epoch (`"1700000000.000100"` -> 1700000000000100).
/// Unparseable timestamps sort at epoch `0`.
pub(crate) fn ts_key(ts: &Ts) -> i64 {
    parse_ts_key(ts).unwrap_or(0)
}

pub(super) fn now_ts() -> String {
    let d = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    format!("{}.{:06}", d.as_secs(), d.subsec_micros())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upsert_history_page_replaces_unverified_single_preview_floor_when_older() {
        let mut store = Store::open_in_memory().unwrap();
        let ws = TeamId::from("T1");
        let ch = ChannelId::from("C_PREVIEW_DELETED");
        let t = |i: i64| Ts::from(format!("{}.000100", 1_700_000_000 + i * 10));
        let mk = |i: i64| Message {
            ts: t(i),
            channel: Some(ch.clone()),
            text: format!("msg-{i}"),
            ..Default::default()
        };

        // Single unverified live/preview message T50 establishes an unverified 1-message floor.
        store.upsert_message(&ws, &ch, &mk(50)).unwrap();
        let before = store.history_floor_state(&ws, &ch).unwrap().unwrap();
        assert_eq!(before.floor, t(50));
        assert_eq!(before.tail, t(50));
        assert!(!before.tail_verified);

        // Top history page [T1..=T49] arrives after T50 was deleted server-side: must replace the
        // unverified 1-message floor with [T1..=T49, tail_verified=true] rather than stranding.
        let page: Vec<Message> = (1..=49_i64).rev().map(mk).collect();
        store
            .upsert_history_page(&ws, &ch, &page, 1_700_001_000)
            .unwrap();
        let after = store.history_floor_state(&ws, &ch).unwrap().unwrap();
        assert_eq!(after.floor, t(1));
        assert_eq!(after.tail, t(49));
        assert!(after.tail_verified);
    }

    #[test]
    fn disjoint_older_page_only_replaces_unverified_single_preview_when_top_and_verifiable() {
        let mut store = Store::open_in_memory().unwrap();
        let ws = TeamId::from("T1");
        let t = |i: i64| Ts::from(format!("{}.000100", 1_700_000_000 + i * 10));
        let mk = |ch: &ChannelId, i: i64| Message {
            ts: t(i),
            channel: Some(ch.clone()),
            text: format!("msg-{i}"),
            ..Default::default()
        };

        // 1. Multi-message unverified floor [T40..=T50] must NOT be replaced by disjoint [T1..=T20].
        let ch_multi = ChannelId::from("C_MULTI_UNVER");
        store
            .upsert_history_page(&ws, &ch_multi, &[mk(&ch_multi, 50), mk(&ch_multi, 40)], 10)
            .unwrap();
        store.mark_history_tails_unverified(&ws).unwrap();
        store
            .upsert_history_page(&ws, &ch_multi, &[mk(&ch_multi, 20), mk(&ch_multi, 1)], 20)
            .unwrap();
        let st_multi = store.history_floor_state(&ws, &ch_multi).unwrap().unwrap();
        assert_eq!(st_multi.floor, t(40));
        assert_eq!(st_multi.tail, t(50));
        assert!(!st_multi.tail_verified);

        // 2. Single unverified floor [T50, T50] with may_verify_tail == false must NOT be replaced.
        let ch_nover = ChannelId::from("C_SINGLE_NOVER");
        store
            .upsert_message(&ws, &ch_nover, &mk(&ch_nover, 50))
            .unwrap();
        store
            .upsert_history_page_with_verification(
                &ws,
                &ch_nover,
                &[mk(&ch_nover, 20), mk(&ch_nover, 1)],
                20,
                false,
            )
            .unwrap();
        let st_nover = store.history_floor_state(&ws, &ch_nover).unwrap().unwrap();
        assert_eq!(st_nover.floor, t(50));
        assert_eq!(st_nover.tail, t(50));
        assert!(!st_nover.tail_verified);

        // 3. Single unverified floor [T50, T50] with an explicit contiguous_anchor below floor must
        //    NOT be replaced by the disjoint older page.
        let ch_anchor = ChannelId::from("C_SINGLE_ANCHOR");
        store
            .upsert_message(&ws, &ch_anchor, &mk(&ch_anchor, 50))
            .unwrap();
        store
            .upsert_contiguous_history_page_with_verification(
                &ws,
                &ch_anchor,
                &[mk(&ch_anchor, 20), mk(&ch_anchor, 1)],
                20,
                Some(&t(30)),
                true,
            )
            .unwrap();
        let st_anchor = store.history_floor_state(&ws, &ch_anchor).unwrap().unwrap();
        assert_eq!(st_anchor.floor, t(50));
        assert_eq!(st_anchor.tail, t(50));
        assert!(!st_anchor.tail_verified);
    }

    #[test]
    fn malformed_and_ephemeral_messages_do_not_corrupt_history_floor() {
        let mut store = Store::open_in_memory().expect("open in-memory store");
        let ws = TeamId::from("T1");
        let t = |i: i64| Ts::from(format!("{}.000100", 1_700_000_000 + i * 10));
        let mk = |ch: &ChannelId, ts: Ts, is_ephemeral: bool| Message {
            ts,
            channel: Some(ch.clone()),
            text: "msg".to_owned(),
            is_ephemeral,
            ..Default::default()
        };

        // 1. Page mixing valid message with malformed ts and ephemeral message ignores both.
        let ch_mix = ChannelId::from("C_MIX");
        store
            .upsert_history_page(
                &ws,
                &ch_mix,
                &[
                    mk(&ch_mix, t(10), false),
                    mk(&ch_mix, Ts::from("not-a-ts"), false),
                    mk(&ch_mix, Ts::from(""), false),
                    mk(&ch_mix, t(5), true),
                ],
                1_700_001_000,
            )
            .expect("upsert mixed page");
        let st = store
            .history_floor_state(&ws, &ch_mix)
            .expect("read floor")
            .expect("floor set");
        assert_eq!(st.floor, t(10));
        assert_eq!(st.tail, t(10));
        assert!(st.tail_verified);

        // 2. Page containing only malformed/ephemeral messages establishes no floor at all.
        let ch_only_bad = ChannelId::from("C_ONLY_BAD");
        store
            .upsert_history_page(
                &ws,
                &ch_only_bad,
                &[
                    mk(&ch_only_bad, Ts::from("bad"), false),
                    mk(&ch_only_bad, t(2), true),
                ],
                1_700_001_000,
            )
            .expect("upsert bad/ephemeral page");
        assert_eq!(
            store
                .history_floor_state(&ws, &ch_only_bad)
                .expect("read floor"),
            None
        );

        // 3. extend_history_floor_with_span rejects malformed or inverted spans.
        store
            .extend_history_floor_with_span(&ws, &ch_mix, &Ts::from("bad"), &t(10))
            .expect("reject malformed oldest");
        store
            .extend_history_floor_with_span(&ws, &ch_mix, &t(1), &Ts::from(""))
            .expect("reject malformed newest");
        store
            .extend_history_floor_with_span(&ws, &ch_mix, &t(20), &t(5))
            .expect("reject inverted span");
        let st_after = store
            .history_floor_state(&ws, &ch_mix)
            .expect("read floor")
            .expect("floor preserved");
        assert_eq!(st_after.floor, t(10));
        assert_eq!(st_after.tail, t(10));

        store
            .extend_history_floor_with_span(&ws, &ch_only_bad, &Ts::from("bad"), &t(10))
            .expect("reject malformed on empty channel");
        assert_eq!(
            store
                .history_floor_state(&ws, &ch_only_bad)
                .expect("read floor"),
            None
        );
    }

    #[test]
    fn contiguous_anchor_does_not_verify_newer_tail_when_may_verify_tail_is_false() {
        let mut store = Store::open_in_memory().expect("open in-memory store");
        let ws = TeamId::from("T1");
        let t = |i: i64| Ts::from(format!("{}.000100", 1_700_000_000 + i * 10));
        let mk = |ch: &ChannelId, i: i64| Message {
            ts: t(i),
            channel: Some(ch.clone()),
            text: format!("msg-{i}"),
            ..Default::default()
        };

        // 1. Advancing tail past cur.tail with may_verify_tail == false must clear tail_verified.
        let ch_advance = ChannelId::from("C_ANCHOR_ADV");
        store
            .upsert_history_page(
                &ws,
                &ch_advance,
                &[mk(&ch_advance, 30), mk(&ch_advance, 20)],
                10,
            )
            .expect("seed verified floor");
        let seeded = store
            .history_floor_state(&ws, &ch_advance)
            .expect("read floor")
            .expect("floor");
        assert!(seeded.tail_verified);

        store
            .upsert_contiguous_history_page_with_verification(
                &ws,
                &ch_advance,
                &[mk(&ch_advance, 40), mk(&ch_advance, 25)],
                20,
                Some(&t(40)),
                false,
            )
            .expect("contiguous page advancing tail");
        let after = store
            .history_floor_state(&ws, &ch_advance)
            .expect("read floor")
            .expect("floor");
        assert_eq!(after.floor, t(20));
        assert_eq!(after.tail, t(40));
        assert!(
            !after.tail_verified,
            "newer unverified page_max must not inherit tail_verified = true"
        );

        // 2. Lowering floor without advancing tail preserves cur.tail_verified == true.
        let ch_older = ChannelId::from("C_ANCHOR_OLD");
        store
            .upsert_history_page(&ws, &ch_older, &[mk(&ch_older, 30), mk(&ch_older, 20)], 10)
            .expect("seed verified floor");
        store
            .upsert_contiguous_history_page_with_verification(
                &ws,
                &ch_older,
                &[mk(&ch_older, 19), mk(&ch_older, 10)],
                20,
                Some(&t(20)),
                false,
            )
            .expect("contiguous older page");
        let older_after = store
            .history_floor_state(&ws, &ch_older)
            .expect("read floor")
            .expect("floor");
        assert_eq!(older_after.floor, t(10));
        assert_eq!(older_after.tail, t(30));
        assert!(older_after.tail_verified);
    }

    #[test]
    fn overlapping_page_advancing_tail_clears_tail_verified_when_may_verify_tail_is_false() {
        let mut store = Store::open_in_memory().expect("open in-memory store");
        let ws = TeamId::from("T1");
        let t = |i: i64| Ts::from(format!("{}.000100", 1_700_000_000 + i * 10));
        let mk = |ch: &ChannelId, i: i64| Message {
            ts: t(i),
            channel: Some(ch.clone()),
            text: format!("msg-{i}"),
            ..Default::default()
        };

        // 1. Overlapping page that advances tail past a verified tail with `may_verify_tail == false`
        //    must NOT inherit `tail_verified == true`.
        let ch_adv = ChannelId::from("C_OVERLAP_ADV");
        store
            .upsert_history_page(&ws, &ch_adv, &[mk(&ch_adv, 30), mk(&ch_adv, 20)], 10)
            .expect("seed verified floor");
        let seeded = store
            .history_floor_state(&ws, &ch_adv)
            .expect("read floor")
            .expect("floor");
        assert!(seeded.tail_verified);

        store
            .upsert_history_page_with_verification(
                &ws,
                &ch_adv,
                &[mk(&ch_adv, 40), mk(&ch_adv, 25)],
                20,
                false,
            )
            .expect("overlapping page advancing tail");
        let after = store
            .history_floor_state(&ws, &ch_adv)
            .expect("read floor")
            .expect("floor");
        assert_eq!(after.floor, t(20));
        assert_eq!(after.tail, t(40));
        assert!(
            !after.tail_verified,
            "overlapping page advancing tail with may_verify_tail=false must not inherit tail_verified=true"
        );

        // 2. Overlapping page that does NOT advance tail preserves existing `tail_verified == true`.
        let ch_keep = ChannelId::from("C_OVERLAP_KEEP");
        store
            .upsert_history_page(&ws, &ch_keep, &[mk(&ch_keep, 30), mk(&ch_keep, 20)], 10)
            .expect("seed verified floor");
        store
            .upsert_history_page_with_verification(
                &ws,
                &ch_keep,
                &[mk(&ch_keep, 25), mk(&ch_keep, 15)],
                20,
                false,
            )
            .expect("overlapping older page");
        let keep_after = store
            .history_floor_state(&ws, &ch_keep)
            .expect("read floor")
            .expect("floor");
        assert_eq!(keep_after.floor, t(15));
        assert_eq!(keep_after.tail, t(30));
        assert!(keep_after.tail_verified);

        // 3. `extend_history_floor_with_span` rejects invalid span_newest alone (even when
        //    non-empty/ordered after span_oldest), rejects inverted spans, accepts equal
        //    single-message spans, and extends upward for valid spans (`span_oldest < span_newest`).
        let ch_span = ChannelId::from("C_SPAN_EDGE");
        store
            .extend_history_floor_with_span(&ws, &ch_span, &t(10), &Ts::from("zzz"))
            .expect("invalid span_newest no-op");
        assert!(
            store
                .history_floor_state(&ws, &ch_span)
                .expect("read floor")
                .is_none(),
            "invalid span_newest must not write a floor row"
        );
        store
            .extend_history_floor_with_span(&ws, &ch_span, &t(20), &t(20))
            .expect("equal single-ts span");
        let single = store
            .history_floor_state(&ws, &ch_span)
            .expect("read floor")
            .expect("equal single-ts span must seed floor");
        assert_eq!(single.floor, t(20));
        assert_eq!(single.tail, t(20));
        store
            .extend_history_floor_with_span(&ws, &ch_span, &t(15), &t(25))
            .expect("valid expanding span");
        let expanded = store
            .history_floor_state(&ws, &ch_span)
            .expect("read floor")
            .expect("expanded floor");
        assert_eq!(expanded.floor, t(15));
        assert_eq!(expanded.tail, t(25));

        // 4. Overlapping unverified floor upgrades to verified ONLY when an unanchored
        //    `may_verify_tail == true` page reaches `cur.tail` (never when `page_max < cur.tail`).
        let ch_upg = ChannelId::from("C_OVERLAP_UPG");
        store
            .upsert_history_page_with_verification(
                &ws,
                &ch_upg,
                &[mk(&ch_upg, 30), mk(&ch_upg, 20)],
                10,
                false,
            )
            .expect("seed unverified floor");
        store
            .upsert_history_page_with_verification(
                &ws,
                &ch_upg,
                &[mk(&ch_upg, 25), mk(&ch_upg, 15)],
                20,
                true,
            )
            .expect("older page below tail");
        let below = store
            .history_floor_state(&ws, &ch_upg)
            .expect("read floor")
            .expect("floor");
        assert!(!below.tail_verified);
        store
            .upsert_history_page_with_verification(
                &ws,
                &ch_upg,
                &[mk(&ch_upg, 30), mk(&ch_upg, 25)],
                30,
                true,
            )
            .expect("top page reaching cur.tail");
        let verified = store
            .history_floor_state(&ws, &ch_upg)
            .expect("read floor")
            .expect("floor");
        assert!(verified.tail_verified);
    }

    #[test]
    fn reply_broadcast_is_treated_as_channel_level_across_queries_and_reconciliation() {
        let mut store = Store::open_in_memory().expect("open in-memory store");
        let ws = TeamId::from("T1");
        let ch = ChannelId::from("C_REPLY_BC");
        let t = |i: i64| Ts::from(format!("{}.000100", 1_700_000_000 + i * 10));

        let root = Message {
            ts: t(10),
            channel: Some(ch.clone()),
            thread_ts: Some(t(10)),
            text: "root".to_owned(),
            ..Default::default()
        };
        let reply = Message {
            ts: t(15),
            channel: Some(ch.clone()),
            thread_ts: Some(t(10)),
            text: "normal reply".to_owned(),
            ..Default::default()
        };
        let reply_broadcast = Message {
            ts: t(20),
            channel: Some(ch.clone()),
            thread_ts: Some(t(10)),
            subtype: Some(MessageSubtype::ReplyBroadcast),
            text: "legacy broadcast reply".to_owned(),
            ..Default::default()
        };

        store
            .upsert_history_page(&ws, &ch, &[reply_broadcast.clone(), root.clone()], 100)
            .expect("upsert page with reply_broadcast");
        store
            .upsert_message(&ws, &ch, &reply)
            .expect("upsert regular reply");

        let floor = store
            .history_floor_state(&ws, &ch)
            .expect("floor state")
            .expect("floor seeded");
        assert_eq!(floor.floor, t(10));
        assert_eq!(floor.tail, t(20));

        let hist = store
            .channel_history(&ws, &ch, None, 10)
            .expect("channel_history");
        assert_eq!(
            hist.iter()
                .map(|m| m.message.ts.clone())
                .collect::<Vec<_>>(),
            vec![t(10), t(20)]
        );
        let hist_after = store
            .channel_history_after(&ws, &ch, &t(10), 10)
            .expect("channel_history_after");
        assert_eq!(
            hist_after
                .iter()
                .map(|m| m.message.ts.clone())
                .collect::<Vec<_>>(),
            vec![t(20)]
        );
        assert_eq!(
            store
                .oldest_channel_message(&ws, &ch)
                .expect("oldest_channel_message"),
            Some(t(10))
        );
        assert_eq!(
            store
                .newest_channel_message(&ws, &ch)
                .expect("newest_channel_message"),
            Some(t(20))
        );
        assert_eq!(
            store
                .contiguous_channel_history(&ws, &ch, None, 10)
                .expect("contiguous_channel_history")
                .len(),
            2
        );
        assert_eq!(
            store
                .contiguous_channel_history_after(&ws, &ch, &t(10), 10)
                .expect("contiguous_channel_history_after")
                .len(),
            1
        );
        assert_eq!(
            store
                .count_channel_messages_in_range(&ws, &ch, &t(10), None, 10)
                .expect("count_channel_messages_in_range"),
            2
        );
        assert_eq!(
            store
                .count_contiguous_channel_messages_in_range(&ws, &ch, &t(10), None, 10)
                .expect("count_contiguous_channel_messages_in_range"),
            2
        );
        let latest = store
            .latest_messages(&ws, std::slice::from_ref(&ch))
            .expect("latest_messages");
        assert_eq!(latest.get(&ch).map(|m| &m.message.ts), Some(&t(20)));

        // Deletion reconciliation must tombstone an omitted ReplyBroadcast inside a newer page span.
        let newer = Message {
            ts: t(30),
            channel: Some(ch.clone()),
            text: "newer".to_owned(),
            ..Default::default()
        };
        let tombstoned = store
            .upsert_history_page(&ws, &ch, &[newer, root], i64::MAX)
            .expect("reconcile page omitting reply_broadcast");
        assert_eq!(tombstoned, 1);
        let stored_bc = store
            .message(&ws, &ch, &t(20))
            .expect("read reply_broadcast")
            .expect("reply_broadcast row present");
        assert!(
            stored_bc.deleted,
            "omitted reply_broadcast inside page span must be tombstoned"
        );
    }

    #[test]
    fn extend_history_floor_with_span_maintains_tail_verified_invariants() {
        let mut store = Store::open_in_memory().expect("open in-memory store");
        let ws = TeamId::from("T1");
        let t = |i: i64| Ts::from(format!("{}.000100", 1_700_000_000 + i * 10));
        let mk = |ch: &ChannelId, i: i64| Message {
            ts: t(i),
            channel: Some(ch.clone()),
            text: format!("msg-{i}"),
            ..Default::default()
        };

        // 1. Seeding into None leaves tail_verified = false.
        let ch_seed = ChannelId::from("C_SPAN_SEED");
        store
            .extend_history_floor_with_span(&ws, &ch_seed, &t(10), &t(20))
            .expect("seed span");
        let seeded = store
            .history_floor_state(&ws, &ch_seed)
            .expect("read floor")
            .expect("floor seeded");
        assert_eq!(seeded.floor, t(10));
        assert_eq!(seeded.tail, t(20));
        assert!(
            !seeded.tail_verified,
            "extend_history_floor_with_span into None must not mark tail verified"
        );

        // 2. Extending a verified floor downward (span_newest <= cur.tail) preserves tail_verified = true.
        let ch_down = ChannelId::from("C_SPAN_DOWN");
        store
            .upsert_history_page(&ws, &ch_down, &[mk(&ch_down, 30), mk(&ch_down, 20)], 10)
            .expect("seed verified floor");
        store
            .extend_history_floor_with_span(&ws, &ch_down, &t(10), &t(20))
            .expect("extend downward");
        let down = store
            .history_floor_state(&ws, &ch_down)
            .expect("read floor")
            .expect("floor");
        assert_eq!(down.floor, t(10));
        assert_eq!(down.tail, t(30));
        assert!(
            down.tail_verified,
            "downward extension with span_newest <= cur.tail must preserve tail_verified"
        );

        // 3. Extending a verified floor upward (span_newest > cur.tail) clears tail_verified = false.
        store
            .extend_history_floor_with_span(&ws, &ch_down, &t(20), &t(40))
            .expect("extend upward");
        let up = store
            .history_floor_state(&ws, &ch_down)
            .expect("read floor")
            .expect("floor");
        assert_eq!(up.floor, t(10));
        assert_eq!(up.tail, t(40));
        assert!(
            !up.tail_verified,
            "upward extension past cur.tail must clear tail_verified"
        );

        // 4. Plain thread replies are not channel-level, and `extend_history_floor_with_span` into
        //    `None` refuses to seed a floor below an existing newer channel-level message (verified
        //    via `newest_channel_message_in_tx`).
        let mut plain_reply = mk(&ch_down, 50);
        plain_reply.thread_ts = Some(t(30));
        assert!(!is_channel_level(&plain_reply));
        let mut reply_bcast = plain_reply.clone();
        reply_bcast.subtype = Some(MessageSubtype::ReplyBroadcast);
        assert!(is_channel_level(&reply_bcast));

        let ch_older_span = ChannelId::from("C_SPAN_BELOW_NEWEST");
        store
            .upsert_message(&ws, &ch_older_span, &mk(&ch_older_span, 50))
            .expect("seed newer channel message");
        store
            .conn
            .execute(
                "DELETE FROM channel_history_floor WHERE workspace_id = ?1 AND channel_id = ?2",
                params![ws.as_str(), ch_older_span.as_str()],
            )
            .expect("clear floor row");
        store
            .extend_history_floor_with_span(&ws, &ch_older_span, &t(10), &t(20))
            .expect("extend below newest");
        assert!(
            store
                .history_floor_state(&ws, &ch_older_span)
                .expect("read floor")
                .is_none(),
            "span strictly below existing newest channel-level message must not seed floor"
        );
    }

    #[test]
    fn extend_history_floor_with_span_rejects_reversed_spans_and_persists_all_field_updates() {
        let mut store = Store::open_in_memory().expect("open in-memory store");
        let ws = TeamId::from("T1");
        let t = |i: i64| Ts::from(format!("{}.000000", 1_700_000_000 + i));
        let mk = |ch: &ChannelId, i: i64| Message {
            ts: t(i),
            channel: Some(ch.clone()),
            text: format!("msg-{i}"),
            ..Default::default()
        };

        // 1. Valid reversed span (span_oldest > span_newest) is ignored on an empty channel
        //    and leaves an existing floor untouched.
        let ch_rev_empty = ChannelId::from("C_REV_EMPTY");
        store
            .extend_history_floor_with_span(&ws, &ch_rev_empty, &t(200), &t(100))
            .expect("reversed valid span on empty channel");
        assert_eq!(
            store
                .history_floor_state(&ws, &ch_rev_empty)
                .expect("read empty floor"),
            None,
            "reversed valid span must not seed a floor row"
        );
        // Malformed span_newest (`+` prefix fails `parse_ts_key`'s ASCII-digit check while
        // `Ts::cmp` still parses `u64` and sorts it after `span_oldest`) must also be ignored.
        store
            .extend_history_floor_with_span(
                &ws,
                &ch_rev_empty,
                &t(100),
                &Ts::from("+1700009999.000000"),
            )
            .expect("malformed span_newest sorting after span_oldest");
        assert_eq!(
            store
                .history_floor_state(&ws, &ch_rev_empty)
                .expect("read empty floor"),
            None
        );

        let ch_rev_existing = ChannelId::from("C_REV_EXISTING");
        store
            .upsert_history_page(
                &ws,
                &ch_rev_existing,
                &[mk(&ch_rev_existing, 300), mk(&ch_rev_existing, 200)],
                10,
            )
            .expect("seed floor");
        store
            .extend_history_floor_with_span(&ws, &ch_rev_existing, &t(350), &t(250))
            .expect("reversed valid span on existing floor");
        assert_eq!(
            store
                .history_floor_state(&ws, &ch_rev_existing)
                .expect("read existing floor"),
            Some(HistoryFloorState {
                floor: t(200),
                tail: t(300),
                tail_verified: true,
            })
        );

        // 2a. Existing verified floor [200, 300] (prev = None), span [250, 400] extends ONLY
        //     tail upward and flips tail_verified from true to false (floor unchanged).
        let ch_ver_tail = ChannelId::from("C_VER_TAIL_ONLY");
        store
            .upsert_history_page(
                &ws,
                &ch_ver_tail,
                &[mk(&ch_ver_tail, 300), mk(&ch_ver_tail, 200)],
                10,
            )
            .expect("seed verified floor");
        store
            .extend_history_floor_with_span(&ws, &ch_ver_tail, &t(250), &t(400))
            .expect("extend verified floor upward");
        assert_eq!(
            store
                .history_floor_state(&ws, &ch_ver_tail)
                .expect("read floor"),
            Some(HistoryFloorState {
                floor: t(200),
                tail: t(400),
                tail_verified: false,
            })
        );

        // 2b. Existing unverified floor [200, 300] (prev = None), span [250, 400] changes ONLY
        //     tail (floor, prev, and tail_verified stay unchanged), and a subsequent downward
        //     span [150, 250] keeps tail_verified = false.
        let ch_unver_tail = ChannelId::from("C_UNVER_TAIL_ONLY");
        store
            .upsert_history_page_with_verification(
                &ws,
                &ch_unver_tail,
                &[mk(&ch_unver_tail, 300), mk(&ch_unver_tail, 200)],
                10,
                false,
            )
            .expect("seed unverified floor");
        store
            .extend_history_floor_with_span(&ws, &ch_unver_tail, &t(250), &t(400))
            .expect("extend unverified floor upward");
        assert_eq!(
            store
                .history_floor_state(&ws, &ch_unver_tail)
                .expect("read floor"),
            Some(HistoryFloorState {
                floor: t(200),
                tail: t(400),
                tail_verified: false,
            })
        );
        store
            .extend_history_floor_with_span(&ws, &ch_unver_tail, &t(150), &t(250))
            .expect("extend unverified floor downward");
        assert_eq!(
            store
                .history_floor_state(&ws, &ch_unver_tail)
                .expect("read floor"),
            Some(HistoryFloorState {
                floor: t(150),
                tail: t(400),
                tail_verified: false,
            })
        );

        // 2c. Exact tail boundary checks: span_newest == cur.tail preserves tail_verified = true;
        //     span_oldest == cur.tail adjoins and extends tail; disjoint span above tail is ignored.
        let ch_bounds = ChannelId::from("C_SPAN_BOUNDS");
        store
            .upsert_history_page(
                &ws,
                &ch_bounds,
                &[mk(&ch_bounds, 300), mk(&ch_bounds, 200)],
                10,
            )
            .expect("seed verified floor");
        store
            .extend_history_floor_with_span(&ws, &ch_bounds, &t(150), &t(300))
            .expect("extend downward with span_newest == cur.tail");
        assert_eq!(
            store
                .history_floor_state(&ws, &ch_bounds)
                .expect("read floor"),
            Some(HistoryFloorState {
                floor: t(150),
                tail: t(300),
                tail_verified: true,
            })
        );
        store
            .extend_history_floor_with_span(&ws, &ch_bounds, &t(300), &t(400))
            .expect("extend upward with span_oldest == cur.tail");
        assert_eq!(
            store
                .history_floor_state(&ws, &ch_bounds)
                .expect("read floor"),
            Some(HistoryFloorState {
                floor: t(150),
                tail: t(400),
                tail_verified: false,
            })
        );
        store
            .extend_history_floor_with_span(&ws, &ch_bounds, &t(500), &t(600))
            .expect("disjoint span strictly above tail");
        assert_eq!(
            store
                .history_floor_state(&ws, &ch_bounds)
                .expect("read floor"),
            Some(HistoryFloorState {
                floor: t(150),
                tail: t(400),
                tail_verified: false,
            })
        );

        // 2d. Existing floor [300, 400] with remembered pre-gap prev = Some((100, 200)):
        //     a span starting at cur.floor (300) keeps prev intact, while extending downward
        //     to 200 merges prev into floor == 100 and clears prev == None.
        let ch_prev = ChannelId::from("C_SPAN_PREV");
        store
            .upsert_history_page(&ws, &ch_prev, &[mk(&ch_prev, 200), mk(&ch_prev, 100)], 10)
            .expect("seed older run");
        store
            .upsert_history_page(&ws, &ch_prev, &[mk(&ch_prev, 400), mk(&ch_prev, 300)], 20)
            .expect("seed newer gapped run");
        assert_eq!(
            read_history_floor_in_tx(&store.conn, &ws, &ch_prev).expect("read row"),
            Some(HistoryFloorRow {
                floor: t(300),
                tail: t(400),
                prev: Some((t(100), t(200))),
                tail_verified: true,
            })
        );
        store
            .extend_history_floor_with_span(&ws, &ch_prev, &t(300), &t(350))
            .expect("span with span_oldest == cur.floor");
        assert_eq!(
            read_history_floor_in_tx(&store.conn, &ws, &ch_prev).expect("read row"),
            Some(HistoryFloorRow {
                floor: t(300),
                tail: t(400),
                prev: Some((t(100), t(200))),
                tail_verified: true,
            })
        );
        store
            .extend_history_floor_with_span(&ws, &ch_prev, &t(200), &t(300))
            .expect("span bridging to prev_tail");
        assert_eq!(
            read_history_floor_in_tx(&store.conn, &ws, &ch_prev).expect("read row"),
            Some(HistoryFloorRow {
                floor: t(100),
                tail: t(400),
                prev: None,
                tail_verified: true,
            })
        );

        // 3. Seeding into None succeeds when span_newest == existing newest channel message.
        let ch_eq_newest = ChannelId::from("C_SPAN_EQ_NEWEST");
        store
            .upsert_message(&ws, &ch_eq_newest, &mk(&ch_eq_newest, 200))
            .expect("seed channel message");
        store
            .conn
            .execute(
                "DELETE FROM channel_history_floor WHERE workspace_id = ?1 AND channel_id = ?2",
                params![ws.as_str(), ch_eq_newest.as_str()],
            )
            .expect("clear floor row");
        store
            .extend_history_floor_with_span(&ws, &ch_eq_newest, &t(100), &t(200))
            .expect("seed span reaching newest message");
        assert_eq!(
            store
                .history_floor_state(&ws, &ch_eq_newest)
                .expect("read floor"),
            Some(HistoryFloorState {
                floor: t(100),
                tail: t(200),
                tail_verified: false,
            })
        );
    }

    #[test]
    fn mark_history_tail_verified_scopes_to_channel_and_rejects_readonly() {
        let mut store = Store::open_in_memory().expect("open in-memory store");
        let ws1 = TeamId::from("T1");
        let ws2 = TeamId::from("T2");
        let ch1 = ChannelId::from("C1");
        let ch2 = ChannelId::from("C2");
        let t = |i: i64| Ts::from(format!("{}.000100", 1_700_000_000 + i * 10));
        let mk = |ch: &ChannelId, i: i64| Message {
            ts: t(i),
            channel: Some(ch.clone()),
            text: format!("msg-{i}"),
            ..Default::default()
        };

        for (ws, ch) in [(&ws1, &ch1), (&ws1, &ch2), (&ws2, &ch1)] {
            store
                .upsert_history_page_with_verification(ws, ch, &[mk(ch, 20), mk(ch, 10)], 10, false)
                .expect("seed unverified floor");
        }

        store
            .mark_history_tail_verified(&ws1, &ch1)
            .expect("mark (T1, C1) tail verified");

        assert_eq!(
            store
                .history_floor_state(&ws1, &ch1)
                .expect("read (T1, C1)"),
            Some(HistoryFloorState {
                floor: t(10),
                tail: t(20),
                tail_verified: true,
            })
        );
        assert_eq!(
            store
                .history_floor_state(&ws1, &ch2)
                .expect("read (T1, C2)"),
            Some(HistoryFloorState {
                floor: t(10),
                tail: t(20),
                tail_verified: false,
            }),
            "sibling channel in same workspace must remain unverified"
        );
        assert_eq!(
            store
                .history_floor_state(&ws2, &ch1)
                .expect("read (T2, C1)"),
            Some(HistoryFloorState {
                floor: t(10),
                tail: t(20),
                tail_verified: false,
            }),
            "same channel id in another workspace must remain unverified"
        );

        // Once verified, a live message advances the channel's tail.
        store
            .upsert_message(&ws1, &ch1, &mk(&ch1, 25))
            .expect("live append after verification");
        assert_eq!(
            store.history_tail(&ws1, &ch1).expect("read updated tail"),
            Some(t(25))
        );

        // A read-only handle must reject `mark_history_tail_verified` without modifying the row.
        let dir = std::env::temp_dir().join(format!(
            "slackless-store-mark-tail-verified-ro-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let path = dir.join("store.sqlite");
        {
            let mut rw = Store::open(&path).expect("open rw store");
            rw.upsert_history_page_with_verification(
                &ws1,
                &ch1,
                &[mk(&ch1, 20), mk(&ch1, 10)],
                10,
                false,
            )
            .expect("seed unverified floor on disk");
            let mut ro = Store::open_read_only(&path).expect("open read-only store");
            assert!(
                matches!(
                    ro.mark_history_tail_verified(&ws1, &ch1),
                    Err(StoreError::ReadOnly)
                ),
                "read-only store must reject mark_history_tail_verified"
            );
            assert!(
                !ro.history_floor_state(&ws1, &ch1)
                    .expect("read floor on ro")
                    .expect("floor present")
                    .tail_verified
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
