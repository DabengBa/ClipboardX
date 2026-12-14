//! Multi-format representation persistence (`item_formats`), atomic synchronization oplog
//! (`sync_oplog`), lossless derived-text overrides, item tagging, and `ClipboardWriteBatch`
//! assembly for [`HistoryStore`].

use std::collections::HashMap;

use cbx_model::{
    CANONICAL_MIME_IMAGE_PNG, CANONICAL_MIME_TEXT_HTML, CANONICAL_MIME_TEXT_PLAIN,
    CANONICAL_MIME_TEXT_RTF, CANONICAL_MIME_URI_LIST, CapturedNativeFormat, ClipFormatDescriptor,
    ClipItemId, ClipKind, ClipboardPayload, ClipboardWriteBatch, FormatTier, GroupId, OsKind,
    StorageError, SyncOpKind, extract_visible_text_from_html,
};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde_json::json;

use crate::history_eviction_pool::{normalize_tag_input, resolve_or_insert_tag_tx};
use crate::history_repo::{HistoryStore, NewClipRecord};

/// Input representation row persisted inside `item_formats` (`1:N` per logical clip item).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewFormatRecord {
    pub tier: FormatTier,
    pub os_kind: Option<OsKind>,
    pub format_name: String,
    pub inline_data: Option<Vec<u8>>,
    pub blob_hash: Option<String>,
    pub byte_size: u64,
}

/// Incremental synchronization oplog record persisted atomically alongside `clip_items` mutations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncOplogRecord {
    pub seq: i64,
    pub sync_uuid: String,
    pub op_kind: String,
    pub hlc_clock: String,
    pub created_at: i64,
}

struct WriteBatchItemRow {
    kind_raw: String,
    derived_text: Option<String>,
    payload_inline: Option<String>,
    blob_ref: Option<String>,
    meta_json: String,
    search_text: String,
}

impl NewFormatRecord {
    /// Constructs an inline canonical MIME representation.
    pub fn canonical_inline(format_name: impl Into<String>, bytes: Vec<u8>) -> Self {
        let byte_size = bytes.len() as u64;
        Self {
            tier: FormatTier::Canonical,
            os_kind: None,
            format_name: format_name.into(),
            inline_data: Some(bytes),
            blob_hash: None,
            byte_size,
        }
    }

    /// Constructs a CAS-blob-backed canonical MIME representation.
    pub fn canonical_blob(
        format_name: impl Into<String>,
        blob_hash: String,
        byte_size: u64,
    ) -> Self {
        Self {
            tier: FormatTier::Canonical,
            os_kind: None,
            format_name: format_name.into(),
            inline_data: None,
            blob_hash: Some(blob_hash),
            byte_size,
        }
    }

    /// Constructs an inline OS-specific raw clipboard representation.
    pub fn native_inline(os_kind: OsKind, format_name: impl Into<String>, bytes: Vec<u8>) -> Self {
        let byte_size = bytes.len() as u64;
        Self {
            tier: FormatTier::NativeRaw,
            os_kind: Some(os_kind),
            format_name: format_name.into(),
            inline_data: Some(bytes),
            blob_hash: None,
            byte_size,
        }
    }

    /// Constructs a CAS-blob-backed OS-specific raw clipboard representation.
    pub fn native_blob(
        os_kind: OsKind,
        format_name: impl Into<String>,
        blob_hash: String,
        byte_size: u64,
    ) -> Self {
        Self {
            tier: FormatTier::NativeRaw,
            os_kind: Some(os_kind),
            format_name: format_name.into(),
            inline_data: None,
            blob_hash: Some(blob_hash),
            byte_size,
        }
    }
}

#[derive(Debug)]
struct StoredFormatRow {
    tier: FormatTier,
    os_kind: Option<OsKind>,
    format_name: String,
    inline_data: Option<Vec<u8>>,
    blob_hash: Option<String>,
    byte_size: u64,
}

/// Derives default canonical `item_formats` rows from legacy or single-payload `clip_items` columns.
pub(crate) fn derive_canonical_formats_from_columns(
    kind: ClipKind,
    payload_inline: Option<&str>,
    blob_ref: Option<&str>,
    byte_size: u64,
    search_text: &str,
) -> Vec<NewFormatRecord> {
    match kind {
        ClipKind::Text => {
            if let Some(hash) = blob_ref {
                vec![NewFormatRecord::canonical_blob(
                    CANONICAL_MIME_TEXT_PLAIN,
                    hash.to_owned(),
                    byte_size,
                )]
            } else {
                let text = payload_inline.unwrap_or(search_text);
                vec![NewFormatRecord::canonical_inline(
                    CANONICAL_MIME_TEXT_PLAIN,
                    text.as_bytes().to_vec(),
                )]
            }
        }
        ClipKind::RichText => {
            if let Some(raw_json) = payload_inline
                && let Ok(val) = serde_json::from_str::<serde_json::Value>(raw_json)
            {
                let mut rows = Vec::with_capacity(3);
                let plain = val["plain"].as_str().unwrap_or(search_text);
                rows.push(NewFormatRecord::canonical_inline(
                    CANONICAL_MIME_TEXT_PLAIN,
                    plain.as_bytes().to_vec(),
                ));
                if let Some(html) = val["html"].as_str().filter(|s| !s.is_empty()) {
                    rows.push(NewFormatRecord::canonical_inline(
                        CANONICAL_MIME_TEXT_HTML,
                        html.as_bytes().to_vec(),
                    ));
                }
                if let Some(rtf) = val["rtf"].as_str().filter(|s| !s.is_empty()) {
                    rows.push(NewFormatRecord::canonical_inline(
                        CANONICAL_MIME_TEXT_RTF,
                        rtf.as_bytes().to_vec(),
                    ));
                }
                return rows;
            }
            vec![NewFormatRecord::canonical_inline(
                CANONICAL_MIME_TEXT_PLAIN,
                search_text.as_bytes().to_vec(),
            )]
        }
        ClipKind::Image => {
            if let Some(hash) = blob_ref {
                vec![NewFormatRecord::canonical_blob(
                    CANONICAL_MIME_IMAGE_PNG,
                    hash.to_owned(),
                    byte_size,
                )]
            } else {
                Vec::new()
            }
        }
        ClipKind::Files => {
            let uri_list = payload_inline
                .and_then(|raw| serde_json::from_str::<Vec<String>>(raw).ok())
                .map(|paths| paths.join("\n"))
                .unwrap_or_else(|| payload_inline.unwrap_or(search_text).to_owned());
            vec![NewFormatRecord::canonical_inline(
                CANONICAL_MIME_URI_LIST,
                uri_list.into_bytes(),
            )]
        }
    }
}

pub(crate) fn resolve_effective_formats(rec: &NewClipRecord) -> Vec<NewFormatRecord> {
    if !rec.formats.is_empty() {
        return rec.formats.clone();
    }
    derive_canonical_formats_from_columns(
        rec.kind,
        rec.payload_inline.as_deref(),
        rec.blob_ref.as_deref(),
        rec.byte_size,
        &rec.search_text,
    )
}

/// Inserts formats for a newly created `clip_items` row without issuing a redundant `DELETE` probe.
pub(crate) fn insert_new_item_formats_tx(
    tx: &Transaction<'_>,
    item_id: i64,
    formats: &[NewFormatRecord],
) -> Result<(), StorageError> {
    insert_item_formats_tx(tx, item_id, formats, false)
}

pub(crate) fn replace_item_formats_tx(
    tx: &Transaction<'_>,
    item_id: i64,
    formats: &[NewFormatRecord],
) -> Result<(), StorageError> {
    tx.execute(
        "DELETE FROM item_formats WHERE item_id = ?1",
        params![item_id],
    )
    .map_err(|err| StorageError::Database(format!("clear item_formats failed: {err}")))?;
    insert_item_formats_tx(tx, item_id, formats, false)
}

pub(crate) fn merge_missing_item_formats_tx(
    tx: &Transaction<'_>,
    item_id: i64,
    formats: &[NewFormatRecord],
) -> Result<(), StorageError> {
    insert_item_formats_tx(tx, item_id, formats, true)
}

fn insert_item_formats_tx(
    tx: &Transaction<'_>,
    item_id: i64,
    formats: &[NewFormatRecord],
    ignore_existing: bool,
) -> Result<(), StorageError> {
    if formats.is_empty() {
        return Ok(());
    }

    let base_order: i64 = if ignore_existing {
        tx.query_row(
            "SELECT COALESCE(MAX(sort_order) + 1, 0) FROM item_formats WHERE item_id = ?1",
            params![item_id],
            |r| r.get(0),
        )
        .map_err(|err| StorageError::Database(format!("read max format sort_order: {err}")))?
    } else {
        0
    };

    let sql = if ignore_existing {
        "INSERT OR IGNORE INTO item_formats (
            item_id, tier, os_kind, format_name, inline_data, blob_hash, byte_size, sort_order
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)"
    } else {
        "INSERT OR REPLACE INTO item_formats (
            item_id, tier, os_kind, format_name, inline_data, blob_hash, byte_size, sort_order
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)"
    };

    let mut stmt = tx
        .prepare(sql)
        .map_err(|err| StorageError::Database(format!("prepare item_formats insert: {err}")))?;

    for (idx, fmt) in formats.iter().enumerate() {
        stmt.execute(params![
            item_id,
            fmt.tier.as_str(),
            fmt.os_kind.map(OsKind::as_code),
            fmt.format_name,
            fmt.inline_data,
            fmt.blob_hash,
            fmt.byte_size as i64,
            base_order + (idx as i64),
        ])
        .map_err(|err| StorageError::Database(format!("insert item_format failed: {err}")))?;
    }
    Ok(())
}

pub(crate) fn collect_item_format_blob_hashes_tx(
    tx: &Transaction<'_>,
    item_id: i64,
) -> Result<Vec<String>, StorageError> {
    let mut stmt = tx
        .prepare("SELECT blob_hash FROM item_formats WHERE item_id = ?1 AND blob_hash IS NOT NULL")
        .map_err(|err| StorageError::Database(format!("prepare format blob_hash query: {err}")))?;
    let rows = stmt
        .query_map(params![item_id], |r| r.get::<_, String>(0))
        .map_err(|err| StorageError::Database(format!("query format blob_hashes: {err}")))?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row.map_err(|err| StorageError::Database(err.to_string()))?);
    }
    Ok(out)
}

pub(crate) fn load_format_descriptors_conn(
    conn: &Connection,
    item_id: i64,
) -> Result<Vec<ClipFormatDescriptor>, StorageError> {
    let mut stmt = conn
        .prepare(
            "SELECT tier, os_kind, format_name, byte_size
             FROM item_formats
             WHERE item_id = ?1
             ORDER BY sort_order ASC, id ASC",
        )
        .map_err(|err| StorageError::Database(format!("prepare load_format_descriptors: {err}")))?;
    let rows = stmt
        .query_map(params![item_id], |row| {
            let tier_raw: String = row.get(0)?;
            let os_raw: Option<String> = row.get(1)?;
            let format_name: String = row.get(2)?;
            let byte_size: i64 = row.get(3)?;
            Ok(ClipFormatDescriptor {
                tier: FormatTier::parse(&tier_raw),
                os_kind: os_raw.as_deref().and_then(OsKind::parse_code),
                format_name,
                byte_size: byte_size.max(0) as u64,
            })
        })
        .map_err(|err| StorageError::Database(format!("query load_format_descriptors: {err}")))?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row.map_err(|err| StorageError::Database(err.to_string()))?);
    }
    Ok(out)
}

fn load_stored_format_rows_conn(
    conn: &Connection,
    item_id: i64,
) -> Result<Vec<StoredFormatRow>, StorageError> {
    let mut stmt = conn
        .prepare(
            "SELECT tier, os_kind, format_name, inline_data, blob_hash, byte_size
             FROM item_formats
             WHERE item_id = ?1
             ORDER BY sort_order ASC, id ASC",
        )
        .map_err(|err| StorageError::Database(format!("prepare load_stored_format_rows: {err}")))?;
    let rows = stmt
        .query_map(params![item_id], |row| {
            let tier_raw: String = row.get(0)?;
            let os_raw: Option<String> = row.get(1)?;
            let format_name: String = row.get(2)?;
            let inline_data: Option<Vec<u8>> = row.get(3)?;
            let blob_hash: Option<String> = row.get(4)?;
            let byte_size: i64 = row.get(5)?;
            Ok(StoredFormatRow {
                tier: FormatTier::parse(&tier_raw),
                os_kind: os_raw.as_deref().and_then(OsKind::parse_code),
                format_name,
                inline_data,
                blob_hash,
                byte_size: byte_size.max(0) as u64,
            })
        })
        .map_err(|err| StorageError::Database(format!("query load_stored_format_rows: {err}")))?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row.map_err(|err| StorageError::Database(err.to_string()))?);
    }
    Ok(out)
}

pub(crate) fn append_sync_oplog_tx(
    tx: &Transaction<'_>,
    sync_uuid: &str,
    op_kind: SyncOpKind,
    hlc_clock: &str,
    payload_json: &str,
    created_at_ms: i64,
) -> Result<(), StorageError> {
    tx.execute(
        "INSERT INTO sync_oplog (sync_uuid, op_kind, hlc_clock, payload_json, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![
            sync_uuid,
            op_kind.as_str(),
            hlc_clock,
            payload_json,
            created_at_ms,
        ],
    )
    .map_err(|err| StorageError::Database(format!("append sync_oplog failed: {err}")))?;
    Ok(())
}

impl HistoryStore {
    /// Sets or clears (`None`) a lossless derived-text override for `id` without altering its
    /// underlying `1:N` canonical or OS-native formats, recording a `Metadata` oplog entry in the
    /// same transaction.
    pub fn set_derived_text(
        &self,
        id: ClipItemId,
        derived_text: Option<&str>,
        now_ms: i64,
    ) -> Result<(), StorageError> {
        let mut conn = self.lock_conn()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|err| StorageError::Database(format!("set_derived_text tx failed: {err}")))?;

        let sync_uuid: Option<String> = tx
            .query_row(
                "SELECT sync_uuid FROM clip_items WHERE id = ?1 AND lifecycle_state = 'active'",
                params![id.0],
                |r| r.get(0),
            )
            .optional()
            .map_err(|err| StorageError::Database(format!("set_derived_text lookup: {err}")))?;

        let Some(sync_uuid) = sync_uuid else {
            return Err(StorageError::NotFound(id.to_string()));
        };

        let hlc = self.next_hlc_sortable(now_ms);
        tx.execute(
            "UPDATE clip_items SET derived_text = ?1, hlc_clock = ?2 WHERE id = ?3",
            params![derived_text, hlc, id.0],
        )
        .map_err(|err| StorageError::Database(format!("set_derived_text update failed: {err}")))?;

        let payload = json!({
            "field": "derived_text",
            "has_derived_text": derived_text.is_some(),
        })
        .to_string();
        append_sync_oplog_tx(
            &tx,
            &sync_uuid,
            SyncOpKind::Metadata,
            &hlc,
            &payload,
            now_ms,
        )?;

        tx.commit().map_err(|err| {
            StorageError::Database(format!("set_derived_text commit failed: {err}"))
        })?;
        Ok(())
    }

    /// Attaches a normalized tag to `item_id`, creating the tag record if needed and recording
    /// a `Metadata` synchronization oplog entry in the same transaction.
    pub fn add_item_tag(
        &self,
        item_id: ClipItemId,
        tag_name: &str,
        now_ms: i64,
    ) -> Result<(), StorageError> {
        let Some(normalized) = normalize_tag_input(tag_name) else {
            return Err(StorageError::Database(
                "tag name cannot be empty".to_owned(),
            ));
        };

        let mut conn = self.lock_conn()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|err| StorageError::Database(format!("add_item_tag tx failed: {err}")))?;

        let sync_uuid: Option<String> = tx
            .query_row(
                "SELECT sync_uuid FROM clip_items WHERE id = ?1 AND lifecycle_state = 'active'",
                params![item_id.0],
                |r| r.get(0),
            )
            .optional()
            .map_err(|err| StorageError::Database(format!("add_item_tag lookup: {err}")))?;

        let Some(sync_uuid) = sync_uuid else {
            return Err(StorageError::NotFound(item_id.to_string()));
        };

        let (tag_id, canonical_name) = resolve_or_insert_tag_tx(&tx, &normalized, now_ms)?;

        let inserted = tx
            .execute(
                "INSERT OR IGNORE INTO item_tags (item_id, tag_id) VALUES (?1, ?2)",
                params![item_id.0, tag_id],
            )
            .map_err(|err| StorageError::Database(format!("insert item_tag failed: {err}")))?;

        if inserted > 0 {
            let hlc = self.next_hlc_sortable(now_ms);
            tx.execute(
                "UPDATE clip_items SET hlc_clock = ?1 WHERE id = ?2",
                params![hlc, item_id.0],
            )
            .map_err(|err| StorageError::Database(format!("update item hlc failed: {err}")))?;
            let payload = json!({ "field": "tags", "added": canonical_name }).to_string();
            append_sync_oplog_tx(
                &tx,
                &sync_uuid,
                SyncOpKind::Metadata,
                &hlc,
                &payload,
                now_ms,
            )?;
        }

        tx.commit()
            .map_err(|err| StorageError::Database(format!("add_item_tag commit failed: {err}")))?;
        Ok(())
    }

    /// Removes `tag_name` from `item_id` atomically and records a `Metadata` oplog entry when modified.
    pub fn remove_item_tag(
        &self,
        item_id: ClipItemId,
        tag_name: &str,
        now_ms: i64,
    ) -> Result<bool, StorageError> {
        let Some(normalized) = normalize_tag_input(tag_name) else {
            return Ok(false);
        };

        let mut conn = self.lock_conn()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|err| StorageError::Database(format!("remove_item_tag tx failed: {err}")))?;

        let sync_uuid: Option<String> = tx
            .query_row(
                "SELECT sync_uuid FROM clip_items WHERE id = ?1 AND lifecycle_state = 'active'",
                params![item_id.0],
                |r| r.get(0),
            )
            .optional()
            .map_err(|err| StorageError::Database(format!("remove_item_tag lookup: {err}")))?;

        let Some(sync_uuid) = sync_uuid else {
            return Err(StorageError::NotFound(item_id.to_string()));
        };

        let normalized_lower = normalized.to_lowercase();
        let matching_tag_ids: Vec<(i64, String)> = {
            let mut stmt = tx
                .prepare(
                    "SELECT t.id, t.name
                     FROM item_tags it
                     JOIN tags t ON t.id = it.tag_id
                     WHERE it.item_id = ?1",
                )
                .map_err(|err| {
                    StorageError::Database(format!("remove_item_tag scan prepare: {err}"))
                })?;
            let rows = stmt
                .query_map(params![item_id.0], |r| {
                    Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
                })
                .map_err(|err| {
                    StorageError::Database(format!("remove_item_tag scan query: {err}"))
                })?;
            let mut matches = Vec::new();
            for row in rows {
                let (tid, tname) = row.map_err(|err| StorageError::Database(err.to_string()))?;
                if tname == normalized || tname.to_lowercase() == normalized_lower {
                    matches.push((tid, tname));
                }
            }
            matches
        };

        let mut removed = 0usize;
        for (tid, _) in &matching_tag_ids {
            removed += tx
                .execute(
                    "DELETE FROM item_tags WHERE item_id = ?1 AND tag_id = ?2",
                    params![item_id.0, tid],
                )
                .map_err(|err| StorageError::Database(format!("delete item_tag failed: {err}")))?;
        }

        if removed > 0 {
            let removed_label = matching_tag_ids
                .first()
                .map(|(_, n)| n.as_str())
                .unwrap_or(normalized.as_str());
            let hlc = self.next_hlc_sortable(now_ms);
            tx.execute(
                "UPDATE clip_items SET hlc_clock = ?1 WHERE id = ?2",
                params![hlc, item_id.0],
            )
            .map_err(|err| StorageError::Database(format!("update item hlc failed: {err}")))?;
            let payload = json!({ "field": "tags", "removed": removed_label }).to_string();
            append_sync_oplog_tx(
                &tx,
                &sync_uuid,
                SyncOpKind::Metadata,
                &hlc,
                &payload,
                now_ms,
            )?;
        }

        tx.commit().map_err(|err| {
            StorageError::Database(format!("remove_item_tag commit failed: {err}"))
        })?;
        Ok(removed > 0)
    }

    /// Lists tags assigned to an active item sorted alphabetically.
    pub fn list_item_tags(&self, item_id: ClipItemId) -> Result<Vec<String>, StorageError> {
        let conn = self.lock_conn()?;
        let mut stmt = conn
            .prepare(
                "SELECT t.name
                 FROM item_tags it
                 JOIN tags t ON t.id = it.tag_id
                 JOIN clip_items c ON c.id = it.item_id
                 WHERE it.item_id = ?1 AND c.lifecycle_state = 'active'
                 ORDER BY t.name ASC",
            )
            .map_err(|err| StorageError::Database(format!("prepare list_item_tags: {err}")))?;
        let rows = stmt
            .query_map(params![item_id.0], |r| r.get::<_, String>(0))
            .map_err(|err| StorageError::Database(format!("query list_item_tags: {err}")))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(|err| StorageError::Database(err.to_string()))?);
        }
        Ok(out)
    }

    /// Returns active item counts grouped by custom `GroupId`.
    pub fn group_counts(&self) -> Result<HashMap<GroupId, u64>, StorageError> {
        let conn = self.lock_conn()?;
        let mut stmt = conn
            .prepare(
                "SELECT group_id, count(*)
                 FROM clip_items
                 WHERE lifecycle_state = 'active' AND group_id IS NOT NULL
                 GROUP BY group_id",
            )
            .map_err(|err| StorageError::Database(format!("prepare group_counts: {err}")))?;
        let rows = stmt
            .query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))
            .map_err(|err| StorageError::Database(format!("query group_counts: {err}")))?;
        let mut counts = HashMap::new();
        for row in rows {
            let (gid, cnt) = row.map_err(|err| StorageError::Database(err.to_string()))?;
            counts.insert(GroupId(gid), cnt.max(0) as u64);
        }
        Ok(counts)
    }

    /// Reads incremental synchronization oplog entries with `seq > after_seq` ordered by `seq ASC`.
    pub fn list_sync_oplog_since(
        &self,
        after_seq: i64,
        limit: usize,
    ) -> Result<Vec<SyncOplogRecord>, StorageError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let conn = self.lock_conn()?;
        let mut stmt = conn
            .prepare(
                "SELECT seq, sync_uuid, op_kind, hlc_clock, created_at
                 FROM sync_oplog
                 WHERE seq > ?1
                 ORDER BY seq ASC
                 LIMIT ?2",
            )
            .map_err(|err| {
                StorageError::Database(format!("prepare list_sync_oplog_since: {err}"))
            })?;
        let rows = stmt
            .query_map(params![after_seq, limit as i64], |row| {
                Ok(SyncOplogRecord {
                    seq: row.get(0)?,
                    sync_uuid: row.get(1)?,
                    op_kind: row.get(2)?,
                    hlc_clock: row.get(3)?,
                    created_at: row.get(4)?,
                })
            })
            .map_err(|err| StorageError::Database(format!("query list_sync_oplog_since: {err}")))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(|err| StorageError::Database(err.to_string()))?);
        }
        Ok(out)
    }

    /// Reconstructs an atomic [`ClipboardWriteBatch`] for clipboard write-back:
    /// - When `force_plain` is `true` or the item has `derived_text: Some(dt)`, returns
    ///   `ClipboardWriteBatch::primary_only(ClipboardPayload::Text { plain })`.
    /// - Otherwise reconstructs the full canonical `primary` payload and attaches all stored
    ///   `FormatTier::NativeRaw` streams matching `target_os`.
    pub fn load_write_batch(
        &self,
        id: ClipItemId,
        force_plain: bool,
        target_os: Option<OsKind>,
    ) -> Result<ClipboardWriteBatch, StorageError> {
        let (row, formats) = {
            let conn = self.lock_conn()?;
            let row: Option<WriteBatchItemRow> = conn
                .query_row(
                    "SELECT kind, derived_text, payload_inline, blob_ref, meta_json, search_text
                     FROM clip_items
                     WHERE id = ?1 AND lifecycle_state = 'active'",
                    params![id.0],
                    |r| {
                        Ok(WriteBatchItemRow {
                            kind_raw: r.get(0)?,
                            derived_text: r.get(1)?,
                            payload_inline: r.get(2)?,
                            blob_ref: r.get(3)?,
                            meta_json: r.get(4)?,
                            search_text: r.get(5)?,
                        })
                    },
                )
                .optional()
                .map_err(|err| StorageError::Database(format!("load_write_batch lookup: {err}")))?;

            let Some(row) = row else {
                return Err(StorageError::NotFound(id.to_string()));
            };
            let formats = load_stored_format_rows_conn(&conn, id.0)?;
            (row, formats)
        };
        let WriteBatchItemRow {
            kind_raw,
            derived_text,
            payload_inline,
            blob_ref,
            meta_json,
            search_text,
        } = row;
        let kind = ClipKind::parse(&kind_raw).unwrap_or(ClipKind::Text);

        if let Some(dt) = derived_text {
            return Ok(ClipboardWriteBatch::primary_only(ClipboardPayload::Text {
                plain: dt,
            }));
        }

        if force_plain {
            let plain = self.resolve_plain_text_from_stored(
                kind,
                payload_inline.as_deref(),
                blob_ref.as_deref(),
                &search_text,
                &formats,
            )?;
            return Ok(ClipboardWriteBatch::primary_only(ClipboardPayload::Text {
                plain,
            }));
        }

        let primary = self.reconstruct_primary_payload(
            kind,
            payload_inline,
            blob_ref,
            &meta_json,
            search_text,
            &formats,
        )?;

        let mut native_formats = Vec::new();
        if let Some(want_os) = target_os {
            for fmt in &formats {
                if fmt.tier == FormatTier::NativeRaw && fmt.os_kind == Some(want_os) {
                    let bytes = self.read_stored_format_bytes(fmt)?;
                    native_formats.push(CapturedNativeFormat {
                        os_kind: want_os,
                        format_name: fmt.format_name.clone(),
                        bytes,
                    });
                }
            }
        }

        Ok(ClipboardWriteBatch::with_native_formats(
            primary,
            native_formats,
        ))
    }

    fn read_stored_format_bytes(&self, row: &StoredFormatRow) -> Result<Vec<u8>, StorageError> {
        if let Some(ref inline) = row.inline_data {
            return Ok(inline.clone());
        }
        if let Some(ref hash) = row.blob_hash {
            return self.blobs().get_bytes(hash);
        }
        let _ = row.byte_size;
        Ok(Vec::new())
    }

    fn find_canonical_format_string(
        &self,
        formats: &[StoredFormatRow],
        mime: &str,
    ) -> Result<Option<String>, StorageError> {
        let Some(row) = formats
            .iter()
            .find(|f| f.tier == FormatTier::Canonical && f.format_name == mime)
        else {
            return Ok(None);
        };
        if row.inline_data.is_none() && row.blob_hash.is_none() {
            return Ok(None);
        }
        let bytes = self.read_stored_format_bytes(row)?;
        Ok(Some(String::from_utf8_lossy(&bytes).into_owned()))
    }

    fn resolve_plain_text_from_stored(
        &self,
        kind: ClipKind,
        payload_inline: Option<&str>,
        blob_ref: Option<&str>,
        search_text: &str,
        formats: &[StoredFormatRow],
    ) -> Result<String, StorageError> {
        match kind {
            ClipKind::Text => {
                if let Some(inline) = payload_inline {
                    return Ok(inline.to_owned());
                }
                if let Some(hash) = blob_ref {
                    let bytes = self.blobs().get_bytes(hash)?;
                    return Ok(String::from_utf8_lossy(&bytes).into_owned());
                }
                if let Some(plain) =
                    self.find_canonical_format_string(formats, CANONICAL_MIME_TEXT_PLAIN)?
                {
                    return Ok(plain);
                }
                Ok(search_text.to_owned())
            }
            ClipKind::RichText => {
                let raw_json_opt = if let Some(inline) = payload_inline {
                    Some(inline.to_owned())
                } else if let Some(hash) = blob_ref {
                    let bytes = self.blobs().get_bytes(hash)?;
                    Some(String::from_utf8_lossy(&bytes).into_owned())
                } else {
                    None
                };

                if let Some(raw_json) = raw_json_opt
                    && let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw_json)
                {
                    let stored_plain = val["plain"].as_str().unwrap_or("");
                    if !stored_plain.trim().is_empty() {
                        return Ok(stored_plain.to_owned());
                    }
                    if let Some(extracted) = val["html"]
                        .as_str()
                        .and_then(extract_visible_text_from_html)
                    {
                        return Ok(extracted);
                    }
                }

                if let Some(plain) =
                    self.find_canonical_format_string(formats, CANONICAL_MIME_TEXT_PLAIN)?
                    && !plain.trim().is_empty()
                {
                    return Ok(plain);
                }
                if let Some(html) =
                    self.find_canonical_format_string(formats, CANONICAL_MIME_TEXT_HTML)?
                    && let Some(extracted) = extract_visible_text_from_html(&html)
                {
                    return Ok(extracted);
                }
                Ok(search_text.to_owned())
            }
            ClipKind::Files => {
                if let Some(raw) = payload_inline
                    && let Ok(paths) = serde_json::from_str::<Vec<String>>(raw)
                {
                    return Ok(paths.join("\n"));
                }
                if let Some(uri_list) =
                    self.find_canonical_format_string(formats, CANONICAL_MIME_URI_LIST)?
                {
                    return Ok(uri_list);
                }
                Ok(search_text.to_owned())
            }
            ClipKind::Image => Ok(search_text.to_owned()),
        }
    }

    fn reconstruct_primary_payload(
        &self,
        kind: ClipKind,
        payload_inline: Option<String>,
        blob_ref: Option<String>,
        meta_json: &str,
        search_text: String,
        formats: &[StoredFormatRow],
    ) -> Result<ClipboardPayload, StorageError> {
        match kind {
            ClipKind::Text => {
                let plain = self.resolve_plain_text_from_stored(
                    ClipKind::Text,
                    payload_inline.as_deref(),
                    blob_ref.as_deref(),
                    &search_text,
                    formats,
                )?;
                Ok(ClipboardPayload::Text { plain })
            }
            ClipKind::RichText => {
                let fmt_plain =
                    self.find_canonical_format_string(formats, CANONICAL_MIME_TEXT_PLAIN)?;
                let fmt_html =
                    self.find_canonical_format_string(formats, CANONICAL_MIME_TEXT_HTML)?;
                let fmt_rtf =
                    self.find_canonical_format_string(formats, CANONICAL_MIME_TEXT_RTF)?;

                let raw_json_opt = match (payload_inline, blob_ref) {
                    (Some(inline), _) => Some(inline),
                    (None, Some(hash)) => {
                        let bytes = self.blobs().get_bytes(&hash)?;
                        Some(String::from_utf8_lossy(&bytes).into_owned())
                    }
                    (None, None) => None,
                };

                if let Some(raw_json) = raw_json_opt
                    && let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw_json)
                {
                    let html = val["html"].as_str().map(str::to_owned).or(fmt_html);
                    let rtf = val["rtf"].as_str().map(str::to_owned).or(fmt_rtf);
                    let stored_plain = val["plain"]
                        .as_str()
                        .map(str::to_owned)
                        .or(fmt_plain)
                        .unwrap_or_else(|| search_text.clone());
                    let plain = if !stored_plain.trim().is_empty() {
                        stored_plain
                    } else {
                        html.as_deref()
                            .and_then(extract_visible_text_from_html)
                            .unwrap_or(stored_plain)
                    };
                    return Ok(ClipboardPayload::RichText { plain, html, rtf });
                }

                if fmt_html.is_some() || fmt_rtf.is_some() {
                    let stored_plain = fmt_plain.unwrap_or(search_text);
                    let plain = if !stored_plain.trim().is_empty() {
                        stored_plain
                    } else {
                        fmt_html
                            .as_deref()
                            .and_then(extract_visible_text_from_html)
                            .unwrap_or(stored_plain)
                    };
                    return Ok(ClipboardPayload::RichText {
                        plain,
                        html: fmt_html,
                        rtf: fmt_rtf,
                    });
                }

                Ok(ClipboardPayload::Text {
                    plain: fmt_plain.unwrap_or(search_text),
                })
            }
            ClipKind::Image => {
                let fmt_hash = formats
                    .iter()
                    .find(|f| {
                        f.tier == FormatTier::Canonical && f.format_name == CANONICAL_MIME_IMAGE_PNG
                    })
                    .and_then(|f| f.blob_hash.clone());
                let hash = blob_ref
                    .or(fmt_hash)
                    .ok_or_else(|| StorageError::NotFound("missing image blob_ref".to_owned()))?;
                let png_bytes = self.blobs().get_image_png_bytes(&hash)?;
                let meta: serde_json::Value = serde_json::from_str(meta_json).unwrap_or_default();
                let width = meta["width"].as_u64().unwrap_or(0) as u32;
                let height = meta["height"].as_u64().unwrap_or(0) as u32;
                Ok(ClipboardPayload::Image {
                    png_bytes,
                    width,
                    height,
                })
            }
            ClipKind::Files => {
                if let Some(raw) = payload_inline
                    && let Ok(paths) = serde_json::from_str::<Vec<String>>(&raw)
                {
                    return Ok(ClipboardPayload::Files { paths });
                }
                if let Some(uri_list) =
                    self.find_canonical_format_string(formats, CANONICAL_MIME_URI_LIST)?
                {
                    let paths: Vec<String> = uri_list
                        .lines()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                        .collect();
                    return Ok(ClipboardPayload::Files { paths });
                }
                Err(StorageError::NotFound("missing file paths".to_owned()))
            }
        }
    }
}
