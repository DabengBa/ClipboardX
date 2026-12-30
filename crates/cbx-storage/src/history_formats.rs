//! Multi-format representation persistence (`item_formats`), atomic synchronization oplog
//! (`sync_oplog`), lossless derived-text overrides, item tagging, and `ClipboardWriteBatch`
//! assembly for [`HistoryStore`].

use cbx_domain::NewFormatRecord;
use std::collections::{HashMap, HashSet};

use cbx_domain::{
    CANONICAL_MIME_IMAGE_PNG, CANONICAL_MIME_TEXT_HTML, CANONICAL_MIME_TEXT_PLAIN,
    CANONICAL_MIME_TEXT_RTF, CANONICAL_MIME_URI_LIST, CapturedNativeFormat, ClipFormatDescriptor,
    ClipItemId, ClipKind, ClipboardPayload, ClipboardWriteBatch, FormatTier, GroupId, OsKind,
    StorageError, SyncOpKind, extract_visible_text_from_html,
};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde_json::json;

use crate::history_eviction_pool::{normalize_tag_input, resolve_or_insert_tag_tx};
use crate::history_repo::{ClipRepo, NewClipRecord, SyncOplogRepo, TaxonomyRepo};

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
    meta_json: String,
    search_text: String,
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

/// Ensures every persisted `clip_items` row has at least one canonical `item_formats` row.
///
/// Production builders always populate `rec.formats` explicitly; this fallback covers minimal
/// plain-text test records that omit `formats`.
pub(crate) fn resolve_effective_formats(rec: &NewClipRecord) -> Vec<NewFormatRecord> {
    if !rec.formats.is_empty() {
        return rec.formats.clone();
    }
    match rec.kind {
        ClipKind::Text | ClipKind::RichText => vec![NewFormatRecord::canonical_inline(
            CANONICAL_MIME_TEXT_PLAIN,
            rec.search_text.as_bytes().to_vec(),
        )],
        ClipKind::Files => vec![NewFormatRecord::canonical_inline(
            CANONICAL_MIME_URI_LIST,
            rec.search_text.as_bytes().to_vec(),
        )],
        ClipKind::Image => Vec::new(),
    }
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
    .map_err(|err| StorageError::database(format!("clear item_formats failed: {err}")))?;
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
        .map_err(|err| StorageError::database(format!("read max format sort_order: {err}")))?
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
        .map_err(|err| StorageError::database(format!("prepare item_formats insert: {err}")))?;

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
        .map_err(|err| StorageError::database(format!("insert item_format failed: {err}")))?;
    }
    Ok(())
}

pub(crate) fn collect_item_format_blob_hashes_tx(
    tx: &Transaction<'_>,
    item_id: i64,
) -> Result<Vec<String>, StorageError> {
    let mut stmt = tx
        .prepare("SELECT blob_hash FROM item_formats WHERE item_id = ?1 AND blob_hash IS NOT NULL")
        .map_err(|err| StorageError::database(format!("prepare format blob_hash query: {err}")))?;
    let rows = stmt
        .query_map(params![item_id], |r| r.get::<_, String>(0))
        .map_err(|err| StorageError::database(format!("query format blob_hashes: {err}")))?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row.map_err(|err| StorageError::database(err.to_string()))?);
    }
    Ok(out)
}

pub(crate) fn load_format_descriptors_conn(
    conn: &Connection,
    item_id: i64,
) -> Result<Vec<ClipFormatDescriptor>, StorageError> {
    let mut stmt = conn
        .prepare(
            "SELECT tier, os_kind, format_name, byte_size, blob_hash
             FROM item_formats
             WHERE item_id = ?1
             ORDER BY sort_order ASC, id ASC",
        )
        .map_err(|err| StorageError::database(format!("prepare load_format_descriptors: {err}")))?;
    let rows = stmt
        .query_map(params![item_id], |row| {
            let tier_raw: String = row.get(0)?;
            let os_raw: Option<String> = row.get(1)?;
            let format_name: String = row.get(2)?;
            let byte_size: i64 = row.get(3)?;
            let blob_hash: Option<String> = row.get(4)?;
            Ok(ClipFormatDescriptor {
                tier: FormatTier::parse(&tier_raw),
                os_kind: os_raw.as_deref().and_then(OsKind::parse_code),
                format_name,
                byte_size: byte_size.max(0) as u64,
                blob_hash,
            })
        })
        .map_err(|err| StorageError::database(format!("query load_format_descriptors: {err}")))?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row.map_err(|err| StorageError::database(err.to_string()))?);
    }
    Ok(out)
}

pub(crate) fn load_item_formats_conn(
    conn: &Connection,
    item_id: i64,
) -> Result<Vec<NewFormatRecord>, StorageError> {
    let stored = load_stored_format_rows_conn(conn, item_id)?;
    Ok(stored
        .into_iter()
        .map(|row| NewFormatRecord {
            tier: row.tier,
            os_kind: row.os_kind,
            format_name: row.format_name,
            inline_data: row.inline_data,
            blob_hash: row.blob_hash,
            byte_size: row.byte_size,
        })
        .collect())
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
        .map_err(|err| StorageError::database(format!("prepare load_stored_format_rows: {err}")))?;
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
        .map_err(|err| StorageError::database(format!("query load_stored_format_rows: {err}")))?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row.map_err(|err| StorageError::database(err.to_string()))?);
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
    .map_err(|err| StorageError::database(format!("append sync_oplog failed: {err}")))?;
    Ok(())
}

impl ClipRepo<'_> {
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
            .map_err(|err| StorageError::database(format!("set_derived_text tx failed: {err}")))?;

        let row: Option<(String, String, String)> = tx
            .query_row(
                "SELECT sync_uuid, meta_json, search_text FROM clip_items WHERE id = ?1 AND lifecycle_state = 'active'",
                params![id.0],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()
            .map_err(|err| StorageError::database(format!("set_derived_text lookup: {err}")))?;

        let Some((sync_uuid, existing_meta_json, search_text)) = row else {
            return Err(StorageError::not_found(id.to_string()));
        };

        let effective_text = derived_text.or(Some(search_text.as_str()));
        let was_otp = crate::history_sync_export::meta_json_is_otp(&existing_meta_json);
        let updated_meta_json = crate::history_sync_export::reconcile_meta_json_otp(
            &existing_meta_json,
            effective_text,
        );
        let now_is_otp = crate::history_sync_export::meta_json_is_otp(&updated_meta_json);
        let became_otp = !was_otp && now_is_otp;

        let hlc = self.next_hlc_sortable(now_ms);
        if became_otp {
            tx.execute(
                "UPDATE clip_items SET derived_text = ?1, meta_json = ?2, updated_at = ?3, hlc_clock = ?4 WHERE id = ?5",
                params![derived_text, updated_meta_json, now_ms, hlc, id.0],
            )
            .map_err(|err| {
                StorageError::database(format!("set_derived_text update failed: {err}"))
            })?;
        } else {
            tx.execute(
                "UPDATE clip_items SET derived_text = ?1, meta_json = ?2, hlc_clock = ?3 WHERE id = ?4",
                params![derived_text, updated_meta_json, hlc, id.0],
            )
            .map_err(|err| {
                StorageError::database(format!("set_derived_text update failed: {err}"))
            })?;
        }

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
            StorageError::database(format!("set_derived_text commit failed: {err}"))
        })?;
        Ok(())
    }
}

impl TaxonomyRepo<'_> {
    /// Attaches one or more normalized tags to `item_id` inside a single SQLite `IMMEDIATE`
    /// transaction so a failure on any tag rolls back the entire batch atomically. Records a
    /// `Metadata` synchronization oplog entry when at least one new tag link is inserted.
    pub fn add_item_tags(
        &self,
        item_id: ClipItemId,
        tag_names: &[&str],
        now_ms: i64,
    ) -> Result<usize, StorageError> {
        let mut normalized_tags = Vec::new();
        let mut seen_lower = HashSet::new();
        for raw in tag_names {
            if let Some(normalized) = normalize_tag_input(raw) {
                let lower = normalized.to_lowercase();
                if seen_lower.insert(lower) {
                    normalized_tags.push(normalized);
                }
            }
        }
        if normalized_tags.is_empty() {
            return Err(StorageError::database(
                "tag name cannot be empty".to_owned(),
            ));
        }

        let mut conn = self.lock_conn()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|err| StorageError::database(format!("add_item_tags tx failed: {err}")))?;

        let sync_uuid: Option<String> = tx
            .query_row(
                "SELECT sync_uuid FROM clip_items WHERE id = ?1 AND lifecycle_state = 'active'",
                params![item_id.0],
                |r| r.get(0),
            )
            .optional()
            .map_err(|err| StorageError::database(format!("add_item_tags lookup: {err}")))?;

        let Some(sync_uuid) = sync_uuid else {
            return Err(StorageError::not_found(item_id.to_string()));
        };

        let mut added_names = Vec::new();
        for normalized in &normalized_tags {
            let (tag_id, canonical_name) = resolve_or_insert_tag_tx(&tx, normalized, now_ms)?;
            let inserted = tx
                .execute(
                    "INSERT OR IGNORE INTO item_tags (item_id, tag_id) VALUES (?1, ?2)",
                    params![item_id.0, tag_id],
                )
                .map_err(|err| StorageError::database(format!("insert item_tag failed: {err}")))?;
            if inserted > 0 {
                added_names.push(canonical_name);
            }
        }

        if !added_names.is_empty() {
            let hlc = self.next_hlc_sortable(now_ms);
            tx.execute(
                "UPDATE clip_items SET hlc_clock = ?1 WHERE id = ?2",
                params![hlc, item_id.0],
            )
            .map_err(|err| StorageError::database(format!("update item hlc failed: {err}")))?;
            let payload = if added_names.len() == 1 {
                json!({ "field": "tags", "added": added_names[0] }).to_string()
            } else {
                json!({ "field": "tags", "added": added_names }).to_string()
            };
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
            .map_err(|err| StorageError::database(format!("add_item_tags commit failed: {err}")))?;
        Ok(added_names.len())
    }

    /// Attaches a normalized tag to `item_id`, creating the tag record if needed and recording
    /// a `Metadata` synchronization oplog entry in the same transaction.
    pub fn add_item_tag(
        &self,
        item_id: ClipItemId,
        tag_name: &str,
        now_ms: i64,
    ) -> Result<(), StorageError> {
        let _ = self.add_item_tags(item_id, &[tag_name], now_ms)?;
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
            .map_err(|err| StorageError::database(format!("remove_item_tag tx failed: {err}")))?;

        let sync_uuid: Option<String> = tx
            .query_row(
                "SELECT sync_uuid FROM clip_items WHERE id = ?1 AND lifecycle_state = 'active'",
                params![item_id.0],
                |r| r.get(0),
            )
            .optional()
            .map_err(|err| StorageError::database(format!("remove_item_tag lookup: {err}")))?;

        let Some(sync_uuid) = sync_uuid else {
            return Err(StorageError::not_found(item_id.to_string()));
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
                    StorageError::database(format!("remove_item_tag scan prepare: {err}"))
                })?;
            let rows = stmt
                .query_map(params![item_id.0], |r| {
                    Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
                })
                .map_err(|err| {
                    StorageError::database(format!("remove_item_tag scan query: {err}"))
                })?;
            let mut matches = Vec::new();
            for row in rows {
                let (tid, tname) = row.map_err(|err| StorageError::database(err.to_string()))?;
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
                .map_err(|err| StorageError::database(format!("delete item_tag failed: {err}")))?;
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
            .map_err(|err| StorageError::database(format!("update item hlc failed: {err}")))?;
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
            StorageError::database(format!("remove_item_tag commit failed: {err}"))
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
            .map_err(|err| StorageError::database(format!("prepare list_item_tags: {err}")))?;
        let rows = stmt
            .query_map(params![item_id.0], |r| r.get::<_, String>(0))
            .map_err(|err| StorageError::database(format!("query list_item_tags: {err}")))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(|err| StorageError::database(err.to_string()))?);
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
            .map_err(|err| StorageError::database(format!("prepare group_counts: {err}")))?;
        let rows = stmt
            .query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))
            .map_err(|err| StorageError::database(format!("query group_counts: {err}")))?;
        let mut counts = HashMap::new();
        for row in rows {
            let (gid, cnt) = row.map_err(|err| StorageError::database(err.to_string()))?;
            counts.insert(GroupId(gid), cnt.max(0) as u64);
        }
        Ok(counts)
    }
}

impl SyncOplogRepo<'_> {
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
                StorageError::database(format!("prepare list_sync_oplog_since: {err}"))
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
            .map_err(|err| StorageError::database(format!("query list_sync_oplog_since: {err}")))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(|err| StorageError::database(err.to_string()))?);
        }
        Ok(out)
    }
}

impl ClipRepo<'_> {
    /// Loads all stored `1:N` format records (inline bytes and CAS blob hashes) for `id`.
    pub fn load_item_formats(&self, id: ClipItemId) -> Result<Vec<NewFormatRecord>, StorageError> {
        let conn = self.lock_conn()?;
        load_item_formats_conn(&conn, id.0)
    }

    /// Reconstructs an atomic [`ClipboardWriteBatch`] for clipboard write-back:
    /// - For explicit derived text or a plain request on a non-image item, returns
    ///   `ClipboardWriteBatch::primary_only(ClipboardPayload::Text { plain })`.
    /// - Otherwise reconstructs the full canonical `primary` payload solely from `item_formats`
    ///   and attaches all stored `FormatTier::NativeRaw` streams matching `target_os`.
    pub fn load_write_batch(
        &self,
        id: ClipItemId,
        force_plain: bool,
        target_os: Option<OsKind>,
    ) -> Result<ClipboardWriteBatch, StorageError> {
        self.read_write_batch(id, None, force_plain, target_os)?
            .ok_or_else(|| StorageError::not_found(id.to_string()))
    }

    /// Returns no batch for a replaced version. A missing row remains a distinct storage error.
    pub fn load_versioned_write_batch(
        &self,
        version: &cbx_domain::ClipVersionFingerprint,
        force_plain: bool,
        target_os: Option<OsKind>,
    ) -> Result<Option<ClipboardWriteBatch>, StorageError> {
        self.read_write_batch(version.id, Some(version), force_plain, target_os)
    }

    fn read_write_batch(
        &self,
        id: ClipItemId,
        version: Option<&cbx_domain::ClipVersionFingerprint>,
        force_plain: bool,
        target_os: Option<OsKind>,
    ) -> Result<Option<ClipboardWriteBatch>, StorageError> {
        let (row, formats) = {
            let mut conn = self.lock_conn()?;
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Deferred)
                .map_err(|err| StorageError::database(format!("write batch snapshot: {err}")))?;
            let row = tx
                .query_row(
                    "SELECT kind, derived_text, meta_json, search_text, content_hash,
                        COALESCE(sync_uuid, '')
                 FROM clip_items WHERE id = ?1 AND lifecycle_state = 'active'",
                    params![id.0],
                    |r| {
                        let kind_raw: String = r.get(0)?;
                        let derived_text: Option<String> = r.get(1)?;
                        if let Some(expected) = version {
                            let Some(kind) = ClipKind::parse(&kind_raw) else {
                                return Ok(None);
                            };
                            if !expected.matches_payload(
                                &r.get::<_, String>(4)?,
                                &r.get::<_, String>(5)?,
                                kind,
                                derived_text.as_deref(),
                            ) {
                                return Ok(None);
                            }
                        }
                        Ok(Some(WriteBatchItemRow {
                            kind_raw,
                            derived_text,
                            meta_json: r.get(2)?,
                            search_text: r.get(3)?,
                        }))
                    },
                )
                .optional()
                .map_err(|err| StorageError::database(format!("load_write_batch lookup: {err}")))?
                .ok_or_else(|| StorageError::not_found(id.to_string()))?;
            let Some(row) = row else { return Ok(None) };
            let formats = if row.derived_text.is_some() {
                Vec::new()
            } else {
                load_stored_format_rows_conn(&tx, id.0)?
            };
            tx.commit().map_err(|err| {
                StorageError::database(format!("end write batch snapshot: {err}"))
            })?;
            (row, formats)
        };
        self.assemble_write_batch(row, formats, force_plain, target_os)
            .map(Some)
    }

    fn assemble_write_batch(
        &self,
        row: WriteBatchItemRow,
        formats: Vec<StoredFormatRow>,
        force_plain: bool,
        target_os: Option<OsKind>,
    ) -> Result<ClipboardWriteBatch, StorageError> {
        let WriteBatchItemRow {
            kind_raw,
            derived_text,
            meta_json,
            search_text,
        } = row;
        let kind = ClipKind::parse(&kind_raw).unwrap_or(ClipKind::Text);

        if let Some(dt) = derived_text {
            return Ok(ClipboardWriteBatch::primary_only(ClipboardPayload::Text {
                plain: dt,
            }));
        }

        // Image search labels describe the payload and must never replace its pixels.
        if force_plain && kind != ClipKind::Image {
            let plain = self.resolve_plain_text_from_stored(kind, &search_text, &formats)?;
            return Ok(ClipboardWriteBatch::primary_only(ClipboardPayload::Text {
                plain,
            }));
        }

        let primary = self.reconstruct_primary_payload(kind, &meta_json, search_text, &formats)?;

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
        search_text: &str,
        formats: &[StoredFormatRow],
    ) -> Result<String, StorageError> {
        match kind {
            ClipKind::Text => {
                if let Some(plain) =
                    self.find_canonical_format_string(formats, CANONICAL_MIME_TEXT_PLAIN)?
                {
                    return Ok(plain);
                }
                Ok(search_text.to_owned())
            }
            ClipKind::RichText => {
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
                if let Some(uri_list) =
                    self.find_canonical_format_string(formats, CANONICAL_MIME_URI_LIST)?
                {
                    return Ok(uri_list);
                }
                Ok(search_text.to_owned())
            }
            ClipKind::Image => Err(StorageError::database(
                "image has no plain text format".to_owned(),
            )),
        }
    }

    fn reconstruct_primary_payload(
        &self,
        kind: ClipKind,
        meta_json: &str,
        search_text: String,
        formats: &[StoredFormatRow],
    ) -> Result<ClipboardPayload, StorageError> {
        match kind {
            ClipKind::Text => {
                let plain =
                    self.resolve_plain_text_from_stored(ClipKind::Text, &search_text, formats)?;
                Ok(ClipboardPayload::Text { plain })
            }
            ClipKind::RichText => {
                let fmt_plain =
                    self.find_canonical_format_string(formats, CANONICAL_MIME_TEXT_PLAIN)?;
                let fmt_html =
                    self.find_canonical_format_string(formats, CANONICAL_MIME_TEXT_HTML)?;
                let fmt_rtf =
                    self.find_canonical_format_string(formats, CANONICAL_MIME_TEXT_RTF)?;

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
                let hash = formats
                    .iter()
                    .find(|f| {
                        f.tier == FormatTier::Canonical && f.format_name == CANONICAL_MIME_IMAGE_PNG
                    })
                    .and_then(|f| f.blob_hash.clone())
                    .ok_or_else(|| {
                        StorageError::not_found("missing canonical image/png blob_hash".to_owned())
                    })?;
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
                Err(StorageError::not_found("missing file paths".to_owned()))
            }
        }
    }
}
