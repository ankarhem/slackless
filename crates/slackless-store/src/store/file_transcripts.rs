//! Persisted audio/video file transcripts (`file_transcript`) and message-file FTS5 indexing.

use super::*;
use crate::types::{File, FileId, TranscriptCue};

/// A persisted transcript for an audio or video file attached to one or more messages.
#[derive(Debug, Clone, PartialEq)]
pub struct StoredFileTranscript {
    pub file_id: FileId,
    pub source: String,
    pub text: String,
    pub cues: Vec<TranscriptCue>,
    pub updated_at: i64,
}

fn decode_cues_json(raw: &str) -> Vec<TranscriptCue> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    serde_json::from_str::<Vec<TranscriptCue>>(trimmed).unwrap_or_default()
}

/// A matched `file_transcript` row attributed to its workspace (plus optional carrying message).
#[derive(Debug, Clone, PartialEq)]
pub struct WorkspaceFileTranscript {
    pub workspace: TeamId,
    pub transcript: StoredFileTranscript,
    /// Channel & ts of the newest live message carrying the file, if any.
    pub channel: Option<ChannelId>,
    pub message_ts: Option<Ts>,
}

/// Extract Slack's inline clip transcript text from a [`File`]'s metadata
/// (`extra["transcription"]["preview"]["content"]`, `extra["transcription"]["text"]`, or
/// `extra["transcript"]`), trimmed and non-empty.
pub fn extract_inline_file_transcript(file: &File) -> Option<String> {
    if let Some(t) = file.extra.get("transcription") {
        if let Some(s) = t
            .get("preview")
            .and_then(|p| p.get("content"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(s.to_owned());
        }
        if let Some(s) = t
            .get("text")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(s.to_owned());
        }
    }
    file.extra
        .get("transcript")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

/// Extract searchable inline body text for snippets and canvases attached to a message:
/// `file.preview`, `extra["plain_text"]`, `extra["preview_plain_text"]`, `extra["canvas_markdown"]`,
/// `extra["canvas_text"]`, `extra["markdown"]`, and `extra["document_content"]`.
pub fn extract_inline_file_body(file: &File) -> Option<String> {
    fn push_unique<'a>(parts: &mut Vec<&'a str>, s: &'a str) {
        let trimmed = s.trim();
        if !trimmed.is_empty() && !parts.contains(&trimmed) {
            parts.push(trimmed);
        }
    }

    let mut parts: Vec<&str> = Vec::new();
    if let Some(preview) = file.preview.as_deref() {
        push_unique(&mut parts, preview);
    }
    for key in [
        "plain_text",
        "preview_plain_text",
        "canvas_markdown",
        "canvas_text",
        "markdown",
        "document_content",
    ] {
        if let Some(val) = file.extra.get(key).and_then(|v| v.as_str()) {
            push_unique(&mut parts, val);
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(" "))
    }
}

/// Combine transcripts and inline snippet/canvas body text for every file attached to a message:
/// prefer the persisted `file_transcript.text` for `(workspace, file.id)` when present, falling
/// back to [`extract_inline_file_transcript`], and append [`extract_inline_file_body`] when
/// distinct so snippets, canvases, and spoken clips are all searchable in `message_fts`.
pub(super) fn compute_message_file_transcripts(
    tx: &Transaction<'_>,
    workspace: &TeamId,
    files: &[File],
) -> Result<String> {
    if files.is_empty() {
        return Ok(String::new());
    }
    let mut stmt = tx.prepare_cached(
        "SELECT text FROM file_transcript WHERE workspace_id = ?1 AND file_id = ?2",
    )?;
    let mut parts: Vec<String> = Vec::new();
    for file in files {
        let stored = if file.id.as_str().is_empty() {
            None
        } else {
            stmt.query_row(params![workspace.as_str(), file.id.as_str()], |r| {
                r.get::<_, String>(0)
            })
            .optional()?
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
        };
        let transcript = stored.or_else(|| extract_inline_file_transcript(file));
        if let Some(text) = &transcript {
            parts.push(text.clone());
        }
        if let Some(body) = extract_inline_file_body(file)
            && transcript.as_deref() != Some(body.as_str())
        {
            parts.push(body);
        }
    }
    Ok(parts.join(" "))
}

/// Recompute `message_current.file_transcripts` (firing `message_current_au` into `message_fts`)
/// for every message linked to `(workspace, file_id)` in `message_file`.
fn refresh_messages_for_file(
    tx: &Transaction<'_>,
    workspace: &TeamId,
    file_id: &FileId,
) -> Result<usize> {
    let message_ids: Vec<i64> = {
        let mut stmt = tx.prepare_cached(
            "SELECT message_id FROM message_file
             WHERE workspace_id = ?1 AND file_id = ?2",
        )?;
        let rows = stmt.query_map(params![workspace.as_str(), file_id.as_str()], |r| r.get(0))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    if message_ids.is_empty() {
        return Ok(0);
    }

    let mut updated = 0usize;
    for message_id in message_ids {
        let json: Option<String> = {
            let mut stmt = tx.prepare_cached("SELECT json FROM message_current WHERE id = ?1")?;
            stmt.query_row(params![message_id], |r| {
                Ok(decode_json_value(r.get_ref(0)?).ok())
            })
            .optional()?
            .flatten()
        };
        let Some(json) = json else {
            continue;
        };
        let Ok(message) = serde_json::from_str::<Message>(&json) else {
            continue;
        };
        let combined = compute_message_file_transcripts(tx, workspace, &message.files)?;
        let mut upd =
            tx.prepare_cached("UPDATE message_current SET file_transcripts = ?1 WHERE id = ?2")?;
        updated += upd.execute(params![combined, message_id])?;
    }
    Ok(updated)
}

fn map_workspace_file_transcript(
    r: &rusqlite::Row<'_>,
) -> rusqlite::Result<WorkspaceFileTranscript> {
    let ws: String = r.get(0)?;
    let fid: String = r.get(1)?;
    let source: String = r.get(2)?;
    let text: String = r.get(3)?;
    let cues_raw: String = r.get(4)?;
    let updated_at: i64 = r.get(5)?;
    let channel: Option<String> = r.get(6)?;
    let message_ts: Option<String> = r.get(7)?;
    Ok(WorkspaceFileTranscript {
        workspace: TeamId::from(ws),
        transcript: StoredFileTranscript {
            file_id: FileId::from(fid),
            source,
            text,
            cues: decode_cues_json(&cues_raw),
            updated_at,
        },
        channel: channel.map(ChannelId::from),
        message_ts: message_ts.map(Ts::from),
    })
}

fn transcript_matches_terms(
    transcript: &StoredFileTranscript,
    terms: &[String],
    excluded: &[String],
) -> bool {
    if terms.is_empty() && excluded.is_empty() {
        return true;
    }
    let lower = transcript.text.to_lowercase();
    let id_lower = transcript.file_id.as_str().to_lowercase();
    let matches_pos = terms
        .iter()
        .all(|t| lower.contains(t.as_str()) || id_lower.contains(t.as_str()));
    if !matches_pos {
        return false;
    }
    !excluded
        .iter()
        .any(|t| lower.contains(t.as_str()) || id_lower.contains(t.as_str()))
}

impl Store {
    /// Persist a video/audio file transcript and update `message_current.file_transcripts` (and
    /// `message_fts`) for every message carrying `(workspace, file_id)`. Returns the number of
    /// messages updated.
    pub fn upsert_file_transcript(
        &mut self,
        workspace: &TeamId,
        file_id: &FileId,
        source: &str,
        text: &str,
    ) -> Result<usize> {
        self.upsert_file_transcript_with_cues(workspace, file_id, source, text, &[])
    }

    /// Persist a video/audio file transcript together with timed [`TranscriptCue`] entries. Plain
    /// `text` stays indexed in `message_current.file_transcripts` / `message_fts` while `cues` are
    /// preserved in `file_transcript.cues_json` for clickable seek & live highlighting.
    pub fn upsert_file_transcript_with_cues(
        &mut self,
        workspace: &TeamId,
        file_id: &FileId,
        source: &str,
        text: &str,
        cues: &[TranscriptCue],
    ) -> Result<usize> {
        self.ensure_writable()?;
        if file_id.as_str().trim().is_empty() {
            return Ok(0);
        }
        let trimmed = text.trim();
        let fallback_from_cues;
        let effective_text = if trimmed.is_empty() {
            fallback_from_cues = TranscriptCue::plain_text(cues);
            fallback_from_cues.as_str()
        } else {
            trimmed
        };
        if effective_text.is_empty() {
            return Ok(0);
        }
        let cues_json = if cues.is_empty() {
            String::new()
        } else {
            serde_json::to_string(cues).unwrap_or_default()
        };
        let tx = self.conn.transaction()?;
        {
            let mut stmt = tx.prepare_cached(
                "INSERT INTO file_transcript (workspace_id, file_id, source, text, cues_json, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT (workspace_id, file_id) DO UPDATE SET
                     source = excluded.source,
                     text = excluded.text,
                     cues_json = CASE
                         WHEN excluded.cues_json != '' THEN excluded.cues_json
                         WHEN excluded.text = file_transcript.text THEN file_transcript.cues_json
                         ELSE ''
                     END,
                     updated_at = excluded.updated_at",
            )?;
            stmt.execute(params![
                workspace.as_str(),
                file_id.as_str(),
                source,
                effective_text,
                cues_json,
                now_epoch_secs(),
            ])?;
        }
        let updated = refresh_messages_for_file(&tx, workspace, file_id)?;
        tx.commit()?;
        self.bump_message_revision();
        Ok(updated)
    }

    /// Look up one stored file transcript by `(workspace, file_id)`.
    pub fn file_transcript(
        &self,
        workspace: &TeamId,
        file_id: &FileId,
    ) -> Result<Option<StoredFileTranscript>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT file_id, source, text, cues_json, updated_at FROM file_transcript
             WHERE workspace_id = ?1 AND file_id = ?2",
        )?;
        Ok(stmt
            .query_row(params![workspace.as_str(), file_id.as_str()], |r| {
                let id: String = r.get(0)?;
                let cues_raw: String = r.get(3)?;
                Ok(StoredFileTranscript {
                    file_id: FileId::from(id),
                    source: r.get(1)?,
                    text: r.get(2)?,
                    cues: decode_cues_json(&cues_raw),
                    updated_at: r.get(4)?,
                })
            })
            .optional()?)
    }

    /// Load every stored file transcript in `workspace` as `file_id -> text` in one query.
    pub fn all_file_transcripts(&self, workspace: &TeamId) -> Result<HashMap<FileId, String>> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT file_id, text FROM file_transcript WHERE workspace_id = ?1")?;
        let rows = stmt.query_map(params![workspace.as_str()], |r| {
            Ok((FileId::from(r.get::<_, String>(0)?), r.get::<_, String>(1)?))
        })?;
        let mut out = HashMap::new();
        for row in rows {
            let (id, text) = row?;
            out.insert(id, text);
        }
        Ok(out)
    }

    /// Return the distinct `file_id`s that have a persisted transcript and are attached to at
    /// least one non-deleted message in `channel` (without any message-count truncation cap).
    pub fn file_transcript_ids_in_channel(
        &self,
        workspace: &TeamId,
        channel: &ChannelId,
    ) -> Result<HashSet<FileId>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT DISTINCT ft.file_id
             FROM file_transcript ft
             JOIN message_file mf
               ON mf.workspace_id = ft.workspace_id AND mf.file_id = ft.file_id
             JOIN message_current mc
               ON mc.id = mf.message_id
             WHERE ft.workspace_id = ?1
               AND mc.channel_id = ?2
               AND mc.deleted = 0",
        )?;
        let rows = stmt.query_map(params![workspace.as_str(), channel.as_str()], |r| {
            Ok(FileId::from(r.get::<_, String>(0)?))
        })?;
        let mut out = HashSet::new();
        for row in rows {
            out.insert(row?);
        }
        Ok(out)
    }

    /// Load timed transcript cues for every file in `workspace` that has stored cue timestamps.
    pub fn all_file_transcript_cues(
        &self,
        workspace: &TeamId,
    ) -> Result<HashMap<FileId, Vec<TranscriptCue>>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT file_id, cues_json FROM file_transcript
             WHERE workspace_id = ?1 AND cues_json != ''",
        )?;
        let rows = stmt.query_map(params![workspace.as_str()], |r| {
            Ok((FileId::from(r.get::<_, String>(0)?), r.get::<_, String>(1)?))
        })?;
        let mut out = HashMap::new();
        for row in rows {
            let (id, raw) = row?;
            let cues = decode_cues_json(&raw);
            if !cues.is_empty() {
                out.insert(id, cues);
            }
        }
        Ok(out)
    }

    /// Search persisted `file_transcript` entries in one `workspace` (or across ALL stored
    /// workspaces when `workspace` is `None`). Matches every positive term in `query`
    /// case-insensitively (with trailing `*` treated as a substring stem) and excludes any
    /// `excluded_terms`, returning newest-updated transcripts first along with the coordinates
    /// of the newest live message carrying each file (`NEWEST_FILE_CARRIER_JOIN`).
    pub fn search_file_transcripts(
        &self,
        workspace: Option<&TeamId>,
        query: &SearchQuery,
        limit: usize,
    ) -> Result<Vec<WorkspaceFileTranscript>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let terms: Vec<String> = query
            .terms
            .iter()
            .map(|t| t.trim_end_matches('*').to_lowercase())
            .filter(|t| !t.is_empty())
            .collect();
        let excluded: Vec<String> = query
            .excluded_terms
            .iter()
            .map(|t| t.trim_end_matches('*').to_lowercase())
            .filter(|t| !t.is_empty())
            .collect();
        if (!query.terms.is_empty() && terms.is_empty())
            || (terms.is_empty() && excluded.is_empty())
        {
            return Ok(Vec::new());
        }

        let mut sql = format!(
            "SELECT ft.workspace_id, ft.file_id, ft.source, ft.text, ft.cues_json, ft.updated_at,
                    carrier.channel_id, carrier.ts
             FROM file_transcript ft
             {NEWEST_FILE_CARRIER_JOIN}"
        );
        let mut args: Vec<SqlValue> = Vec::new();
        if let Some(ws) = workspace {
            sql.push_str(" WHERE ft.workspace_id = ?1");
            args.push(SqlValue::Text(ws.as_str().to_owned()));
        }
        sql.push_str(" ORDER BY ft.updated_at DESC, ft.file_id ASC");

        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(args), map_workspace_file_transcript)?;

        let mut out = Vec::new();
        for row in rows {
            let entry = row?;
            if !transcript_matches_terms(&entry.transcript, &terms, &excluded) {
                continue;
            }
            out.push(entry);
            if out.len() >= limit {
                break;
            }
        }
        Ok(out)
    }

    /// Search persisted `file_transcript` entries in `workspace`, scoping carrying messages to
    /// `channels` (`mc.channel_id IN (...)`) when `Some`.
    ///
    /// When `channels` is `Some(chs)`:
    /// - returns empty if `chs` is empty;
    /// - matches only transcripts with at least one non-deleted carrying message in `chs`,
    ///   anchored to the newest live carrying message inside `chs` (so a file shared across `#eng`
    ///   and a newer `#random` post still matches `in:#eng` with `#eng`'s carrier timestamp);
    /// - permits filter-only queries (empty positive and excluded terms) so `in:#eng` and
    ///   `in:#eng in:#ops` list matching channel transcripts.
    ///
    /// When `channels` is `None`, delegates to [`Self::search_file_transcripts`].
    pub fn search_file_transcripts_in_channels(
        &self,
        workspace: &TeamId,
        query: &SearchQuery,
        channels: Option<&[ChannelId]>,
        limit: usize,
    ) -> Result<Vec<WorkspaceFileTranscript>> {
        let Some(channels) = channels else {
            return self.search_file_transcripts(Some(workspace), query, limit);
        };
        if limit == 0 || channels.is_empty() {
            return Ok(Vec::new());
        }
        let terms: Vec<String> = query
            .terms
            .iter()
            .map(|t| t.trim_end_matches('*').to_lowercase())
            .filter(|t| !t.is_empty())
            .collect();
        let excluded: Vec<String> = query
            .excluded_terms
            .iter()
            .map(|t| t.trim_end_matches('*').to_lowercase())
            .filter(|t| !t.is_empty())
            .collect();
        if !query.terms.is_empty() && terms.is_empty() {
            return Ok(Vec::new());
        }

        let mut args: Vec<SqlValue> = Vec::with_capacity(channels.len() + 2);
        args.push(SqlValue::Text(workspace.as_str().to_owned()));
        let mut seen = HashSet::with_capacity(channels.len());
        let mut in_placeholders = Vec::with_capacity(channels.len());
        for ch in channels {
            if seen.insert(ch.as_str()) {
                args.push(SqlValue::Text(ch.as_str().to_owned()));
                in_placeholders.push(format!("?{}", args.len()));
            }
        }
        let in_clause = in_placeholders.join(", ");
        let mut sql = format!(
            "SELECT ft.workspace_id, ft.file_id, ft.source, ft.text, ft.cues_json, ft.updated_at,
                    carrier.channel_id, carrier.ts
             FROM file_transcript ft
             JOIN message_current carrier ON carrier.id = (
                 SELECT mf.message_id
                 FROM message_file mf
                 JOIN message_current mc ON mc.id = mf.message_id
                 WHERE mf.workspace_id = ft.workspace_id
                   AND mf.file_id = ft.file_id
                   AND mc.channel_id IN ({in_clause})
                   AND mc.deleted = 0
                 ORDER BY mc.ts_key DESC
                 LIMIT 1
             )
             WHERE ft.workspace_id = ?1
             ORDER BY ft.updated_at DESC, ft.file_id ASC"
        );
        if terms.is_empty() && excluded.is_empty() {
            args.push(SqlValue::Integer(super::sql_limit(limit)));
            sql.push_str(&format!(" LIMIT ?{}", args.len()));
        }

        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(args), map_workspace_file_transcript)?;

        let mut out = Vec::new();
        for row in rows {
            let entry = row?;
            if !transcript_matches_terms(&entry.transcript, &terms, &excluded) {
                continue;
            }
            out.push(entry);
            if out.len() >= limit {
                break;
            }
        }
        Ok(out)
    }

    /// Delete a persisted file transcript and refresh affected messages' `file_transcripts` (and
    /// `message_fts`). Returns `true` if a stored transcript existed and was deleted.
    #[cfg(test)]
    pub fn delete_file_transcript(&mut self, workspace: &TeamId, file_id: &FileId) -> Result<bool> {
        self.ensure_writable()?;
        let tx = self.conn.transaction()?;
        let deleted = {
            let mut stmt = tx.prepare_cached(
                "DELETE FROM file_transcript WHERE workspace_id = ?1 AND file_id = ?2",
            )?;
            stmt.execute(params![workspace.as_str(), file_id.as_str()])?
        };
        if deleted > 0 {
            refresh_messages_for_file(&tx, workspace, file_id)?;
        }
        tx.commit()?;
        if deleted > 0 {
            self.bump_message_revision();
            Ok(true)
        } else {
            Ok(false)
        }
    }
}

#[cfg(test)]
mod search_file_transcripts_in_channels_tests {
    use super::*;

    #[test]
    fn search_file_transcripts_in_channels_anchors_shared_files_to_allowed_channels() {
        let mut store = Store::open_in_memory().expect("in-memory store");
        let ws = TeamId::from("T1");
        let ch_eng = ChannelId::from("C_ENG");
        let ch_ops = ChannelId::from("C_OPS");
        let ch_random = ChannelId::from("C_RANDOM");

        let shared_eng = Message {
            ts: Ts::from("1700000100.000100"),
            text: "shared in eng".into(),
            files: vec![File {
                id: FileId::from("F_SHARED"),
                ..Default::default()
            }],
            ..Default::default()
        };
        let shared_random = Message {
            ts: Ts::from("1700000500.000100"),
            text: "shared newer in random".into(),
            files: vec![File {
                id: FileId::from("F_SHARED"),
                ..Default::default()
            }],
            ..Default::default()
        };
        let ops_only = Message {
            ts: Ts::from("1700000200.000100"),
            text: "ops clip".into(),
            files: vec![File {
                id: FileId::from("F_OPS"),
                ..Default::default()
            }],
            ..Default::default()
        };
        let deleted_in_eng = Message {
            ts: Ts::from("1700000150.000100"),
            text: "deleted in eng".into(),
            files: vec![File {
                id: FileId::from("F_DEL_ENG"),
                ..Default::default()
            }],
            ..Default::default()
        };
        let live_in_random = Message {
            ts: Ts::from("1700000300.000100"),
            text: "still live in random".into(),
            files: vec![File {
                id: FileId::from("F_DEL_ENG"),
                ..Default::default()
            }],
            ..Default::default()
        };

        store
            .upsert_messages(&ws, &ch_eng, &[shared_eng.clone(), deleted_in_eng.clone()])
            .expect("upsert eng");
        store
            .upsert_message(&ws, &ch_ops, &ops_only)
            .expect("upsert ops");
        store
            .upsert_messages(&ws, &ch_random, &[shared_random, live_in_random])
            .expect("upsert random");
        store
            .record_deletion(&ws, &ch_eng, &deleted_in_eng.ts, None, None)
            .expect("delete in eng");

        store
            .upsert_file_transcript(
                &ws,
                &FileId::from("F_SHARED"),
                "whisper",
                "deploy checklist shared",
            )
            .expect("shared transcript");
        store
            .upsert_file_transcript(
                &ws,
                &FileId::from("F_OPS"),
                "whisper",
                "deploy checklist ops draft",
            )
            .expect("ops transcript");
        store
            .upsert_file_transcript(
                &ws,
                &FileId::from("F_DEL_ENG"),
                "whisper",
                "deploy deleted from eng",
            )
            .expect("del eng transcript");

        // Single allowed channel: finds F_SHARED anchored to C_ENG's older ts (not C_RANDOM)
        // and excludes F_DEL_ENG whose only C_ENG carrier is deleted.
        let eng_deploy = store
            .search_file_transcripts_in_channels(
                &ws,
                &SearchQuery::parse("deploy"),
                Some(std::slice::from_ref(&ch_eng)),
                10,
            )
            .expect("eng deploy");
        assert_eq!(eng_deploy.len(), 1);
        assert_eq!(eng_deploy[0].transcript.file_id.as_str(), "F_SHARED");
        assert_eq!(eng_deploy[0].channel.as_ref(), Some(&ch_eng));
        assert_eq!(eng_deploy[0].message_ts.as_ref(), Some(&shared_eng.ts));

        // Multi-channel filter-only query: finds both F_SHARED (anchored to C_ENG) and F_OPS.
        let eng_and_ops = [ch_eng.clone(), ch_ops];
        let eng_or_ops = store
            .search_file_transcripts_in_channels(
                &ws,
                &SearchQuery::parse(""),
                Some(eng_and_ops.as_slice()),
                10,
            )
            .expect("eng or ops");
        let ids: Vec<&str> = eng_or_ops
            .iter()
            .map(|e| e.transcript.file_id.as_str())
            .collect();
        assert_eq!(ids.len(), 2);
        assert!(ids.contains(&"F_SHARED"));
        assert!(ids.contains(&"F_OPS"));

        // Excluded term inside multi-channel query drops F_OPS ("draft").
        let no_draft = store
            .search_file_transcripts_in_channels(
                &ws,
                &SearchQuery::parse("deploy -draft"),
                Some(eng_and_ops.as_slice()),
                10,
            )
            .expect("no draft");
        assert_eq!(no_draft.len(), 1);
        assert_eq!(no_draft[0].transcript.file_id.as_str(), "F_SHARED");

        // Edge cases: empty channel slice and limit == 0 both return empty.
        let empty: &[ChannelId] = &[];
        assert!(
            store
                .search_file_transcripts_in_channels(
                    &ws,
                    &SearchQuery::parse("deploy"),
                    Some(empty),
                    10
                )
                .expect("empty channels")
                .is_empty()
        );
        assert!(
            store
                .search_file_transcripts_in_channels(
                    &ws,
                    &SearchQuery::parse("deploy"),
                    Some(std::slice::from_ref(&ch_eng)),
                    0
                )
                .expect("limit 0")
                .is_empty()
        );
    }

    #[test]
    fn search_file_transcripts_pure_exclusion_filters_matching_transcripts() {
        let mut store = Store::open_in_memory().expect("in-memory store");
        let ws = TeamId::from("T1");
        let ch = ChannelId::from("C_ENG");

        let secret_msg = Message {
            ts: Ts::from("1700000100.000100"),
            text: "secret clip".into(),
            files: vec![File {
                id: FileId::from("F_SECRET"),
                ..Default::default()
            }],
            ..Default::default()
        };
        let public_msg = Message {
            ts: Ts::from("1700000200.000100"),
            text: "public clip".into(),
            files: vec![File {
                id: FileId::from("F_PUBLIC"),
                ..Default::default()
            }],
            ..Default::default()
        };
        store
            .upsert_messages(&ws, &ch, &[secret_msg, public_msg])
            .expect("upsert messages");

        store
            .upsert_file_transcript(
                &ws,
                &FileId::from("F_SECRET"),
                "whisper",
                "top secret roadmap",
            )
            .expect("secret transcript");
        store
            .upsert_file_transcript(
                &ws,
                &FileId::from("F_PUBLIC"),
                "whisper",
                "public release notes",
            )
            .expect("public transcript");

        let query = SearchQuery::parse("-secret");
        assert!(query.terms.is_empty());
        assert_eq!(query.excluded_terms, vec!["secret"]);

        let ws_hits = store
            .search_file_transcripts(Some(&ws), &query, 10)
            .expect("workspace pure exclusion");
        assert_eq!(ws_hits.len(), 1);
        assert_eq!(ws_hits[0].transcript.file_id.as_str(), "F_PUBLIC");

        let ch_hits = store
            .search_file_transcripts_in_channels(&ws, &query, Some(std::slice::from_ref(&ch)), 10)
            .expect("channel pure exclusion");
        assert_eq!(ch_hits.len(), 1);
        assert_eq!(ch_hits[0].transcript.file_id.as_str(), "F_PUBLIC");
    }

    #[test]
    fn search_file_transcripts_in_channels_filters_before_applying_limit() {
        let mut store = Store::open_in_memory().expect("in-memory store");
        let ws = TeamId::from("T1");
        let ch = ChannelId::from("C_ENG");

        let msg_newest = Message {
            ts: Ts::from("1700000300.000100"),
            text: "newest clip".into(),
            files: vec![File {
                id: FileId::from("F_1_NOISE"),
                ..Default::default()
            }],
            ..Default::default()
        };
        let msg_middle = Message {
            ts: Ts::from("1700000200.000100"),
            text: "middle clip".into(),
            files: vec![File {
                id: FileId::from("F_2_OTHER"),
                ..Default::default()
            }],
            ..Default::default()
        };
        let msg_oldest = Message {
            ts: Ts::from("1700000100.000100"),
            text: "oldest clip".into(),
            files: vec![File {
                id: FileId::from("F_3_NEEDLE"),
                ..Default::default()
            }],
            ..Default::default()
        };
        store
            .upsert_messages(&ws, &ch, &[msg_oldest, msg_middle, msg_newest])
            .expect("upsert messages");

        store
            .upsert_file_transcript(
                &ws,
                &FileId::from("F_1_NOISE"),
                "whisper",
                "background noise chatter",
            )
            .expect("noise transcript");
        store
            .upsert_file_transcript(
                &ws,
                &FileId::from("F_2_OTHER"),
                "whisper",
                "general status update",
            )
            .expect("other transcript");
        store
            .upsert_file_transcript(
                &ws,
                &FileId::from("F_3_NEEDLE"),
                "whisper",
                "found the needle here",
            )
            .expect("needle transcript");

        for (file_id, updated_at) in [
            ("F_1_NOISE", 300_i64),
            ("F_2_OTHER", 200_i64),
            ("F_3_NEEDLE", 100_i64),
        ] {
            store
                .conn
                .execute(
                    "UPDATE file_transcript SET updated_at = ?1 WHERE workspace_id = ?2 AND file_id = ?3",
                    params![updated_at, ws.as_str(), file_id],
                )
                .expect("set updated_at");
        }

        // Positive term query with limit = 1 must scan past the two newer non-matching rows
        // instead of applying SQL LIMIT 1 before term filtering.
        let needle_hits = store
            .search_file_transcripts_in_channels(
                &ws,
                &SearchQuery::parse("needle"),
                Some(std::slice::from_ref(&ch)),
                1,
            )
            .expect("needle search");
        assert_eq!(needle_hits.len(), 1);
        assert_eq!(needle_hits[0].transcript.file_id.as_str(), "F_3_NEEDLE");

        // Pure-exclusion query with limit = 1 must skip the newest excluded row and return the
        // newest non-excluded older transcript.
        let non_noise_hits = store
            .search_file_transcripts_in_channels(
                &ws,
                &SearchQuery::parse("-noise"),
                Some(std::slice::from_ref(&ch)),
                1,
            )
            .expect("non-noise search");
        assert_eq!(non_noise_hits.len(), 1);
        assert_eq!(non_noise_hits[0].transcript.file_id.as_str(), "F_2_OTHER");
    }
}
