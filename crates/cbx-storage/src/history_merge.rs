//! Short-window progressive rich-format merging for multi-step same-plain-text clipboard captures.
//!
//! Many editors, browsers, and spreadsheet applications populate the OS clipboard in two rapid
//! phases within a few hundred milliseconds (for example emitting `Text { plain }` first and
//! following up `40-200ms` later with `RichText { plain, html, rtf }` or additional `NativeRaw`
//! streams, or vice versa). This module merges compatible same-plain captures non-destructively
//! inside a single `IMMEDIATE` SQLite transaction without ever overwriting user metadata
//! (`is_pinned`, `pin_order`, `group_id`, `alias`, `ocr_text`, `derived_text`, or `item_tags`)
//! and without trimming leading or trailing code indentation whitespace.

use cbx_domain::NewFormatRecord;
use std::collections::BTreeSet;

use cbx_domain::{
    CANONICAL_MIME_TEXT_PLAIN, ClipItemId, ClipKind, GroupId, META_KEY_SOURCE_WINDOW_TITLE,
    StorageError, SyncOpKind, UuidV7,
};
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};
use serde_json::{Value, json};

use crate::history_formats::{
    append_sync_oplog_tx, collect_item_format_blob_hashes_tx, insert_new_item_formats_tx,
    merge_missing_item_formats_tx, replace_item_formats_tx, resolve_effective_formats,
};
use crate::history_queries::{SUMMARY_SELECT_COLUMNS, SearchCandidate, map_summary_row};
use crate::history_repo::{ClipRepo, NewClipRecord, tombstone_item_tx};

/// Default time window (`650ms`) within which consecutive compatible text/rich-text captures
/// carrying byte-identical untrimmed plain text are progressively merged into one logical item.
pub const SAME_PLAIN_MERGE_WINDOW_MS: i64 = 650;

/// Persistence outcome returned by [`HistoryStore::ingest_record`], distinguishing brand-new
/// active rows from deduplicated or progressively merged existing active rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IngestWriteOutcome {
    pub id: ClipItemId,
    /// `true` when this capture created a brand-new row or resurrected a tombstoned row into an
    /// active item; `false` when it matched or merged into an already-active history item.
    pub was_newly_created: bool,
}

struct PlainMergeInput<'a> {
    rec: &'a NewClipRecord,
    effective_formats: &'a [NewFormatRecord],
    exact_plain: Option<&'a str>,
    merge_window_ms: i64,
    promote_duplicate: bool,
    hlc: &'a str,
    prefetched_plain: Option<&'a (i64, String, String)>,
}
struct RecentActiveTextRow {
    id: i64,
    cur_uuid: String,
    kind: ClipKind,
    source_app_name: Option<String>,
    updated_at_ms: i64,
}

/// Returns `true` when two capture source application names are compatible for progressive
/// multi-step format merging (case-insensitive match, or either side lacks an application name).
pub fn source_apps_compatible(prev_app: Option<&str>, next_app: Option<&str>) -> bool {
    let prev = prev_app.map(str::trim).filter(|s| !s.is_empty());
    let next = next_app.map(str::trim).filter(|s| !s.is_empty());
    match (prev, next) {
        (Some(a), Some(b)) => a.eq_ignore_ascii_case(b) || a.to_lowercase() == b.to_lowercase(),
        (None, _) | (_, None) => true,
    }
}

fn merge_source_window_title_meta_json(
    existing_meta_json: &str,
    incoming_meta_json: &str,
) -> Option<String> {
    let incoming_title = serde_json::from_str::<Value>(incoming_meta_json)
        .ok()
        .and_then(|v| {
            v.get(META_KEY_SOURCE_WINDOW_TITLE)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        })?;
    let mut map = match serde_json::from_str::<Value>(existing_meta_json) {
        Ok(Value::Object(m)) => m,
        _ => serde_json::Map::new(),
    };
    if map
        .get(META_KEY_SOURCE_WINDOW_TITLE)
        .and_then(Value::as_str)
        == Some(incoming_title.as_str())
    {
        return None;
    }
    map.insert(
        META_KEY_SOURCE_WINDOW_TITLE.to_owned(),
        Value::String(incoming_title),
    );
    Some(Value::Object(map).to_string())
}

impl ClipRepo<'_> {
    /// Persists a record together with an optional non-empty alias and optional custom group
    /// assignment inside a single `IMMEDIATE` SQLite transaction so any metadata/group failure
    /// rolls back the entire write cleanly.
    pub fn upsert_item_with_metadata(
        &self,
        rec: &NewClipRecord,
        alias: Option<&str>,
        group_id: Option<GroupId>,
    ) -> Result<ClipItemId, StorageError> {
        Ok(self
            .ingest_record_inner(rec, None, 0, true, alias, group_id)?
            .id)
    }

    /// Persists an ingested clipboard record inside a single `IMMEDIATE` SQLite transaction,
    /// combining exact `content_hash` deduplication, short-window (`<= merge_window_ms`)
    /// progressive same-plain rich-format merging, tombstone resurrection, and fresh insertion.
    pub fn ingest_record(
        &self,
        rec: &NewClipRecord,
        exact_plain: Option<&str>,
        merge_window_ms: i64,
        promote_duplicate: bool,
    ) -> Result<IngestWriteOutcome, StorageError> {
        self.ingest_record_inner(
            rec,
            exact_plain,
            merge_window_ms,
            promote_duplicate,
            None,
            None,
        )
    }

    fn ingest_record_inner(
        &self,
        rec: &NewClipRecord,
        exact_plain: Option<&str>,
        merge_window_ms: i64,
        promote_duplicate: bool,
        alias: Option<&str>,
        group_id: Option<GroupId>,
    ) -> Result<IngestWriteOutcome, StorageError> {
        let effective_formats = resolve_effective_formats(rec);
        #[cfg(feature = "fault-injection")]
        {
            if let Some(blob_hash) = rec.thumb_ref.as_deref().or_else(|| {
                effective_formats
                    .iter()
                    .find_map(|f| f.blob_hash.as_deref())
            }) {
                let detail = format!("content={};blob={blob_hash}", rec.content_hash);
                cbx_config::fault_point::notify_and_park_if_armed(
                    "after_blob_before_tx_commit",
                    &detail,
                );
            }
        }
        let hlc = self.next_hlc_sortable(rec.timestamp_ms);
        // Pre-fetch the latest active clip's CAS plain-text blob outside the SQLite connection
        // lock so no write transaction ever acquires a shard read lock (`L1`) while holding
        // `L2(SQLite conn)`, preserving the global acyclic lock order `L0 -> L1 -> L2`.
        let prefetched_plain =
            self.prefetch_latest_active_plain_blob(rec, exact_plain, merge_window_ms)?;

        let (outcome, stale_blobs) = {
            let mut conn = self.lock_conn()?;
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(|err| StorageError::database(format!("ingest_record tx failed: {err}")))?;

            let mut stale = BTreeSet::new();

            // 1. Exact active `content_hash` hit: apply the promotion policy and increment `use_count`, merge missing
            //    `1:N` formats, refresh lightweight source window title metadata when present, and
            //    keep every user attribute untouched.
            let outcome = if let Some(active) = self.try_bump_active_exact_tx(
                &tx,
                rec,
                &effective_formats,
                &hlc,
                &mut stale,
                promote_duplicate,
            )? {
                active
            } else if let Some(merged_id) = self.try_merge_recent_same_plain_tx(
                &tx,
                PlainMergeInput {
                    rec,
                    effective_formats: &effective_formats,
                    exact_plain,
                    merge_window_ms,
                    promote_duplicate,
                    hlc: &hlc,
                    prefetched_plain: prefetched_plain.as_ref(),
                },
                &mut stale,
            )? {
                IngestWriteOutcome {
                    id: ClipItemId(merged_id),
                    was_newly_created: false,
                }
            } else {
                // 3. Check for a pending-eviction row to restore losslessly, a tombstoned row to
                //    resurrect, or insert fresh.
                self.restore_or_insert_item_tx(&tx, rec, &effective_formats, &hlc, &mut stale)?
            };

            self.apply_optional_metadata_tx(&tx, rec, outcome.id, alias, group_id)?;

            #[cfg(feature = "fault-injection")]
            {
                let first_blob = rec
                    .thumb_ref
                    .as_deref()
                    .or_else(|| {
                        effective_formats
                            .iter()
                            .find_map(|f| f.blob_hash.as_deref())
                    })
                    .unwrap_or("");
                let detail = format!(
                    "id={};content={};blob={first_blob}",
                    outcome.id.0, rec.content_hash
                );
                cbx_config::fault_point::notify_and_park_if_armed(
                    "inside_sqlite_tx_before_commit",
                    &detail,
                );
            }

            tx.commit()
                .map_err(|err| StorageError::database(format!("ingest_record commit: {err}")))?;
            (outcome, stale)
        };

        // The database references are now committed: release any pending-commit markers created
        // by this record's staged blobs so a concurrent GC may reclaim them once unreferenced.
        let mut committed_blobs = Vec::new();
        if let Some(hash) = rec.thumb_ref.as_deref() {
            committed_blobs.push(hash.to_owned());
        }
        for fmt in &effective_formats {
            if let Some(hash) = fmt.blob_hash.as_deref() {
                committed_blobs.push(hash.to_owned());
            }
        }
        if !committed_blobs.is_empty() {
            self.blobs().mark_blobs_committed(&committed_blobs);
        }

        let _gc_report = self.gc_blobs_post_commit(stale_blobs);

        Ok(outcome)
    }

    /// Handles an exact active `content_hash` hit by bumping usage counters, merging missing
    /// formats, and refreshing source window title metadata without touching user attributes.
    fn try_bump_active_exact_tx(
        &self,
        tx: &Transaction<'_>,
        rec: &NewClipRecord,
        effective_formats: &[NewFormatRecord],
        hlc: &str,
        stale: &mut BTreeSet<String>,
        promote_duplicate: bool,
    ) -> Result<Option<IngestWriteOutcome>, StorageError> {
        let active_exact: Option<(i64, String, String)> = tx
            .query_row(
                "SELECT id, COALESCE(sync_uuid, ''), COALESCE(meta_json, '{}')
                 FROM clip_items
                 WHERE content_hash = ?1 AND lifecycle_state = 'active'",
                params![rec.content_hash],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()
            .map_err(|err| StorageError::database(format!("active dedup lookup failed: {err}")))?;

        let Some((id, cur_uuid, cur_meta_json)) = active_exact else {
            return Ok(None);
        };
        let sync_uuid = ensure_sync_uuid(cur_uuid, rec.timestamp_ms);
        let promoted_at = promote_duplicate
            .then(|| Self::promotion_time(tx, id, rec.timestamp_ms))
            .transpose()?;
        let next_meta_json = merge_source_window_title_meta_json(&cur_meta_json, &rec.meta_json)
            .unwrap_or(cur_meta_json);
        tx.execute(
            "UPDATE clip_items
             SET sync_uuid = ?1,
                 lifecycle_state = 'active',
                 deleted_at = NULL,
                 updated_at = CASE WHEN pin_order IS NULL THEN COALESCE(?2, updated_at) ELSE updated_at END,
                 use_count = use_count + 1,
                 source_app_name = COALESCE(?3, source_app_name),
                 source_app_id = COALESCE(?4, source_app_id),
                 meta_json = ?5,
                 hlc_clock = ?6
             WHERE id = ?7",
            params![
                sync_uuid,
                promoted_at,
                rec.source_app_name,
                rec.source_app_id,
                next_meta_json,
                hlc,
                id,
            ],
        )
        .map_err(|err| StorageError::database(format!("dedup bump failed: {err}")))?;

        merge_missing_item_formats_tx(tx, id, effective_formats)?;
        for h in effective_formats
            .iter()
            .filter_map(|f| f.blob_hash.as_ref())
        {
            stale.insert(h.clone());
        }
        append_upsert_oplog_tx(tx, &sync_uuid, hlc, rec)?;
        Ok(Some(IngestWriteOutcome {
            id: ClipItemId(id),
            was_newly_created: false,
        }))
    }

    /// Restores a pending-eviction row, resurrects a tombstoned row, or inserts a fresh item.
    fn restore_or_insert_item_tx(
        &self,
        tx: &Transaction<'_>,
        rec: &NewClipRecord,
        effective_formats: &[NewFormatRecord],
        hlc: &str,
        stale: &mut BTreeSet<String>,
    ) -> Result<IngestWriteOutcome, StorageError> {
        let pending_row: Option<(i64, String)> = tx
            .query_row(
                "SELECT id, COALESCE(sync_uuid, '')
                 FROM clip_items
                 WHERE content_hash = ?1 AND lifecycle_state = 'pending_eviction'",
                params![rec.content_hash],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(|err| {
                StorageError::database(format!("pending_eviction dedup lookup failed: {err}"))
            })?;

        if let Some((id, cur_uuid)) = pending_row {
            let sync_uuid = ensure_sync_uuid(cur_uuid, rec.timestamp_ms);
            tx.execute(
                "UPDATE clip_items
                 SET sync_uuid = ?1,
                     lifecycle_state = 'active',
                     deleted_at = NULL,
                     updated_at = ?2,
                     use_count = use_count + 1,
                     source_app_name = COALESCE(?3, source_app_name),
                     source_app_id = COALESCE(?4, source_app_id),
                     hlc_clock = ?5
                 WHERE id = ?6",
                params![
                    sync_uuid,
                    rec.timestamp_ms,
                    rec.source_app_name,
                    rec.source_app_id,
                    hlc,
                    id,
                ],
            )
            .map_err(|err| {
                StorageError::database(format!("restore pending_eviction hit: {err}"))
            })?;

            merge_missing_item_formats_tx(tx, id, effective_formats)?;
            for h in effective_formats
                .iter()
                .filter_map(|f| f.blob_hash.as_ref())
            {
                stale.insert(h.clone());
            }
            append_upsert_oplog_tx(tx, &sync_uuid, hlc, rec)?;
            return Ok(IngestWriteOutcome {
                id: ClipItemId(id),
                was_newly_created: true,
            });
        }

        let tomb_row: Option<(i64, String, Option<String>)> = tx
            .query_row(
                "SELECT id, COALESCE(sync_uuid, ''), thumb_ref
                 FROM clip_items
                 WHERE content_hash = ?1 AND lifecycle_state = 'tombstone'",
                params![rec.content_hash],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()
            .map_err(|err| {
                StorageError::database(format!("tombstone dedup lookup failed: {err}"))
            })?;

        if let Some((id, cur_uuid, old_thumb)) = tomb_row {
            let sync_uuid = ensure_sync_uuid(cur_uuid, rec.timestamp_ms);
            if let Some(h) = old_thumb {
                stale.insert(h);
            }
            for h in collect_item_format_blob_hashes_tx(tx, id)? {
                stale.insert(h);
            }

            tx.execute(
                "UPDATE clip_items
                 SET sync_uuid = ?1,
                     lifecycle_state = 'active',
                     deleted_at = NULL,
                     kind = ?2,
                     detected_subtype = ?3,
                     detected_lang = ?4,
                     preview_text = ?5,
                     search_text = ?6,
                     pinyin_index = ?7,
                     ocr_text = '',
                     alias = '',
                     derived_text = NULL,
                     thumb_ref = ?8,
                     meta_json = ?9,
                     source_app_name = ?10,
                     source_app_id = ?11,
                     use_count = 1,
                     byte_size = ?12,
                     updated_at = ?13,
                     hlc_clock = ?14
                 WHERE id = ?15",
                params![
                    sync_uuid,
                    rec.kind.as_str(),
                    rec.subtype.as_str(),
                    rec.detected_lang,
                    rec.preview_text,
                    rec.search_text,
                    rec.pinyin_index,
                    rec.thumb_ref,
                    rec.meta_json,
                    rec.source_app_name,
                    rec.source_app_id,
                    rec.byte_size as i64,
                    rec.timestamp_ms,
                    hlc,
                    id,
                ],
            )
            .map_err(|err| StorageError::database(format!("resurrect tombstone failed: {err}")))?;

            replace_item_formats_tx(tx, id, effective_formats)?;
            append_upsert_oplog_tx(tx, &sync_uuid, hlc, rec)?;
            return Ok(IngestWriteOutcome {
                id: ClipItemId(id),
                was_newly_created: true,
            });
        }

        let sync_uuid = UuidV7::generate(rec.timestamp_ms).to_string();
        tx.execute(
            "INSERT INTO clip_items (
                content_hash, kind, detected_subtype, detected_lang,
                preview_text, search_text, pinyin_index,
                thumb_ref, meta_json,
                source_app_name, source_app_id, byte_size, created_at, updated_at,
                sync_uuid, lifecycle_state, hlc_clock
            ) VALUES (
                ?1, ?2, ?3, ?4,
                ?5, ?6, ?7,
                ?8, ?9,
                ?10, ?11, ?12, ?13, ?13,
                ?14, 'active', ?15
            )",
            params![
                rec.content_hash,
                rec.kind.as_str(),
                rec.subtype.as_str(),
                rec.detected_lang,
                rec.preview_text,
                rec.search_text,
                rec.pinyin_index,
                rec.thumb_ref,
                rec.meta_json,
                rec.source_app_name,
                rec.source_app_id,
                rec.byte_size as i64,
                rec.timestamp_ms,
                sync_uuid,
                hlc,
            ],
        )
        .map_err(|err| StorageError::database(format!("insert clip item failed: {err}")))?;

        let id = tx.last_insert_rowid();
        insert_new_item_formats_tx(tx, id, effective_formats)?;
        append_upsert_oplog_tx(tx, &sync_uuid, hlc, rec)?;
        Ok(IngestWriteOutcome {
            id: ClipItemId(id),
            was_newly_created: true,
        })
    }

    /// Applies an optional non-empty alias and custom group assignment inside the ingest tx.
    fn apply_optional_metadata_tx(
        &self,
        tx: &Transaction<'_>,
        rec: &NewClipRecord,
        outcome_id: ClipItemId,
        alias: Option<&str>,
        group_id: Option<GroupId>,
    ) -> Result<(), StorageError> {
        let trimmed_alias = alias.map(str::trim).filter(|s| !s.is_empty());
        if trimmed_alias.is_some() || group_id.is_some() {
            let sync_uuid: String = tx
                .query_row(
                    "SELECT COALESCE(sync_uuid, '')
                     FROM clip_items
                     WHERE id = ?1 AND lifecycle_state = 'active'",
                    params![outcome_id.0],
                    |r| r.get(0),
                )
                .map_err(|err| {
                    StorageError::database(format!("metadata sync_uuid lookup failed: {err}"))
                })?;
            if let Some(alias_val) = trimmed_alias {
                let meta_hlc = self.next_hlc_sortable(rec.timestamp_ms);
                tx.execute(
                    "UPDATE clip_items SET alias = ?1, hlc_clock = ?2 WHERE id = ?3",
                    params![alias_val, meta_hlc, outcome_id.0],
                )
                .map_err(|err| {
                    StorageError::database(format!("atomic update_alias failed: {err}"))
                })?;
                let payload = json!({ "field": "alias" }).to_string();
                append_sync_oplog_tx(
                    tx,
                    &sync_uuid,
                    SyncOpKind::Metadata,
                    &meta_hlc,
                    &payload,
                    rec.timestamp_ms,
                )?;
            }
            if let Some(gid) = group_id {
                let group_exists: Option<i64> = tx
                    .query_row("SELECT id FROM groups WHERE id = ?1", params![gid.0], |r| {
                        r.get(0)
                    })
                    .optional()
                    .map_err(|err| {
                        StorageError::database(format!("verify group existence failed: {err}"))
                    })?;
                if group_exists.is_none() {
                    return Err(StorageError::not_found(format!("group {}", gid.0)));
                }
                let meta_hlc = self.next_hlc_sortable(rec.timestamp_ms);
                tx.execute(
                    "UPDATE clip_items SET group_id = ?1, hlc_clock = ?2 WHERE id = ?3",
                    params![gid.0, meta_hlc, outcome_id.0],
                )
                .map_err(|err| {
                    StorageError::database(format!("atomic assign_group failed: {err}"))
                })?;
                let payload = json!({ "field": "group_id", "value": gid.0 }).to_string();
                append_sync_oplog_tx(
                    tx,
                    &sync_uuid,
                    SyncOpKind::Metadata,
                    &meta_hlc,
                    &payload,
                    rec.timestamp_ms,
                )?;
            }
        }
        Ok(())
    }

    /// Non-destructively merges `rec` into a specific active text/rich-text item `target_id`
    /// when `target_id` is still active and its exact untrimmed plain text equals `exact_plain`.
    ///
    /// Never downgrades `RichText` to `Text` and never touches user metadata (`is_pinned`,
    /// `pin_order`, `group_id`, `alias`, `ocr_text`, `derived_text`, or `item_tags`).
    pub fn try_merge_into_active_item_by_exact_plain(
        &self,
        target_id: ClipItemId,
        exact_plain: &str,
        rec: &NewClipRecord,
        promote_duplicate: bool,
    ) -> Result<bool, StorageError> {
        if !matches!(rec.kind, ClipKind::Text | ClipKind::RichText) {
            return Ok(false);
        }
        let effective_formats = resolve_effective_formats(rec);
        #[cfg(feature = "fault-injection")]
        {
            if let Some(blob_hash) = rec.thumb_ref.as_deref().or_else(|| {
                effective_formats
                    .iter()
                    .find_map(|f| f.blob_hash.as_deref())
            }) {
                let detail = format!("content={};blob={blob_hash}", rec.content_hash);
                cbx_config::fault_point::notify_and_park_if_armed(
                    "after_blob_before_tx_commit",
                    &detail,
                );
            }
        }
        let hlc = self.next_hlc_sortable(rec.timestamp_ms);
        let prefetched_plain = self.prefetch_item_plain_blob(target_id.0)?;

        let (merged, stale_blobs) = {
            let mut conn = self.lock_conn()?;
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(|err| {
                    StorageError::database(format!("merge_into_active_item tx failed: {err}"))
                })?;

            let row: Option<RecentActiveTextRow> = tx
                .query_row(
                    "SELECT id, COALESCE(sync_uuid, ''), kind, source_app_name, updated_at
                     FROM clip_items
                     WHERE id = ?1 AND lifecycle_state = 'active' AND kind IN ('text', 'rich_text')",
                    params![target_id.0],
                    map_recent_active_text_row,
                )
                .optional()
                .map_err(|err| {
                    StorageError::database(format!("merge_into_active_item lookup: {err}"))
                })?;

            let Some(prev) = row else {
                return Ok(false);
            };
            let Some(prev_plain) =
                self.load_exact_untrimmed_plain_tx(&tx, &prev, prefetched_plain.as_ref())?
            else {
                return Ok(false);
            };
            if prev_plain != exact_plain {
                return Ok(false);
            }

            let mut stale = BTreeSet::new();
            apply_progressive_plain_merge_tx(
                &tx,
                &prev,
                rec,
                &effective_formats,
                &hlc,
                &mut stale,
                MergePolicy {
                    count_reuse: true,
                    promote_duplicate,
                },
            )?;

            tx.commit().map_err(|err| {
                StorageError::database(format!("merge_into_active_item commit: {err}"))
            })?;
            (true, stale)
        };

        let _gc_report = self.gc_blobs_post_commit(stale_blobs);

        Ok(merged)
    }

    /// Loads a single active [`SearchCandidate`] by `id` without loading `item_formats` blobs.
    /// columns, matching the exact projection of [`Self::load_hot_candidates`].
    pub fn load_hot_candidate_by_id(
        &self,
        id: ClipItemId,
    ) -> Result<SearchCandidate, StorageError> {
        let conn = self.lock_conn()?;
        let sql = format!(
            "SELECT {SUMMARY_SELECT_COLUMNS},
                    c.search_text, c.pinyin_index,
                    c.paste_count, c.last_pasted_at, c.paste_apps_json
             FROM clip_items c
             WHERE c.id = ?1 AND c.lifecycle_state = 'active'"
        );
        conn.query_row(&sql, params![id.0], |row| {
            let summary = map_summary_row(row)?;
            let search_text: String = row.get(22)?;
            let pinyin_index: String = row.get(23)?;
            let paste_count: i64 = row.get(24)?;
            let last_pasted_at_ms: Option<i64> = row.get(25)?;
            let paste_apps_json: String = row.get(26)?;
            Ok(SearchCandidate {
                summary,
                search_text,
                pinyin_index,
                paste_count: paste_count.max(0) as u32,
                last_pasted_at_ms,
                paste_apps_json,
            })
        })
        .optional()
        .map_err(|err| StorageError::database(format!("load_hot_candidate_by_id failed: {err}")))?
        .ok_or_else(|| StorageError::not_found(id.to_string()))
    }

    fn prefetch_item_plain_blob(
        &self,
        item_id: i64,
    ) -> Result<Option<(i64, String, String)>, StorageError> {
        let blob_hash: Option<String> = {
            let conn = self.lock_conn()?;
            conn.query_row(
                "SELECT blob_hash
                 FROM item_formats
                 WHERE item_id = ?1 AND tier = 'canonical' AND format_name = ?2
                   AND inline_data IS NULL AND blob_hash IS NOT NULL
                 LIMIT 1",
                params![item_id, CANONICAL_MIME_TEXT_PLAIN],
                |r| r.get(0),
            )
            .optional()
            .map_err(|err| {
                StorageError::database(format!("prefetch canonical text/plain blob_hash: {err}"))
            })?
        };
        let Some(hash) = blob_hash else {
            return Ok(None);
        };
        let bytes = self.blobs().get_bytes(&hash)?;
        Ok(Some((
            item_id,
            hash,
            String::from_utf8_lossy(&bytes).into_owned(),
        )))
    }

    fn prefetch_latest_active_plain_blob(
        &self,
        rec: &NewClipRecord,
        exact_plain: Option<&str>,
        merge_window_ms: i64,
    ) -> Result<Option<(i64, String, String)>, StorageError> {
        if exact_plain.is_none()
            || merge_window_ms <= 0
            || !matches!(rec.kind, ClipKind::Text | ClipKind::RichText)
        {
            return Ok(None);
        }
        let candidate: Option<(i64, String)> = {
            let conn = self.lock_conn()?;
            let latest: Option<(i64, Option<String>, i64)> = conn
                .query_row(
                    "SELECT id, source_app_name, updated_at
                     FROM clip_items
                     WHERE lifecycle_state = 'active' AND kind IN ('text', 'rich_text')
                     ORDER BY updated_at DESC, id DESC
                     LIMIT 1",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()
                .map_err(|err| {
                    StorageError::database(format!("prefetch recent text lookup failed: {err}"))
                })?;
            match latest {
                Some((id, source_app, updated_at_ms))
                    if rec.timestamp_ms >= updated_at_ms
                        && rec.timestamp_ms.saturating_sub(updated_at_ms) <= merge_window_ms
                        && source_apps_compatible(
                            source_app.as_deref(),
                            rec.source_app_name.as_deref(),
                        ) =>
                {
                    let blob_hash: Option<String> = conn
                        .query_row(
                            "SELECT blob_hash
                             FROM item_formats
                             WHERE item_id = ?1 AND tier = 'canonical' AND format_name = ?2
                               AND inline_data IS NULL AND blob_hash IS NOT NULL
                             LIMIT 1",
                            params![id, CANONICAL_MIME_TEXT_PLAIN],
                            |r| r.get(0),
                        )
                        .optional()
                        .map_err(|err| {
                            StorageError::database(format!(
                                "prefetch canonical text/plain blob_hash: {err}"
                            ))
                        })?;
                    blob_hash.map(|hash| (id, hash))
                }
                _ => None,
            }
        };
        let Some((id, hash)) = candidate else {
            return Ok(None);
        };
        let bytes = self.blobs().get_bytes(&hash)?;
        Ok(Some((
            id,
            hash,
            String::from_utf8_lossy(&bytes).into_owned(),
        )))
    }

    fn try_merge_recent_same_plain_tx(
        &self,
        tx: &Transaction<'_>,
        input: PlainMergeInput<'_>,
        stale: &mut BTreeSet<String>,
    ) -> Result<Option<i64>, StorageError> {
        let PlainMergeInput {
            rec,
            effective_formats,
            exact_plain,
            merge_window_ms,
            promote_duplicate,
            hlc,
            prefetched_plain,
        } = input;
        let Some(incoming_plain) = exact_plain else {
            return Ok(None);
        };
        if merge_window_ms <= 0 || !matches!(rec.kind, ClipKind::Text | ClipKind::RichText) {
            return Ok(None);
        }

        let latest: Option<RecentActiveTextRow> = tx
            .query_row(
                "SELECT id, COALESCE(sync_uuid, ''), kind, source_app_name, updated_at
                 FROM clip_items
                 WHERE lifecycle_state = 'active' AND kind IN ('text', 'rich_text')
                 ORDER BY updated_at DESC, id DESC
                 LIMIT 1",
                [],
                map_recent_active_text_row,
            )
            .optional()
            .map_err(|err| StorageError::database(format!("recent text lookup failed: {err}")))?;

        let Some(prev) = latest else {
            return Ok(None);
        };

        if rec.timestamp_ms < prev.updated_at_ms
            || rec.timestamp_ms.saturating_sub(prev.updated_at_ms) > merge_window_ms
        {
            return Ok(None);
        }

        if !source_apps_compatible(
            prev.source_app_name.as_deref(),
            rec.source_app_name.as_deref(),
        ) {
            return Ok(None);
        }

        let Some(prev_plain) = self.load_exact_untrimmed_plain_tx(tx, &prev, prefetched_plain)?
        else {
            return Ok(None);
        };
        // Byte-exact comparison without `.trim()` so leading/trailing code indentation is sacred.
        if prev_plain != incoming_plain {
            return Ok(None);
        }

        apply_progressive_plain_merge_tx(
            tx,
            &prev,
            rec,
            effective_formats,
            hlc,
            stale,
            MergePolicy {
                count_reuse: false,
                promote_duplicate,
            },
        )?;
        Ok(Some(prev.id))
    }

    fn load_exact_untrimmed_plain_tx(
        &self,
        tx: &Transaction<'_>,
        prev: &RecentActiveTextRow,
        prefetched_plain: Option<&(i64, String, String)>,
    ) -> Result<Option<String>, StorageError> {
        match prev.kind {
            ClipKind::Text | ClipKind::RichText => {
                self.load_canonical_plain_format_tx(tx, prev.id, prefetched_plain)
            }
            ClipKind::Image | ClipKind::Files => Ok(None),
        }
    }

    fn load_canonical_plain_format_tx(
        &self,
        tx: &Transaction<'_>,
        item_id: i64,
        prefetched_plain: Option<&(i64, String, String)>,
    ) -> Result<Option<String>, StorageError> {
        let fmt_row: Option<(Option<Vec<u8>>, Option<String>)> = tx
            .query_row(
                "SELECT inline_data, blob_hash
                 FROM item_formats
                 WHERE item_id = ?1 AND tier = 'canonical' AND format_name = ?2
                 LIMIT 1",
                params![item_id, CANONICAL_MIME_TEXT_PLAIN],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(|err| {
                StorageError::database(format!("read canonical text/plain format: {err}"))
            })?;

        let Some((inline_opt, blob_opt)) = fmt_row else {
            return Ok(None);
        };
        if let Some(bytes) = inline_opt {
            return Ok(Some(String::from_utf8_lossy(&bytes).into_owned()));
        }
        if let Some(hash) = blob_opt
            && let Some((prefetched_id, prefetched_hash, plain)) = prefetched_plain
            && *prefetched_id == item_id
            && *prefetched_hash == hash
        {
            return Ok(Some(plain.clone()));
        }
        Ok(None)
    }
}

fn map_recent_active_text_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<RecentActiveTextRow> {
    let kind_raw: String = row.get(2)?;
    Ok(RecentActiveTextRow {
        id: row.get(0)?,
        cur_uuid: row.get(1)?,
        kind: ClipKind::parse(&kind_raw).unwrap_or(ClipKind::Text),
        source_app_name: row.get(3)?,
        updated_at_ms: row.get(4)?,
    })
}

fn ensure_sync_uuid(cur_uuid: String, now_ms: i64) -> String {
    if cur_uuid.is_empty() {
        UuidV7::generate(now_ms).to_string()
    } else {
        cur_uuid
    }
}

fn append_upsert_oplog_tx(
    tx: &Transaction<'_>,
    sync_uuid: &str,
    hlc: &str,
    rec: &NewClipRecord,
) -> Result<(), StorageError> {
    let oplog_payload = json!({
        "content_hash": rec.content_hash,
        "kind": rec.kind.as_str(),
    })
    .to_string();
    append_sync_oplog_tx(
        tx,
        sync_uuid,
        SyncOpKind::Upsert,
        hlc,
        &oplog_payload,
        rec.timestamp_ms,
    )
}

struct MergePolicy {
    count_reuse: bool,
    promote_duplicate: bool,
}

fn apply_progressive_plain_merge_tx(
    tx: &Transaction<'_>,
    prev: &RecentActiveTextRow,
    rec: &NewClipRecord,
    effective_formats: &[NewFormatRecord],
    hlc: &str,
    stale: &mut BTreeSet<String>,
    policy: MergePolicy,
) -> Result<(), StorageError> {
    let sync_uuid = ensure_sync_uuid(prev.cur_uuid.clone(), rec.timestamp_ms);
    // Coalescing formats and recording a reuse must not implicitly reorder the timeline.
    let ordered_at = if policy.promote_duplicate {
        rec.timestamp_ms
    } else {
        prev.updated_at_ms
    };

    if prev.kind == ClipKind::Text && rec.kind == ClipKind::RichText {
        // Release any non-active row holding `rec.content_hash` so the UNIQUE constraint on
        // `clip_items.content_hash` never collides when upgrading `prev.id` to `RichText`.
        let non_active_conflict: Option<(i64, String, String)> = tx
            .query_row(
                "SELECT id, COALESCE(sync_uuid, ''), lifecycle_state
                 FROM clip_items
                 WHERE content_hash = ?1 AND id != ?2 AND lifecycle_state != 'active'",
                params![rec.content_hash, prev.id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()
            .map_err(|err| {
                StorageError::database(format!("check non-active hash conflict: {err}"))
            })?;
        if let Some((conflict_id, conflict_uuid, conflict_state)) = non_active_conflict {
            if conflict_state == "pending_eviction" {
                let resolved_uuid = ensure_sync_uuid(conflict_uuid, rec.timestamp_ms);
                for h in tombstone_item_tx(tx, conflict_id, &resolved_uuid, hlc, rec.timestamp_ms)?
                {
                    stale.insert(h);
                }
            }
            let retired_hash = format!("superseded:{conflict_id}:{}", rec.content_hash);
            tx.execute(
                "UPDATE clip_items SET content_hash = ?1 WHERE id = ?2 AND lifecycle_state = 'tombstone'",
                params![retired_hash, conflict_id],
            )
            .map_err(|err| {
                StorageError::database(format!("retire tombstone hash conflict: {err}"))
            })?;
        }

        // Upgrade `Text` -> `RichText` in place while strictly preserving `is_pinned`,
        // `pin_order`, `group_id`, `alias`, `ocr_text`, `derived_text`, and `item_tags`.
        tx.execute(
            "UPDATE clip_items
             SET sync_uuid = ?1,
                 content_hash = ?2,
                 kind = ?3,
                 detected_subtype = ?4,
                 detected_lang = ?5,
                 preview_text = ?6,
                 search_text = ?7,
                 pinyin_index = ?8,
                 meta_json = ?9,
                 source_app_name = COALESCE(source_app_name, ?10),
                 source_app_id = COALESCE(source_app_id, ?11),
                 byte_size = ?12,
                 updated_at = ?13,
                 hlc_clock = ?14
             WHERE id = ?15",
            params![
                sync_uuid,
                rec.content_hash,
                rec.kind.as_str(),
                rec.subtype.as_str(),
                rec.detected_lang,
                rec.preview_text,
                rec.search_text,
                rec.pinyin_index,
                rec.meta_json,
                rec.source_app_name,
                rec.source_app_id,
                rec.byte_size as i64,
                ordered_at,
                hlc,
                prev.id,
            ],
        )
        .map_err(|err| StorageError::database(format!("upgrade Text to RichText failed: {err}")))?;

        merge_missing_item_formats_tx(tx, prev.id, effective_formats)?;
        append_upsert_oplog_tx(tx, &sync_uuid, hlc, rec)?;
    } else {
        // `prev` is already `RichText` (never downgrade back to `Text`!), or both are `Text`:
        // only merge missing `item_formats` and refresh `updated_at` / `hlc_clock` + `sync_oplog`.
        for h in effective_formats
            .iter()
            .filter_map(|f| f.blob_hash.as_ref())
        {
            stale.insert(h.clone());
        }
        let use_delta: i64 = i64::from(policy.count_reuse);
        tx.execute(
            "UPDATE clip_items
             SET sync_uuid = ?1,
                 use_count = use_count + ?2,
                 source_app_name = COALESCE(source_app_name, ?3),
                 source_app_id = COALESCE(source_app_id, ?4),
                 updated_at = ?5,
                 hlc_clock = ?6
             WHERE id = ?7",
            params![
                sync_uuid,
                use_delta,
                rec.source_app_name,
                rec.source_app_id,
                ordered_at,
                hlc,
                prev.id,
            ],
        )
        .map_err(|err| {
            StorageError::database(format!("merge formats into RichText failed: {err}"))
        })?;

        merge_missing_item_formats_tx(tx, prev.id, effective_formats)?;
        append_upsert_oplog_tx(tx, &sync_uuid, hlc, rec)?;
    }

    Ok(())
}

#[cfg(test)]
#[path = "history_merge_tests.rs"]
mod tests;
