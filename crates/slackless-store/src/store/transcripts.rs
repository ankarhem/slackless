//! Text-only searchable huddle transcripts stored in SQLite + FTS5 (`huddle_transcript`).

use super::*;

/// One finalized spoken utterance persisted from a huddle (Chime live captions or opt-in
/// local multilingual Whisper transcription).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HuddleTranscriptSegment {
    pub id: i64,
    pub channel: ChannelId,
    pub call_id: String,
    pub thread_root_ts: Option<Ts>,
    pub speaker_id: Option<UserId>,
    /// BCP-47 or ISO-639-1 language tag (e.g. `"en"`, `"sv"`, `"en-US"`, `"sv-SE"`).
    pub lang: Option<String>,
    /// Origin: `"chime"` (Slack/AWS Transcribe) or `"local-whisper"`.
    pub source: String,
    pub text: String,
    pub at_ms: i64,
}

/// A huddle transcript segment attributed to its workspace (for cross-workspace search).
#[cfg(test)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceHuddleTranscriptSegment {
    pub workspace: TeamId,
    pub segment: HuddleTranscriptSegment,
}

/// Summary of one recorded huddle transcript session (grouped by `call_id`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HuddleTranscriptSession {
    pub call_id: String,
    pub channel: ChannelId,
    pub thread_root_ts: Option<Ts>,
    pub started_at_ms: i64,
    pub ended_at_ms: i64,
    pub segment_count: u64,
    /// Distinct normalized language codes observed in this huddle (e.g. `["en", "sv"]`).
    pub languages: Vec<String>,
    /// First non-empty utterance snippet for list previews.
    pub preview: String,
}

/// Input parameters for inserting a single spoken transcript segment.
#[derive(Debug, Clone)]
pub struct NewHuddleTranscriptSegment<'a> {
    pub channel: &'a ChannelId,
    pub call_id: &'a str,
    pub thread_root_ts: Option<&'a Ts>,
    pub speaker_id: Option<&'a UserId>,
    pub lang: Option<&'a str>,
    pub source: &'a str,
    pub text: &'a str,
    pub at_ms: i64,
}

const SESSION_SELECT_PREFIX: &str = "SELECT call_id,
        channel_id,
        MAX(thread_root_ts),
        MIN(at_ms),
        MAX(at_ms),
        COUNT(*),
        COALESCE(GROUP_CONCAT(DISTINCT LOWER(SUBSTR(lang, 1, 2))), ''),
        (SELECT t2.text FROM huddle_transcript t2
         WHERE t2.workspace_id = t.workspace_id
           AND t2.call_id = t.call_id
           AND t2.channel_id = t.channel_id
         ORDER BY t2.at_ms ASC, t2.id ASC LIMIT 1)
 FROM huddle_transcript t
 WHERE workspace_id = ?1";

const SESSION_GROUP_SUFFIX: &str = " GROUP BY call_id, channel_id
 ORDER BY MAX(at_ms) DESC";

fn escape_like_prefix(raw: &str) -> String {
    let lower = raw.to_ascii_lowercase();
    let mut out = String::with_capacity(lower.len() + 1);
    for ch in lower.chars() {
        if matches!(ch, '\\' | '%' | '_') {
            out.push('\\');
        }
        out.push(ch);
    }
    out.push('%');
    out
}

fn decode_file_cues(raw: &str) -> Vec<crate::types::TranscriptCue> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    serde_json::from_str(trimmed).unwrap_or_default()
}

fn row_to_segment(row: &rusqlite::Row<'_>) -> rusqlite::Result<HuddleTranscriptSegment> {
    let channel_s: String = row.get(1)?;
    let thread_s: Option<String> = row.get(3)?;
    let speaker_s: Option<String> = row.get(4)?;
    Ok(HuddleTranscriptSegment {
        id: row.get(0)?,
        channel: ChannelId::from(channel_s),
        call_id: row.get(2)?,
        thread_root_ts: thread_s.filter(|s| !s.is_empty()).map(Ts::from),
        speaker_id: speaker_s.filter(|s| !s.is_empty()).map(UserId::from),
        lang: row.get(5)?,
        source: row.get(6)?,
        text: row.get(7)?,
        at_ms: row.get(8)?,
    })
}

pub(super) fn row_to_session(row: &rusqlite::Row<'_>) -> rusqlite::Result<HuddleTranscriptSession> {
    let call_id: String = row.get(0)?;
    let ch: String = row.get(1)?;
    let thread_s: Option<String> = row.get(2)?;
    let started_at_ms: i64 = row.get(3)?;
    let ended_at_ms: i64 = row.get(4)?;
    let segment_count: i64 = row.get(5)?;
    let langs_csv: String = row.get(6)?;
    let preview: Option<String> = row.get(7)?;
    let mut languages: Vec<String> = langs_csv
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect();
    languages.sort();
    languages.dedup();
    Ok(HuddleTranscriptSession {
        call_id,
        channel: ChannelId::from(ch),
        thread_root_ts: thread_s.filter(|s| !s.is_empty()).map(Ts::from),
        started_at_ms,
        ended_at_ms,
        segment_count: segment_count.max(0) as u64,
        languages,
        preview: preview.unwrap_or_default(),
    })
}

impl Store {
    /// Persist one finalized spoken huddle transcript segment (text-only; zero audio on disk).
    pub fn insert_huddle_transcript_segment(
        &mut self,
        workspace: &TeamId,
        seg: &NewHuddleTranscriptSegment<'_>,
    ) -> Result<i64> {
        self.ensure_writable()?;
        let trimmed = seg.text.trim();
        if trimmed.is_empty() {
            return Ok(0);
        }
        let mut stmt = self.conn.prepare_cached(
            "INSERT INTO huddle_transcript
                (workspace_id, channel_id, call_id, thread_root_ts, speaker_id, lang, source, text, at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        )?;
        stmt.execute(params![
            workspace.as_str(),
            seg.channel.as_str(),
            seg.call_id,
            seg.thread_root_ts.map(Ts::as_str),
            seg.speaker_id.map(UserId::as_str),
            seg.lang,
            seg.source,
            trimmed,
            seg.at_ms,
        ])?;
        let id = self.conn.last_insert_rowid();
        self.bump_message_revision();
        Ok(id)
    }

    /// Every persisted transcript segment for `call_id`, oldest first.
    pub fn huddle_transcript_for_call(
        &self,
        workspace: &TeamId,
        call_id: &str,
    ) -> Result<Vec<HuddleTranscriptSegment>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT id, channel_id, call_id, thread_root_ts, speaker_id, lang, source, text, at_ms
             FROM huddle_transcript
             WHERE workspace_id = ?1 AND call_id = ?2
             ORDER BY at_ms ASC, id ASC",
        )?;
        let rows = stmt
            .query_map(params![workspace.as_str(), call_id], row_to_segment)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Every persisted transcript segment linked to a `huddle_thread` message (`(channel, ts)`),
    /// oldest first; tests only.
    #[cfg(test)]
    pub fn huddle_transcript_for_thread(
        &self,
        workspace: &TeamId,
        channel: &ChannelId,
        thread_root_ts: &Ts,
    ) -> Result<Vec<HuddleTranscriptSegment>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT id, channel_id, call_id, thread_root_ts, speaker_id, lang, source, text, at_ms
             FROM huddle_transcript
             WHERE workspace_id = ?1 AND channel_id = ?2 AND thread_root_ts = ?3
             ORDER BY at_ms ASC, id ASC",
        )?;
        let rows = stmt
            .query_map(
                params![
                    workspace.as_str(),
                    channel.as_str(),
                    thread_root_ts.as_str()
                ],
                row_to_segment,
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Map `(channel_id, thread_root_ts) -> (call_id, segment_count)` for quick badges in Huddles UI.
    pub fn huddle_transcript_counts_by_thread(
        &self,
        workspace: &TeamId,
    ) -> Result<HashMap<(ChannelId, Ts), (String, u64)>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT channel_id, thread_root_ts, MIN(call_id), COUNT(*)
             FROM huddle_transcript
             WHERE workspace_id = ?1 AND thread_root_ts IS NOT NULL AND thread_root_ts != ''
             GROUP BY channel_id, thread_root_ts",
        )?;
        let mut out = HashMap::new();
        let rows = stmt.query_map(params![workspace.as_str()], |row| {
            let ch: String = row.get(0)?;
            let ts: String = row.get(1)?;
            let call_id: String = row.get(2)?;
            let count: i64 = row.get(3)?;
            Ok((
                ChannelId::from(ch),
                Ts::from(ts),
                call_id,
                count.max(0) as u64,
            ))
        })?;
        for row in rows {
            let (ch, ts, call_id, count) = row?;
            out.insert((ch, ts), (call_id, count));
        }
        Ok(out)
    }

    /// Recent recorded huddle transcript sessions, newest first.
    pub fn list_huddle_transcript_sessions(
        &self,
        workspace: &TeamId,
        channel: Option<&ChannelId>,
        limit: usize,
    ) -> Result<Vec<HuddleTranscriptSession>> {
        let mut sql = String::from(SESSION_SELECT_PREFIX);
        let mut bind: Vec<SqlValue> = vec![SqlValue::Text(workspace.as_str().to_owned())];
        if let Some(ch) = channel {
            bind.push(SqlValue::Text(ch.as_str().to_owned()));
            sql.push_str(&format!(" AND channel_id = ?{}", bind.len()));
        }
        sql.push_str(SESSION_GROUP_SUFFIX);
        bind.push(SqlValue::Integer(super::sql_limit(limit)));
        sql.push_str(&format!(" LIMIT ?{}", bind.len()));

        let mut stmt = self.conn.prepare_cached(&sql)?;
        let rows = stmt
            .query_map(params_from_iter(bind), row_to_session)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Full-text search across locally persisted huddle transcripts (diacritic-insensitive
    /// `unicode61` so Swedish `åäö` and ASCII both match cleanly).
    pub fn search_huddle_transcripts(
        &self,
        workspace: &TeamId,
        query: &str,
        channel: Option<&ChannelId>,
        lang: Option<&str>,
        limit: usize,
    ) -> Result<Vec<HuddleTranscriptSegment>> {
        let fts = crate::query::fts_prefix_match(query);
        let lang_prefix = lang
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(escape_like_prefix);

        let (mut sql, mut bind) = if let Some(fts) = fts {
            (
                String::from(
                    "SELECT t.id, t.channel_id, t.call_id, t.thread_root_ts, t.speaker_id, t.lang, t.source, t.text, t.at_ms
                     FROM huddle_transcript_fts f
                     JOIN huddle_transcript t ON t.id = f.rowid
                     WHERE huddle_transcript_fts MATCH ?1 AND t.workspace_id = ?2",
                ),
                vec![
                    SqlValue::Text(fts),
                    SqlValue::Text(workspace.as_str().to_owned()),
                ],
            )
        } else {
            (
                String::from(
                    "SELECT t.id, t.channel_id, t.call_id, t.thread_root_ts, t.speaker_id, t.lang, t.source, t.text, t.at_ms
                     FROM huddle_transcript t
                     WHERE t.workspace_id = ?1",
                ),
                vec![SqlValue::Text(workspace.as_str().to_owned())],
            )
        };

        if let Some(ch) = channel {
            bind.push(SqlValue::Text(ch.as_str().to_owned()));
            sql.push_str(&format!(" AND t.channel_id = ?{}", bind.len()));
        }
        if let Some(lp) = lang_prefix {
            bind.push(SqlValue::Text(lp));
            sql.push_str(&format!(
                " AND LOWER(COALESCE(t.lang, '')) LIKE ?{} ESCAPE '\\'",
                bind.len()
            ));
        }
        bind.push(SqlValue::Integer(super::sql_limit(limit)));
        sql.push_str(&format!(
            " ORDER BY t.at_ms DESC, t.id DESC LIMIT ?{}",
            bind.len()
        ));

        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt
            .query_map(params_from_iter(bind), row_to_segment)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Full-text search across locally persisted huddle transcripts in EVERY workspace stored
    /// in this database, returning workspace attribution per segment (newest first); tests only.
    #[cfg(test)]
    pub fn search_huddle_transcripts_all(
        &self,
        query: &str,
        lang: Option<&str>,
        limit: usize,
    ) -> Result<Vec<WorkspaceHuddleTranscriptSegment>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let fts = crate::query::fts_prefix_match(query);
        let lang_prefix = lang
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(escape_like_prefix);

        let (mut sql, mut bind) = if let Some(fts) = fts {
            (
                String::from(
                    "SELECT t.id, t.channel_id, t.call_id, t.thread_root_ts, t.speaker_id,
                            t.lang, t.source, t.text, t.at_ms, t.workspace_id
                     FROM huddle_transcript_fts f
                     JOIN huddle_transcript t ON t.id = f.rowid
                     WHERE huddle_transcript_fts MATCH ?1",
                ),
                vec![SqlValue::Text(fts)],
            )
        } else {
            (
                String::from(
                    "SELECT t.id, t.channel_id, t.call_id, t.thread_root_ts, t.speaker_id,
                            t.lang, t.source, t.text, t.at_ms, t.workspace_id
                     FROM huddle_transcript t
                     WHERE 1 = 1",
                ),
                Vec::new(),
            )
        };
        if let Some(lp) = lang_prefix {
            bind.push(SqlValue::Text(lp));
            sql.push_str(&format!(
                " AND LOWER(COALESCE(t.lang, '')) LIKE ?{} ESCAPE '\\'",
                bind.len()
            ));
        }
        bind.push(SqlValue::Integer(super::sql_limit(limit)));
        sql.push_str(&format!(
            " ORDER BY t.at_ms DESC, t.id DESC LIMIT ?{}",
            bind.len()
        ));

        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt
            .query_map(params_from_iter(bind), |row| {
                let seg = row_to_segment(row)?;
                let ws: String = row.get(9)?;
                Ok(WorkspaceHuddleTranscriptSegment {
                    workspace: TeamId::from(ws),
                    segment: seg,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Delete every stored transcript segment for `call_id` (returns number of deleted rows).
    pub fn delete_huddle_transcript(&mut self, workspace: &TeamId, call_id: &str) -> Result<usize> {
        self.ensure_writable()?;
        let mut stmt = self.conn.prepare_cached(
            "DELETE FROM huddle_transcript WHERE workspace_id = ?1 AND call_id = ?2",
        )?;
        let deleted = stmt.execute(params![workspace.as_str(), call_id])?;
        if deleted > 0 {
            self.bump_message_revision();
        }
        Ok(deleted)
    }

    /// List persisted `file_transcript` entries for `workspace` (newest updated first), joined
    /// with the newest live carrying message (`NEWEST_FILE_CARRIER_JOIN` when `channel` is `None`,
    /// or the newest live message in `channel` when `Some`).
    ///
    /// Transcripts whose only carrying messages have `deleted = 1` are excluded; unattached
    /// transcripts (no `message_file` rows) are included when `channel` is `None`.
    pub fn list_file_transcripts(
        &self,
        workspace: &TeamId,
        channel: Option<&ChannelId>,
        since_secs: Option<i64>,
        limit: usize,
    ) -> Result<Vec<WorkspaceFileTranscript>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let mut bind: Vec<SqlValue> = vec![SqlValue::Text(workspace.as_str().to_owned())];
        let mut sql = if let Some(ch) = channel {
            bind.push(SqlValue::Text(ch.as_str().to_owned()));
            let ch_param = bind.len();
            format!(
                "SELECT ft.file_id, ft.source, ft.text, ft.cues_json, ft.updated_at,
                        carrier.channel_id, carrier.ts
                 FROM file_transcript ft
                 JOIN message_current carrier ON carrier.id = (
                     SELECT mf.message_id
                     FROM message_file mf
                     JOIN message_current mc ON mc.id = mf.message_id
                     WHERE mf.workspace_id = ft.workspace_id
                       AND mf.file_id = ft.file_id
                       AND mc.channel_id = ?{ch_param}
                       AND mc.deleted = 0
                     ORDER BY mc.ts_key DESC
                     LIMIT 1
                 )
                 WHERE ft.workspace_id = ?1"
            )
        } else {
            format!(
                "SELECT ft.file_id, ft.source, ft.text, ft.cues_json, ft.updated_at,
                        carrier.channel_id, carrier.ts
                 FROM file_transcript ft
                 {NEWEST_FILE_CARRIER_JOIN}
                 WHERE ft.workspace_id = ?1"
            )
        };
        if let Some(cutoff) = since_secs {
            bind.push(SqlValue::Integer(cutoff));
            sql.push_str(&format!(" AND ft.updated_at >= ?{}", bind.len()));
        }
        bind.push(SqlValue::Integer(super::sql_limit(limit)));
        sql.push_str(&format!(
            " ORDER BY ft.updated_at DESC, ft.file_id ASC LIMIT ?{}",
            bind.len()
        ));

        let mut stmt = self.conn.prepare_cached(&sql)?;
        let rows = stmt.query_map(params_from_iter(bind), |r| {
            let fid: String = r.get(0)?;
            let source: String = r.get(1)?;
            let text: String = r.get(2)?;
            let cues_raw: String = r.get(3)?;
            let updated_at: i64 = r.get(4)?;
            let ch: Option<String> = r.get(5)?;
            let message_ts: Option<String> = r.get(6)?;
            Ok(WorkspaceFileTranscript {
                workspace: workspace.clone(),
                transcript: StoredFileTranscript {
                    file_id: crate::types::FileId::from(fid),
                    source,
                    text,
                    cues: decode_file_cues(&cues_raw),
                    updated_at,
                },
                channel: ch.map(ChannelId::from),
                message_ts: message_ts.map(Ts::from),
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }
}

#[cfg(test)]
mod list_file_transcripts_tests {
    use super::*;
    use crate::types::{File, FileId, TranscriptCue};

    #[test]
    fn list_file_transcripts_excludes_deleted_only_and_populates_channel_metadata() {
        let mut store = Store::open_in_memory().expect("in-memory store");
        let ws = TeamId::from("T1");
        let ch_eng = ChannelId::from("C_ENG");
        let ch_other = ChannelId::from("C_OTHER");

        let del_msg = Message {
            ts: Ts::from("1700000100.000100"),
            text: "deleted clip".into(),
            files: vec![File {
                id: FileId::from("F_DEL"),
                ..Default::default()
            }],
            ..Default::default()
        };
        let live_msg = Message {
            ts: Ts::from("1700000200.000100"),
            text: "live clip".into(),
            files: vec![File {
                id: FileId::from("F_LIVE"),
                ..Default::default()
            }],
            ..Default::default()
        };
        let shared_newer_msg = Message {
            ts: Ts::from("1700000300.000100"),
            text: "shared newer".into(),
            files: vec![File {
                id: FileId::from("F_LIVE"),
                ..Default::default()
            }],
            ..Default::default()
        };
        let partial_del_eng_msg = Message {
            ts: Ts::from("1700000150.000100"),
            text: "deleted in eng only".into(),
            files: vec![File {
                id: FileId::from("F_PARTIAL_DEL"),
                ..Default::default()
            }],
            ..Default::default()
        };
        let partial_live_other_msg = Message {
            ts: Ts::from("1700000250.000100"),
            text: "still live in other".into(),
            files: vec![File {
                id: FileId::from("F_PARTIAL_DEL"),
                ..Default::default()
            }],
            ..Default::default()
        };
        store
            .upsert_messages(
                &ws,
                &ch_eng,
                &[
                    del_msg.clone(),
                    live_msg.clone(),
                    partial_del_eng_msg.clone(),
                ],
            )
            .expect("upsert eng");
        store
            .upsert_messages(
                &ws,
                &ch_other,
                &[shared_newer_msg.clone(), partial_live_other_msg.clone()],
            )
            .expect("upsert other");

        store
            .upsert_file_transcript(&ws, &FileId::from("F_DEL"), "whisper", "secret deleted")
            .expect("del transcript");
        store
            .upsert_file_transcript_with_cues(
                &ws,
                &FileId::from("F_LIVE"),
                "whisper",
                "live transcript",
                &[TranscriptCue {
                    start_secs: 0.0,
                    end_secs: 4.5,
                    text: "live transcript".into(),
                }],
            )
            .expect("live transcript");
        store
            .upsert_file_transcript(
                &ws,
                &FileId::from("F_PARTIAL_DEL"),
                "whisper",
                "deleted in eng live in other",
            )
            .expect("partial del transcript");
        store
            .upsert_file_transcript(&ws, &FileId::from("F_UNATTACHED"), "whisper", "standalone")
            .expect("unattached transcript");

        // Stamp deterministic updated_at timestamps for since_secs and limit ordering assertions.
        for (fid, updated_at) in [
            ("F_UNATTACHED", 1_000_i64),
            ("F_PARTIAL_DEL", 2_000_i64),
            ("F_LIVE", 3_000_i64),
        ] {
            store
                .conn
                .execute(
                    "UPDATE file_transcript SET updated_at = ?1
                     WHERE workspace_id = ?2 AND file_id = ?3",
                    params![updated_at, ws.as_str(), fid],
                )
                .expect("stamp updated_at");
        }

        store
            .record_deletion(&ws, &ch_eng, &del_msg.ts, None, None)
            .expect("delete del_msg");
        store
            .record_deletion(&ws, &ch_eng, &partial_del_eng_msg.ts, None, None)
            .expect("delete partial_del_eng_msg");

        // Unfiltered: excludes F_DEL, includes F_LIVE (newest carrier C_OTHER), F_PARTIAL_DEL
        // (live carrier C_OTHER), and F_UNATTACHED, ordered newest updated_at first.
        let all = store
            .list_file_transcripts(&ws, None, None, 10)
            .expect("list all");
        let ids: Vec<&str> = all.iter().map(|e| e.transcript.file_id.as_str()).collect();
        assert_eq!(ids, vec!["F_LIVE", "F_PARTIAL_DEL", "F_UNATTACHED"]);
        let live_entry = all
            .iter()
            .find(|e| e.transcript.file_id.as_str() == "F_LIVE")
            .expect("F_LIVE present");
        assert_eq!(live_entry.channel.as_ref(), Some(&ch_other));
        assert_eq!(live_entry.message_ts.as_ref(), Some(&shared_newer_msg.ts));
        assert_eq!(live_entry.transcript.cues.len(), 1);
        let partial_entry = all
            .iter()
            .find(|e| e.transcript.file_id.as_str() == "F_PARTIAL_DEL")
            .expect("F_PARTIAL_DEL present");
        assert_eq!(partial_entry.channel.as_ref(), Some(&ch_other));
        assert_eq!(
            partial_entry.message_ts.as_ref(),
            Some(&partial_live_other_msg.ts)
        );
        let unattached = all
            .iter()
            .find(|e| e.transcript.file_id.as_str() == "F_UNATTACHED")
            .expect("F_UNATTACHED present");
        assert_eq!(unattached.channel, None);
        assert_eq!(unattached.message_ts, None);

        // Filtered by C_ENG: includes F_LIVE (anchored to C_ENG live message), excludes F_DEL,
        // F_PARTIAL_DEL (deleted in C_ENG even though still live in C_OTHER), and F_UNATTACHED.
        let eng = store
            .list_file_transcripts(&ws, Some(&ch_eng), None, 10)
            .expect("list eng");
        assert_eq!(eng.len(), 1);
        assert_eq!(eng[0].transcript.file_id.as_str(), "F_LIVE");
        assert_eq!(eng[0].channel.as_ref(), Some(&ch_eng));
        assert_eq!(eng[0].message_ts.as_ref(), Some(&live_msg.ts));

        // Filtered by C_OTHER: includes both F_LIVE and F_PARTIAL_DEL anchored to C_OTHER.
        let other = store
            .list_file_transcripts(&ws, Some(&ch_other), None, 10)
            .expect("list other");
        let other_ids: Vec<&str> = other
            .iter()
            .map(|e| e.transcript.file_id.as_str())
            .collect();
        assert_eq!(other_ids, vec!["F_LIVE", "F_PARTIAL_DEL"]);

        // since_secs cutoff is inclusive on `updated_at >= cutoff`.
        let since_2000 = store
            .list_file_transcripts(&ws, None, Some(2_000), 10)
            .expect("since 2000");
        let since_2000_ids: Vec<&str> = since_2000
            .iter()
            .map(|e| e.transcript.file_id.as_str())
            .collect();
        assert_eq!(since_2000_ids, vec!["F_LIVE", "F_PARTIAL_DEL"]);

        let since_2500 = store
            .list_file_transcripts(&ws, None, Some(2_500), 10)
            .expect("since 2500");
        let since_2500_ids: Vec<&str> = since_2500
            .iter()
            .map(|e| e.transcript.file_id.as_str())
            .collect();
        assert_eq!(since_2500_ids, vec!["F_LIVE"]);

        assert!(
            store
                .list_file_transcripts(&ws, None, Some(4_000), 10)
                .expect("since future")
                .is_empty()
        );

        // limit = 0 returns empty for both unfiltered and channel-scoped queries.
        assert!(
            store
                .list_file_transcripts(&ws, None, None, 0)
                .expect("limit 0 all")
                .is_empty()
        );
        assert!(
            store
                .list_file_transcripts(&ws, Some(&ch_eng), None, 0)
                .expect("limit 0 eng")
                .is_empty()
        );

        // limit truncation keeps the newest updated_at rows.
        let top_one = store
            .list_file_transcripts(&ws, None, None, 1)
            .expect("limit 1");
        assert_eq!(top_one.len(), 1);
        assert_eq!(top_one[0].transcript.file_id.as_str(), "F_LIVE");

        let top_two = store
            .list_file_transcripts(&ws, None, None, 2)
            .expect("limit 2");
        let top_two_ids: Vec<&str> = top_two
            .iter()
            .map(|e| e.transcript.file_id.as_str())
            .collect();
        assert_eq!(top_two_ids, vec!["F_LIVE", "F_PARTIAL_DEL"]);
    }
}
