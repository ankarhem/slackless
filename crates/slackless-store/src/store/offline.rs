//! Durable FIFO offline mutation queue (`offline_queue`).

use super::*;

impl Store {
    /// Append a serialized offline mutation payload for `workspace`, returning its row id.
    pub fn enqueue_offline(&mut self, workspace: &TeamId, payload: &str) -> Result<i64> {
        self.ensure_writable()?;
        let mut stmt = self.conn.prepare_cached(
            "INSERT INTO offline_queue (workspace_id, payload, created_at) VALUES (?1, ?2, ?3)",
        )?;
        stmt.execute(params![workspace.as_str(), payload, now_epoch_secs()])?;
        Ok(self.conn.last_insert_rowid())
    }

    /// List persisted offline mutations for `workspace` in FIFO order `(id, payload)`.
    pub fn list_offline(&self, workspace: &TeamId) -> Result<Vec<(i64, String)>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT id, payload FROM offline_queue WHERE workspace_id = ?1 ORDER BY id ASC",
        )?;
        let rows = stmt.query_map(params![workspace.as_str()], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Remove one persisted offline mutation owned by `workspace` (after flush or user discard).
    pub fn delete_offline(&mut self, workspace: &TeamId, id: i64) -> Result<()> {
        self.ensure_writable()?;
        let mut stmt = self
            .conn
            .prepare_cached("DELETE FROM offline_queue WHERE workspace_id = ?1 AND id = ?2")?;
        stmt.execute(params![workspace.as_str(), id])?;
        Ok(())
    }

    /// Return the highest persisted `offline_queue` row id for `workspace` (`0` when empty).
    pub fn max_offline_id(&self, workspace: &TeamId) -> Result<i64> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT COALESCE(MAX(id), 0) FROM offline_queue WHERE workspace_id = ?1",
        )?;
        let max_id: i64 = stmt.query_row(params![workspace.as_str()], |r| r.get(0))?;
        Ok(max_id)
    }

    /// Return whether a persisted `offline_queue` row with `id` still exists for `workspace`.
    pub fn offline_exists(&self, workspace: &TeamId, id: i64) -> Result<bool> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT 1 FROM offline_queue WHERE workspace_id = ?1 AND id = ?2 LIMIT 1",
        )?;
        let exists = stmt
            .query_row(params![workspace.as_str(), id], |_| Ok(()))
            .optional()?
            .is_some();
        Ok(exists)
    }

    /// Remove persisted offline `MarkRead` / `MarkUnread` mutations targeting `channel` in
    /// `workspace` (e.g. once a newer online read-cursor update supersedes them). When `max_id`
    /// is `Some(cap)`, only rows with `id <= cap` are deleted so newer offline markers queued
    /// while an online request was in flight remain intact. Returns how many rows were deleted.
    pub fn delete_offline_read_markers_for_channel(
        &mut self,
        workspace: &TeamId,
        channel: &ChannelId,
        max_id: Option<i64>,
    ) -> Result<usize> {
        self.ensure_writable()?;
        let mut stmt = self.conn.prepare_cached(
            "DELETE FROM offline_queue
             WHERE workspace_id = ?1
               AND (?3 IS NULL OR id <= ?3)
               AND CASE WHEN json_valid(payload) = 1
                        THEN (json_extract(payload, '$.MarkRead.channel') = ?2
                           OR json_extract(payload, '$.MarkUnread.channel') = ?2)
                        ELSE 0 END = 1",
        )?;
        let deleted = stmt.execute(params![workspace.as_str(), channel.as_str(), max_id])?;
        Ok(deleted)
    }

    /// Remove persisted offline `MarkRead` / `MarkUnread` mutations for `workspace` (e.g. after
    /// `users.markAllRead` succeeds). When `max_id` is `Some(cap)`, only rows with `id <= cap`
    /// are deleted so newer offline markers remain intact. Returns how many rows were deleted.
    pub fn delete_offline_read_markers_for_workspace(
        &mut self,
        workspace: &TeamId,
        max_id: Option<i64>,
    ) -> Result<usize> {
        self.ensure_writable()?;
        let mut stmt = self.conn.prepare_cached(
            "DELETE FROM offline_queue
             WHERE workspace_id = ?1
               AND (?2 IS NULL OR id <= ?2)
               AND CASE WHEN json_valid(payload) = 1
                        THEN (json_extract(payload, '$.MarkRead.channel') IS NOT NULL
                           OR json_extract(payload, '$.MarkUnread.channel') IS NOT NULL)
                        ELSE 0 END = 1",
        )?;
        let deleted = stmt.execute(params![workspace.as_str(), max_id])?;
        Ok(deleted)
    }

    /// Atomically replace any older persisted offline `MarkRead` / `MarkUnread` rows for
    /// `channel` with `payload`, returning the newly inserted row id.
    pub fn replace_offline_read_marker_for_channel(
        &mut self,
        workspace: &TeamId,
        channel: &ChannelId,
        payload: &str,
    ) -> Result<i64> {
        self.ensure_writable()?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        {
            let mut del = tx.prepare_cached(
                "DELETE FROM offline_queue
                 WHERE workspace_id = ?1
                   AND CASE WHEN json_valid(payload) = 1
                            THEN (json_extract(payload, '$.MarkRead.channel') = ?2
                               OR json_extract(payload, '$.MarkUnread.channel') = ?2)
                            ELSE 0 END = 1",
            )?;
            del.execute(params![workspace.as_str(), channel.as_str()])?;
        }
        {
            let mut ins = tx.prepare_cached(
                "INSERT INTO offline_queue (workspace_id, payload, created_at)
                 VALUES (?1, ?2, ?3)",
            )?;
            ins.execute(params![workspace.as_str(), payload, now_epoch_secs()])?;
        }
        let id = tx.last_insert_rowid();
        tx.commit()?;
        Ok(id)
    }

    /// Remove persisted offline message mutations targeting `(channel, ts)` in `workspace` whose
    /// JSON variant name is in `variants` (e.g. `"EditMessage"`, `"SetPinned"`, `"DeleteMessage"`).
    /// When `max_id` is `Some(cap)`, only rows with `id <= cap` are deleted so newer mutations
    /// queued while an online request was in flight remain intact. Returns how many rows were
    /// deleted.
    pub fn prune_offline_message_mutations(
        &mut self,
        workspace: &TeamId,
        channel: &ChannelId,
        ts: &Ts,
        variants: &[&str],
        max_id: Option<i64>,
    ) -> Result<usize> {
        self.ensure_writable()?;
        if variants.is_empty() {
            return Ok(0);
        }
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let deleted =
            delete_offline_message_mutations_in_tx(&tx, workspace, channel, ts, variants, max_id)?;
        tx.commit()?;
        Ok(deleted)
    }

    /// Atomically prune any older persisted offline message mutations targeting `(channel, ts)`
    /// whose JSON variant name is in `variants` and insert `payload`, returning the newly inserted
    /// row id.
    pub fn replace_offline_message_mutation(
        &mut self,
        workspace: &TeamId,
        channel: &ChannelId,
        ts: &Ts,
        variants: &[&str],
        payload: &str,
    ) -> Result<i64> {
        self.ensure_writable()?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if !variants.is_empty() {
            delete_offline_message_mutations_in_tx(&tx, workspace, channel, ts, variants, None)?;
        }
        {
            let mut ins = tx.prepare_cached(
                "INSERT INTO offline_queue (workspace_id, payload, created_at)
                 VALUES (?1, ?2, ?3)",
            )?;
            ins.execute(params![workspace.as_str(), payload, now_epoch_secs()])?;
        }
        let id = tx.last_insert_rowid();
        tx.commit()?;
        Ok(id)
    }

    /// Remove all persisted offline mutations for `workspace`.
    #[cfg(test)]
    pub fn clear_offline(&mut self, workspace: &TeamId) -> Result<()> {
        self.ensure_writable()?;
        let mut stmt = self
            .conn
            .prepare_cached("DELETE FROM offline_queue WHERE workspace_id = ?1")?;
        stmt.execute(params![workspace.as_str()])?;
        Ok(())
    }
}

fn delete_offline_message_mutations_in_tx(
    tx: &Transaction<'_>,
    workspace: &TeamId,
    channel: &ChannelId,
    ts: &Ts,
    variants: &[&str],
    max_id: Option<i64>,
) -> Result<usize> {
    let mut stmt = tx.prepare_cached(
        "DELETE FROM offline_queue
         WHERE workspace_id = ?1
           AND (?4 IS NULL OR id <= ?4)
           AND CASE WHEN json_valid(payload) = 1
                    THEN (json_extract(payload, ?5) = ?2
                      AND json_extract(payload, ?6) = ?3)
                    ELSE 0 END = 1",
    )?;
    let mut total = 0usize;
    for variant in variants {
        if variant.is_empty()
            || !variant
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_')
        {
            continue;
        }
        let ch_path = format!("$.{variant}.channel");
        let ts_path = format!("$.{variant}.ts");
        total += stmt.execute(params![
            workspace.as_str(),
            channel.as_str(),
            ts.as_str(),
            max_id,
            ch_path,
            ts_path,
        ])?;
    }
    Ok(total)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delete_and_replace_offline_read_markers_are_channel_and_workspace_scoped() {
        let mut store = Store::open_in_memory().expect("open store");
        let ws1 = TeamId::from("T1");
        let ws2 = TeamId::from("T2");
        let c1 = ChannelId::from("C1");
        let c2 = ChannelId::from("C2");

        let mr_c1 = r#"{"MarkRead":{"channel":"C1","ts":"100.0"}}"#;
        let mu_c1 = r#"{"MarkUnread":{"channel":"C1","ts":"50.0"}}"#;
        let mu_c2 = r#"{"MarkUnread":{"channel":"C2","ts":"60.0"}}"#;
        let corrupt = "not-valid-json{{{";

        store.enqueue_offline(&ws1, mr_c1).expect("enqueue mr_c1");
        store.enqueue_offline(&ws1, mu_c1).expect("enqueue mu_c1");
        store.enqueue_offline(&ws1, mu_c2).expect("enqueue mu_c2");
        store
            .enqueue_offline(&ws1, corrupt)
            .expect("enqueue corrupt");
        store
            .enqueue_offline(&ws2, mu_c1)
            .expect("enqueue ws2 mu_c1");

        let deleted = store
            .delete_offline_read_markers_for_channel(&ws1, &c1, None)
            .expect("delete ws1 c1");
        assert_eq!(deleted, 2);
        let ws1_rows: Vec<String> = store
            .list_offline(&ws1)
            .expect("list ws1")
            .into_iter()
            .map(|(_, p)| p)
            .collect();
        assert_eq!(ws1_rows, vec![mu_c2.to_owned(), corrupt.to_owned()]);
        assert_eq!(
            store.list_offline(&ws2).expect("list ws2").len(),
            1,
            "other workspace rows must be untouched"
        );

        let mr_c2 = r#"{"MarkRead":{"channel":"C2","ts":"200.0"}}"#;
        let new_id = store
            .replace_offline_read_marker_for_channel(&ws1, &c2, mr_c2)
            .expect("replace c2");
        let ws1_after_replace = store.list_offline(&ws1).expect("list ws1 after replace");
        assert_eq!(ws1_after_replace.len(), 2);
        assert!(
            ws1_after_replace
                .iter()
                .any(|(id, p)| *id == new_id && p == mr_c2)
        );
        assert!(ws1_after_replace.iter().any(|(_, p)| p == corrupt));

        let cleared_ws = store
            .delete_offline_read_markers_for_workspace(&ws1, None)
            .expect("delete ws1 read markers");
        assert_eq!(cleared_ws, 1);
        let remaining: Vec<String> = store
            .list_offline(&ws1)
            .expect("list ws1 remaining")
            .into_iter()
            .map(|(_, p)| p)
            .collect();
        assert_eq!(remaining, vec![corrupt.to_owned()]);
        assert_eq!(store.list_offline(&ws2).expect("list ws2").len(), 1);
    }

    #[test]
    fn delete_offline_read_markers_respects_max_id_and_leaves_newer_rows_intact() {
        let mut store = Store::open_in_memory().expect("open store");
        let ws = TeamId::from("T1");
        let c1 = ChannelId::from("C1");

        assert_eq!(store.max_offline_id(&ws).expect("empty max id"), 0);

        let old_c1 = store
            .enqueue_offline(&ws, r#"{"MarkUnread":{"channel":"C1","ts":"50.0"}}"#)
            .expect("enqueue old c1");
        let old_c2 = store
            .enqueue_offline(&ws, r#"{"MarkRead":{"channel":"C2","ts":"60.0"}}"#)
            .expect("enqueue old c2");
        let cap = store.max_offline_id(&ws).expect("capture cap");
        assert_eq!(cap, old_c2);

        let new_c1 = store
            .enqueue_offline(&ws, r#"{"MarkUnread":{"channel":"C1","ts":"70.0"}}"#)
            .expect("enqueue new c1");
        let new_c2 = store
            .enqueue_offline(&ws, r#"{"MarkUnread":{"channel":"C2","ts":"80.0"}}"#)
            .expect("enqueue new c2");
        assert!(new_c1 > cap && new_c2 > cap);

        assert_eq!(
            store
                .delete_offline_read_markers_for_channel(&ws, &c1, Some(0))
                .expect("zero cap channel delete"),
            0
        );
        assert_eq!(
            store
                .delete_offline_read_markers_for_workspace(&ws, Some(0))
                .expect("zero cap workspace delete"),
            0
        );

        let deleted_c1 = store
            .delete_offline_read_markers_for_channel(&ws, &c1, Some(cap))
            .expect("delete old c1");
        assert_eq!(deleted_c1, 1);
        assert!(!store.offline_exists(&ws, old_c1).expect("old c1 gone"));
        assert!(store.offline_exists(&ws, new_c1).expect("new c1 kept"));
        assert!(store.offline_exists(&ws, old_c2).expect("old c2 kept"));

        let deleted_ws = store
            .delete_offline_read_markers_for_workspace(&ws, Some(cap))
            .expect("delete old ws");
        assert_eq!(deleted_ws, 1);
        assert!(!store.offline_exists(&ws, old_c2).expect("old c2 gone"));
        assert!(store.offline_exists(&ws, new_c1).expect("new c1 kept"));
        assert!(store.offline_exists(&ws, new_c2).expect("new c2 kept"));
        assert_eq!(
            store
                .list_offline(&ws)
                .expect("list remaining")
                .into_iter()
                .map(|(id, _)| id)
                .collect::<Vec<_>>(),
            vec![new_c1, new_c2]
        );
    }

    #[test]
    fn corrupt_non_json_rows_never_error_in_read_marker_queries() {
        let mut store = Store::open_in_memory().expect("open store");
        let ws = TeamId::from("T1");
        let c1 = ChannelId::from("C1");
        let c2 = ChannelId::from("C2");

        let bad1 = "{truncated-json";
        let bad2 = "plain-text-not-json";
        let bad3 = "";
        let bad4 = "[1, 2,";

        store.enqueue_offline(&ws, bad1).expect("enqueue bad1");
        store.enqueue_offline(&ws, bad2).expect("enqueue bad2");
        store
            .enqueue_offline(&ws, r#"{"MarkUnread":{"channel":"C1","ts":"50.0"}}"#)
            .expect("enqueue c1");
        store.enqueue_offline(&ws, bad3).expect("enqueue bad3");
        store
            .enqueue_offline(&ws, r#"{"MarkRead":{"channel":"C2","ts":"60.0"}}"#)
            .expect("enqueue c2");
        store.enqueue_offline(&ws, bad4).expect("enqueue bad4");

        let deleted_ch = store
            .delete_offline_read_markers_for_channel(&ws, &c1, None)
            .expect("channel delete must tolerate corrupt non-JSON rows");
        assert_eq!(deleted_ch, 1);

        let replaced_id = store
            .replace_offline_read_marker_for_channel(
                &ws,
                &c2,
                r#"{"MarkUnread":{"channel":"C2","ts":"40.0"}}"#,
            )
            .expect("replace must tolerate corrupt non-JSON rows");
        assert!(
            store
                .offline_exists(&ws, replaced_id)
                .expect("replaced row exists")
        );

        let deleted_ws = store
            .delete_offline_read_markers_for_workspace(&ws, None)
            .expect("workspace delete must tolerate corrupt non-JSON rows");
        assert_eq!(deleted_ws, 1);

        let remaining: Vec<String> = store
            .list_offline(&ws)
            .expect("list remaining")
            .into_iter()
            .map(|(_, p)| p)
            .collect();
        assert_eq!(
            remaining,
            vec![
                bad1.to_owned(),
                bad2.to_owned(),
                bad3.to_owned(),
                bad4.to_owned()
            ]
        );
    }

    #[test]
    fn prune_and_replace_offline_message_mutations_scope_by_workspace_channel_ts_variant_and_max_id()
     {
        let mut store = Store::open_in_memory().expect("open store");
        let ws1 = TeamId::from("T1");
        let ws2 = TeamId::from("T2");
        let c1 = ChannelId::from("C1");
        let t1 = Ts::from("100.000100");

        let edit_t1_v1 = r#"{"EditMessage":{"channel":"C1","ts":"100.000100","content":{"text":"v1","blocks":[],"attachments":[]}}}"#;
        let pin_t1 = r#"{"SetPinned":{"channel":"C1","ts":"100.000100","pinned":true}}"#;
        let edit_t2 = r#"{"EditMessage":{"channel":"C1","ts":"200.000100","content":{"text":"other ts","blocks":[],"attachments":[]}}}"#;
        let edit_c2 = r#"{"EditMessage":{"channel":"C2","ts":"100.000100","content":{"text":"other ch","blocks":[],"attachments":[]}}}"#;
        let corrupt = "{not-valid-json";

        let id_edit_v1 = store
            .enqueue_offline(&ws1, edit_t1_v1)
            .expect("enqueue edit v1");
        let id_pin_t1 = store.enqueue_offline(&ws1, pin_t1).expect("enqueue pin t1");
        let id_edit_t2 = store
            .enqueue_offline(&ws1, edit_t2)
            .expect("enqueue edit t2");
        let id_edit_c2 = store
            .enqueue_offline(&ws1, edit_c2)
            .expect("enqueue edit c2");
        let id_corrupt = store
            .enqueue_offline(&ws1, corrupt)
            .expect("enqueue corrupt");
        store
            .enqueue_offline(&ws2, edit_t1_v1)
            .expect("enqueue ws2 edit");

        // Replacing EditMessage for (C1, T1) prunes v1 but keeps SetPinned(C1, T1), other ts, other
        // channel, corrupt row, and other workspace.
        let edit_t1_v2 = r#"{"EditMessage":{"channel":"C1","ts":"100.000100","content":{"text":"v2","blocks":[],"attachments":[]}}}"#;
        let id_edit_v2 = store
            .replace_offline_message_mutation(&ws1, &c1, &t1, &["EditMessage"], edit_t1_v2)
            .expect("replace edit v2");
        assert!(!store.offline_exists(&ws1, id_edit_v1).expect("v1 pruned"));
        assert!(store.offline_exists(&ws1, id_edit_v2).expect("v2 kept"));
        assert!(store.offline_exists(&ws1, id_pin_t1).expect("pin kept"));
        assert!(store.offline_exists(&ws1, id_edit_t2).expect("t2 kept"));
        assert!(store.offline_exists(&ws1, id_edit_c2).expect("c2 kept"));
        assert!(
            store
                .offline_exists(&ws1, id_corrupt)
                .expect("corrupt kept")
        );
        assert_eq!(store.list_offline(&ws2).expect("ws2 untouched").len(), 1);

        // Capture cap before queuing a newer edit v3: pruning with max_id = Some(cap) removes v2
        // and pin_t1 while keeping v3 intact.
        let cap = store.max_offline_id(&ws1).expect("capture cap");
        let edit_t1_v3 = r#"{"EditMessage":{"channel":"C1","ts":"100.000100","content":{"text":"v3","blocks":[],"attachments":[]}}}"#;
        let id_edit_v3 = store
            .enqueue_offline(&ws1, edit_t1_v3)
            .expect("enqueue edit v3");
        assert!(id_edit_v3 > cap);

        let pruned = store
            .prune_offline_message_mutations(
                &ws1,
                &c1,
                &t1,
                &["EditMessage", "SetPinned", "DeleteMessage"],
                Some(cap),
            )
            .expect("prune with cap");
        assert_eq!(pruned, 2);
        assert!(!store.offline_exists(&ws1, id_edit_v2).expect("v2 pruned"));
        assert!(
            !store
                .offline_exists(&ws1, id_pin_t1)
                .expect("pin_t1 pruned")
        );
        assert!(
            store
                .offline_exists(&ws1, id_edit_v3)
                .expect("newer v3 survives cap")
        );
        assert!(store.offline_exists(&ws1, id_edit_t2).expect("t2 kept"));
        assert!(store.offline_exists(&ws1, id_edit_c2).expect("c2 kept"));
        assert!(
            store
                .offline_exists(&ws1, id_corrupt)
                .expect("corrupt kept")
        );

        // Uncapped DeleteMessage replacement removes v3 and inserts DeleteMessage.
        let del_t1 = r#"{"DeleteMessage":{"channel":"C1","ts":"100.000100"}}"#;
        let id_del = store
            .replace_offline_message_mutation(
                &ws1,
                &c1,
                &t1,
                &["EditMessage", "SetPinned", "DeleteMessage"],
                del_t1,
            )
            .expect("replace with delete");
        assert!(!store.offline_exists(&ws1, id_edit_v3).expect("v3 pruned"));
        assert!(store.offline_exists(&ws1, id_del).expect("delete exists"));
        assert_eq!(
            store.list_offline(&ws2).expect("ws2 still untouched").len(),
            1
        );
    }
}
