//! Short-window progressive rich-format merging for multi-step same-plain-text clipboard captures.
//!
//! Many editors, browsers, and spreadsheet applications populate the OS clipboard in two rapid
//! phases within a few hundred milliseconds (for example emitting `Text { plain }` first and
//! following up `40-200ms` later with `RichText { plain, html, rtf }` or additional `NativeRaw`
//! streams, or vice versa). This module merges compatible same-plain captures non-destructively
//! inside a single `IMMEDIATE` SQLite transaction without ever overwriting user metadata
//! (`is_pinned`, `pin_order`, `group_id`, `alias`, `ocr_text`, `derived_text`, or `item_tags`)
//! and without trimming leading or trailing code indentation whitespace.

use std::collections::BTreeSet;

use cbx_model::{
    CANONICAL_MIME_TEXT_PLAIN, ClipItemId, ClipKind, META_KEY_SOURCE_WINDOW_TITLE, StorageError,
    SyncOpKind, UuidV7,
};
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};
use serde_json::{Value, json};

use crate::history_formats::{
    NewFormatRecord, append_sync_oplog_tx, collect_item_format_blob_hashes_tx,
    insert_new_item_formats_tx, merge_missing_item_formats_tx, replace_item_formats_tx,
    resolve_effective_formats,
};
use crate::history_queries::{SUMMARY_SELECT_COLUMNS, SearchCandidate, map_summary_row};
use crate::history_repo::{HistoryStore, NewClipRecord, tombstone_item_tx};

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
    hlc: &'a str,
}
struct RecentActiveTextRow {
    id: i64,
    cur_uuid: String,
    kind: ClipKind,
    payload_inline: Option<String>,
    blob_ref: Option<String>,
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

impl HistoryStore {
    /// Persists an ingested clipboard record inside a single `IMMEDIATE` SQLite transaction,
    /// combining exact `content_hash` deduplication, short-window (`<= merge_window_ms`)
    /// progressive same-plain rich-format merging, tombstone resurrection, and fresh insertion.
    pub fn ingest_record(
        &self,
        rec: &NewClipRecord,
        exact_plain: Option<&str>,
        merge_window_ms: i64,
    ) -> Result<IngestWriteOutcome, StorageError> {
        let effective_formats = resolve_effective_formats(rec);
        let hlc = self.next_hlc_sortable(rec.timestamp_ms);

        let (outcome, stale_blobs) = {
            let mut conn = self.lock_conn()?;
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(|err| StorageError::Database(format!("ingest_record tx failed: {err}")))?;

            let mut stale = BTreeSet::new();

            // 1. Exact active `content_hash` hit: bump `updated_at` and `use_count`, merge missing
            //    `1:N` formats, refresh lightweight source window title metadata when present, and
            //    keep every user attribute untouched.
            let active_exact: Option<(i64, String, String)> = tx
                .query_row(
                    "SELECT id, COALESCE(sync_uuid, ''), COALESCE(meta_json, '{}')
                     FROM clip_items
                     WHERE content_hash = ?1 AND lifecycle_state = 'active'",
                    params![rec.content_hash],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .optional()
                .map_err(|err| {
                    StorageError::Database(format!("active dedup lookup failed: {err}"))
                })?;

            let outcome = if let Some((id, cur_uuid, cur_meta_json)) = active_exact {
                let sync_uuid = ensure_sync_uuid(cur_uuid, rec.timestamp_ms);
                let next_meta_json =
                    merge_source_window_title_meta_json(&cur_meta_json, &rec.meta_json)
                        .unwrap_or(cur_meta_json);
                tx.execute(
                    "UPDATE clip_items
                     SET sync_uuid = ?1,
                         lifecycle_state = 'active',
                         deleted_at = NULL,
                         updated_at = ?2,
                         use_count = use_count + 1,
                         source_app_name = COALESCE(?3, source_app_name),
                         source_app_id = COALESCE(?4, source_app_id),
                         meta_json = ?5,
                         hlc_clock = ?6
                     WHERE id = ?7",
                    params![
                        sync_uuid,
                        rec.timestamp_ms,
                        rec.source_app_name,
                        rec.source_app_id,
                        next_meta_json,
                        hlc,
                        id,
                    ],
                )
                .map_err(|err| StorageError::Database(format!("dedup bump failed: {err}")))?;

                merge_missing_item_formats_tx(&tx, id, &effective_formats)?;
                if let Some(ref unused_blob) = rec.blob_ref {
                    stale.insert(unused_blob.clone());
                }
                append_upsert_oplog_tx(&tx, &sync_uuid, &hlc, rec)?;
                IngestWriteOutcome {
                    id: ClipItemId(id),
                    was_newly_created: false,
                }
            } else if let Some(merged_id) = self.try_merge_recent_same_plain_tx(
                &tx,
                PlainMergeInput {
                    rec,
                    effective_formats: &effective_formats,
                    exact_plain,
                    merge_window_ms,
                    hlc: &hlc,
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
                        StorageError::Database(format!(
                            "pending_eviction dedup lookup failed: {err}"
                        ))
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
                        StorageError::Database(format!("restore pending_eviction hit: {err}"))
                    })?;

                    merge_missing_item_formats_tx(&tx, id, &effective_formats)?;
                    if let Some(ref unused_blob) = rec.blob_ref {
                        stale.insert(unused_blob.clone());
                    }
                    append_upsert_oplog_tx(&tx, &sync_uuid, &hlc, rec)?;
                    IngestWriteOutcome {
                        id: ClipItemId(id),
                        was_newly_created: true,
                    }
                } else {
                    let tomb_row: Option<(i64, String, Option<String>, Option<String>)> = tx
                        .query_row(
                            "SELECT id, COALESCE(sync_uuid, ''), blob_ref, thumb_ref
                         FROM clip_items
                         WHERE content_hash = ?1 AND lifecycle_state = 'tombstone'",
                            params![rec.content_hash],
                            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                        )
                        .optional()
                        .map_err(|err| {
                            StorageError::Database(format!("tombstone dedup lookup failed: {err}"))
                        })?;

                    if let Some((id, cur_uuid, old_blob, old_thumb)) = tomb_row {
                        let sync_uuid = ensure_sync_uuid(cur_uuid, rec.timestamp_ms);
                        for h in old_blob.into_iter().chain(old_thumb) {
                            stale.insert(h);
                        }
                        for h in collect_item_format_blob_hashes_tx(&tx, id)? {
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
                             payload_inline = ?8,
                             blob_ref = ?9,
                             thumb_ref = ?10,
                             meta_json = ?11,
                             source_app_name = ?12,
                             source_app_id = ?13,
                             use_count = 1,
                             byte_size = ?14,
                             updated_at = ?15,
                             hlc_clock = ?16
                         WHERE id = ?17",
                            params![
                                sync_uuid,
                                rec.kind.as_str(),
                                rec.subtype.as_str(),
                                rec.detected_lang,
                                rec.preview_text,
                                rec.search_text,
                                rec.pinyin_index,
                                rec.payload_inline,
                                rec.blob_ref,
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
                        .map_err(|err| {
                            StorageError::Database(format!("resurrect tombstone failed: {err}"))
                        })?;

                        replace_item_formats_tx(&tx, id, &effective_formats)?;
                        append_upsert_oplog_tx(&tx, &sync_uuid, &hlc, rec)?;
                        IngestWriteOutcome {
                            id: ClipItemId(id),
                            was_newly_created: true,
                        }
                    } else {
                        let sync_uuid = UuidV7::generate(rec.timestamp_ms).to_string();
                        tx.execute(
                            "INSERT INTO clip_items (
                            content_hash, kind, detected_subtype, detected_lang,
                            preview_text, search_text, pinyin_index,
                            payload_inline, blob_ref, thumb_ref, meta_json,
                            source_app_name, source_app_id, byte_size, created_at, updated_at,
                            sync_uuid, lifecycle_state, hlc_clock
                        ) VALUES (
                            ?1, ?2, ?3, ?4,
                            ?5, ?6, ?7,
                            ?8, ?9, ?10, ?11,
                            ?12, ?13, ?14, ?15, ?15,
                            ?16, 'active', ?17
                        )",
                            params![
                                rec.content_hash,
                                rec.kind.as_str(),
                                rec.subtype.as_str(),
                                rec.detected_lang,
                                rec.preview_text,
                                rec.search_text,
                                rec.pinyin_index,
                                rec.payload_inline,
                                rec.blob_ref,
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
                        .map_err(|err| {
                            StorageError::Database(format!("insert clip item failed: {err}"))
                        })?;

                        let id = tx.last_insert_rowid();
                        insert_new_item_formats_tx(&tx, id, &effective_formats)?;
                        append_upsert_oplog_tx(&tx, &sync_uuid, &hlc, rec)?;
                        IngestWriteOutcome {
                            id: ClipItemId(id),
                            was_newly_created: true,
                        }
                    }
                }
            };

            tx.commit()
                .map_err(|err| StorageError::Database(format!("ingest_record commit: {err}")))?;
            (outcome, stale)
        };

        for candidate in stale_blobs {
            self.gc_blob_if_unreferenced(&candidate)?;
        }

        Ok(outcome)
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
    ) -> Result<bool, StorageError> {
        if !matches!(rec.kind, ClipKind::Text | ClipKind::RichText) {
            return Ok(false);
        }
        let effective_formats = resolve_effective_formats(rec);
        let hlc = self.next_hlc_sortable(rec.timestamp_ms);

        let (merged, stale_blobs) = {
            let mut conn = self.lock_conn()?;
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(|err| {
                    StorageError::Database(format!("merge_into_active_item tx failed: {err}"))
                })?;

            let row: Option<RecentActiveTextRow> = tx
                .query_row(
                    "SELECT id, COALESCE(sync_uuid, ''), kind, payload_inline, blob_ref,
                            source_app_name, updated_at
                     FROM clip_items
                     WHERE id = ?1 AND lifecycle_state = 'active' AND kind IN ('text', 'rich_text')",
                    params![target_id.0],
                    map_recent_active_text_row,
                )
                .optional()
                .map_err(|err| {
                    StorageError::Database(format!("merge_into_active_item lookup: {err}"))
                })?;

            let Some(prev) = row else {
                return Ok(false);
            };
            let Some(prev_plain) = self.load_exact_untrimmed_plain_tx(&tx, &prev)? else {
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
                true,
            )?;

            tx.commit().map_err(|err| {
                StorageError::Database(format!("merge_into_active_item commit: {err}"))
            })?;
            (true, stale)
        };

        for candidate in stale_blobs {
            self.gc_blob_if_unreferenced(&candidate)?;
        }

        Ok(merged)
    }

    /// Loads a single active [`SearchCandidate`] by `id` without reading cold `payload_inline`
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
        .map_err(|err| StorageError::Database(format!("load_hot_candidate_by_id failed: {err}")))?
        .ok_or_else(|| StorageError::NotFound(id.to_string()))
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
            hlc,
        } = input;
        let Some(incoming_plain) = exact_plain else {
            return Ok(None);
        };
        if merge_window_ms <= 0 || !matches!(rec.kind, ClipKind::Text | ClipKind::RichText) {
            return Ok(None);
        }

        let latest: Option<RecentActiveTextRow> = tx
            .query_row(
                "SELECT id, COALESCE(sync_uuid, ''), kind, payload_inline, blob_ref,
                        source_app_name, updated_at
                 FROM clip_items
                 WHERE lifecycle_state = 'active' AND kind IN ('text', 'rich_text')
                 ORDER BY updated_at DESC, id DESC
                 LIMIT 1",
                [],
                map_recent_active_text_row,
            )
            .optional()
            .map_err(|err| StorageError::Database(format!("recent text lookup failed: {err}")))?;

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

        let Some(prev_plain) = self.load_exact_untrimmed_plain_tx(tx, &prev)? else {
            return Ok(None);
        };
        // Byte-exact comparison without `.trim()` so leading/trailing code indentation is sacred.
        if prev_plain != incoming_plain {
            return Ok(None);
        }

        apply_progressive_plain_merge_tx(tx, &prev, rec, effective_formats, hlc, stale, false)?;
        Ok(Some(prev.id))
    }

    fn load_exact_untrimmed_plain_tx(
        &self,
        tx: &Transaction<'_>,
        prev: &RecentActiveTextRow,
    ) -> Result<Option<String>, StorageError> {
        match prev.kind {
            ClipKind::Text => {
                if let Some(ref inline) = prev.payload_inline {
                    return Ok(Some(inline.clone()));
                }
                if let Some(ref hash) = prev.blob_ref {
                    let bytes = self.blobs().get_bytes(hash)?;
                    return Ok(Some(String::from_utf8_lossy(&bytes).into_owned()));
                }
                self.load_canonical_plain_format_tx(tx, prev.id)
            }
            ClipKind::RichText => {
                if let Some(plain_fmt) = self.load_canonical_plain_format_tx(tx, prev.id)? {
                    return Ok(Some(plain_fmt));
                }
                let raw_json_opt = if let Some(ref inline) = prev.payload_inline {
                    Some(inline.clone())
                } else if let Some(ref hash) = prev.blob_ref {
                    let bytes = self.blobs().get_bytes(hash)?;
                    Some(String::from_utf8_lossy(&bytes).into_owned())
                } else {
                    None
                };
                if let Some(raw_json) = raw_json_opt
                    && let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw_json)
                    && let Some(plain) = val.get("plain").and_then(serde_json::Value::as_str)
                {
                    return Ok(Some(plain.to_owned()));
                }
                Ok(None)
            }
            ClipKind::Image | ClipKind::Files => Ok(None),
        }
    }

    fn load_canonical_plain_format_tx(
        &self,
        tx: &Transaction<'_>,
        item_id: i64,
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
                StorageError::Database(format!("read canonical text/plain format: {err}"))
            })?;

        let Some((inline_opt, blob_opt)) = fmt_row else {
            return Ok(None);
        };
        if let Some(bytes) = inline_opt {
            return Ok(Some(String::from_utf8_lossy(&bytes).into_owned()));
        }
        if let Some(hash) = blob_opt {
            let bytes = self.blobs().get_bytes(&hash)?;
            return Ok(Some(String::from_utf8_lossy(&bytes).into_owned()));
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
        payload_inline: row.get(3)?,
        blob_ref: row.get(4)?,
        source_app_name: row.get(5)?,
        updated_at_ms: row.get(6)?,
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

fn apply_progressive_plain_merge_tx(
    tx: &Transaction<'_>,
    prev: &RecentActiveTextRow,
    rec: &NewClipRecord,
    effective_formats: &[NewFormatRecord],
    hlc: &str,
    stale: &mut BTreeSet<String>,
    bump_use_count_on_keep: bool,
) -> Result<(), StorageError> {
    let sync_uuid = ensure_sync_uuid(prev.cur_uuid.clone(), rec.timestamp_ms);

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
                StorageError::Database(format!("check non-active hash conflict: {err}"))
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
                StorageError::Database(format!("retire tombstone hash conflict: {err}"))
            })?;
        }

        if let Some(ref old_blob) = prev.blob_ref
            && prev.blob_ref.as_deref() != rec.blob_ref.as_deref()
        {
            stale.insert(old_blob.clone());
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
                 payload_inline = ?9,
                 blob_ref = ?10,
                 meta_json = ?11,
                 source_app_name = COALESCE(source_app_name, ?12),
                 source_app_id = COALESCE(source_app_id, ?13),
                 byte_size = ?14,
                 updated_at = ?15,
                 hlc_clock = ?16
             WHERE id = ?17",
            params![
                sync_uuid,
                rec.content_hash,
                rec.kind.as_str(),
                rec.subtype.as_str(),
                rec.detected_lang,
                rec.preview_text,
                rec.search_text,
                rec.pinyin_index,
                rec.payload_inline,
                rec.blob_ref,
                rec.meta_json,
                rec.source_app_name,
                rec.source_app_id,
                rec.byte_size as i64,
                rec.timestamp_ms,
                hlc,
                prev.id,
            ],
        )
        .map_err(|err| StorageError::Database(format!("upgrade Text to RichText failed: {err}")))?;

        merge_missing_item_formats_tx(tx, prev.id, effective_formats)?;
        append_upsert_oplog_tx(tx, &sync_uuid, hlc, rec)?;
    } else {
        // `prev` is already `RichText` (never downgrade back to `Text`!), or both are `Text`:
        // only merge missing `item_formats` and refresh `updated_at` / `hlc_clock` + `sync_oplog`.
        if let Some(ref unused_blob) = rec.blob_ref {
            stale.insert(unused_blob.clone());
        }
        let use_delta: i64 = i64::from(bump_use_count_on_keep);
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
                rec.timestamp_ms,
                hlc,
                prev.id,
            ],
        )
        .map_err(|err| {
            StorageError::Database(format!("merge formats into RichText failed: {err}"))
        })?;

        merge_missing_item_formats_tx(tx, prev.id, effective_formats)?;
        append_upsert_oplog_tx(tx, &sync_uuid, hlc, rec)?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    use cbx_model::{
        BlobStorePort, CANONICAL_MIME_TEXT_HTML, CANONICAL_MIME_TEXT_RTF, ClipboardPayload, OsKind,
        SmartSubtype,
    };
    use proptest::collection::vec as prop_vec;
    use proptest::prelude::any;
    use proptest::test_runner::{Config, TestCaseError, TestRunner};

    use super::*;
    use crate::crypto::{BlobStore, sha256_hex};

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    struct TempDirGuard {
        path: PathBuf,
    }

    impl TempDirGuard {
        fn new(label: &str) -> Result<Self, std::io::Error> {
            let path = std::env::temp_dir().join(format!(
                "cbx_hist_merge_{label}_{}_{}",
                std::process::id(),
                rand::random::<u64>()
            ));
            std::fs::create_dir_all(&path)?;
            Ok(Self { path })
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    fn make_plain_rec(plain: &str, app: Option<&str>, ts: i64) -> NewClipRecord {
        NewClipRecord {
            content_hash: sha256_hex(plain.as_bytes()),
            kind: ClipKind::Text,
            subtype: SmartSubtype::Code,
            detected_lang: Some("rust".to_owned()),
            preview_text: plain.trim().to_owned(),
            search_text: plain.to_owned(),
            pinyin_index: String::new(),
            payload_inline: Some(plain.to_owned()),
            blob_ref: None,
            thumb_ref: None,
            meta_json: json!({ "chars": plain.chars().count() }).to_string(),
            source_app_name: app.map(str::to_owned),
            source_app_id: None,
            byte_size: plain.len() as u64,
            timestamp_ms: ts,
            formats: vec![NewFormatRecord::canonical_inline(
                CANONICAL_MIME_TEXT_PLAIN,
                plain.as_bytes().to_vec(),
            )],
        }
    }

    fn make_rich_rec(
        plain: &str,
        html: Option<&str>,
        rtf: Option<&str>,
        native: Vec<NewFormatRecord>,
        app: Option<&str>,
        ts: i64,
    ) -> NewClipRecord {
        let serialized = json!({ "plain": plain, "html": html, "rtf": rtf }).to_string();
        let mut formats = vec![NewFormatRecord::canonical_inline(
            CANONICAL_MIME_TEXT_PLAIN,
            plain.as_bytes().to_vec(),
        )];
        if let Some(h) = html {
            formats.push(NewFormatRecord::canonical_inline(
                CANONICAL_MIME_TEXT_HTML,
                h.as_bytes().to_vec(),
            ));
        }
        if let Some(r) = rtf {
            formats.push(NewFormatRecord::canonical_inline(
                CANONICAL_MIME_TEXT_RTF,
                r.as_bytes().to_vec(),
            ));
        }
        formats.extend(native);

        NewClipRecord {
            content_hash: sha256_hex(serialized.as_bytes()),
            kind: ClipKind::RichText,
            subtype: SmartSubtype::Code,
            detected_lang: Some("rust".to_owned()),
            preview_text: plain.trim().to_owned(),
            search_text: plain.to_owned(),
            pinyin_index: String::new(),
            payload_inline: Some(serialized.clone()),
            blob_ref: None,
            thumb_ref: None,
            meta_json: json!({ "has_html": html.is_some(), "has_rtf": rtf.is_some() }).to_string(),
            source_app_name: app.map(str::to_owned),
            source_app_id: None,
            byte_size: serialized.len() as u64,
            timestamp_ms: ts,
            formats,
        }
    }

    #[test]
    fn counterexample_progressive_text_to_richtext_preserves_all_user_attributes_and_whitespace()
    -> TestResult {
        let dir = TempDirGuard::new("upgrade_preserve_attrs")?;
        let blobs: Arc<dyn BlobStorePort> = Arc::new(BlobStore::new(dir.path().join("blobs"))?);
        let store = HistoryStore::open(&dir.path().join("history.db"), blobs)?;

        let indented_code = "    fn compute() -> i32 {\n        42\n    }\n";
        let mut step1 = make_plain_rec(indented_code, Some("Code.exe"), 1_000);
        step1.formats.push(NewFormatRecord::native_inline(
            OsKind::Windows,
            "Editor.SyntaxTokens",
            vec![0x11, 0x22],
        ));

        let out1 = store.ingest_record(&step1, Some(indented_code), SAME_PLAIN_MERGE_WINDOW_MS)?;
        assert!(out1.was_newly_created);
        let id = out1.id;

        // Attach every user-managed attribute before step 2 arrives.
        let gid = store.create_group("Snippets", 1_010)?;
        store.toggle_pin(id)?;
        let pin_slot = store.pin_item(id)?;
        store.assign_group(id, Some(gid))?;
        store.update_alias(id, "core helper")?;
        store.update_ocr_text(id, "ocr-marker")?;
        store.set_derived_text(id, Some("derived-override"), 1_020)?;
        store.add_item_tag(id, "rust", 1_025)?;
        store.add_item_tag(id, "critical", 1_026)?;

        let oplog_before = store.list_sync_oplog_since(0, 100)?.len();

        // Step 2 arrives 80ms after step 1 from case-differing same app (`code.exe`) with HTML + Biff12.
        let step2 = make_rich_rec(
            indented_code,
            Some("<pre><code>    fn compute() -&gt; i32</code></pre>"),
            Some("{\\rtf1\\ansi fn compute}"),
            vec![NewFormatRecord::native_inline(
                OsKind::Windows,
                "ClipboardX.Biff12",
                vec![0xB1, 0xFF],
            )],
            Some("code.exe"),
            1_080,
        );
        let out2 = store.ingest_record(&step2, Some(indented_code), SAME_PLAIN_MERGE_WINDOW_MS)?;
        assert_eq!(out2.id, id);
        assert!(!out2.was_newly_created);
        assert_eq!(store.total_count()?, 1);

        let merged = store.get_item(id)?;
        assert_eq!(merged.summary.kind, ClipKind::RichText);
        assert!(merged.summary.is_pinned);
        assert_eq!(merged.summary.pin_order, Some(pin_slot));
        assert_eq!(merged.summary.group_id, Some(gid));
        assert_eq!(merged.summary.alias, "core helper");
        assert_eq!(merged.summary.ocr_text, "ocr-marker");
        assert_eq!(
            merged.summary.derived_text.as_deref(),
            Some("derived-override")
        );
        assert_eq!(
            merged.summary.tags,
            vec!["critical".to_owned(), "rust".to_owned()]
        );
        assert_eq!(merged.summary.updated_at_ms, 1_080);

        // Clear `derived_text` so `load_write_batch` reconstructs the underlying merged RichText + NativeRaw.
        store.set_derived_text(id, None, 1_090)?;
        let batch = store.load_write_batch(id, false, Some(OsKind::Windows))?;
        assert_eq!(
            batch.primary,
            ClipboardPayload::RichText {
                plain: indented_code.to_owned(),
                html: Some("<pre><code>    fn compute() -&gt; i32</code></pre>".to_owned()),
                rtf: Some("{\\rtf1\\ansi fn compute}".to_owned()),
            }
        );
        assert_eq!(batch.native_formats.len(), 2);

        let oplogs = store.list_sync_oplog_since(0, 100)?;
        assert!(oplogs.len() > oplog_before);

        Ok(())
    }

    #[test]
    fn counterexample_richtext_followed_by_same_plain_text_never_downgrades_and_respects_boundaries()
    -> TestResult {
        let dir = TempDirGuard::new("no_downgrade_and_boundaries")?;
        let blobs: Arc<dyn BlobStorePort> = Arc::new(BlobStore::new(dir.path().join("blobs"))?);
        let store = HistoryStore::open(&dir.path().join("history.db"), blobs)?;

        let raw_plain = "  SELECT * FROM items;  ";
        let rich_first = make_rich_rec(
            raw_plain,
            Some("<b>SELECT * FROM items;</b>"),
            None,
            Vec::new(),
            Some("Browser"),
            2_000,
        );
        let out1 = store.ingest_record(&rich_first, Some(raw_plain), SAME_PLAIN_MERGE_WINDOW_MS)?;
        assert!(out1.was_newly_created);

        // 1. Follow-up plain `Text` with `None` source app within 120ms must NOT downgrade `RichText`.
        let mut plain_second = make_plain_rec(raw_plain, None, 2_120);
        plain_second.formats.push(NewFormatRecord::native_inline(
            OsKind::Windows,
            "Custom.Extra",
            vec![0x77],
        ));
        let out2 =
            store.ingest_record(&plain_second, Some(raw_plain), SAME_PLAIN_MERGE_WINDOW_MS)?;
        assert_eq!(out2.id, out1.id);
        assert!(!out2.was_newly_created);

        // 2. Follow-up `RichText` adding RTF within 200ms merges RTF alongside existing HTML.
        let rtf_third = make_rich_rec(
            raw_plain,
            None,
            Some("{\\rtf1 SELECT}"),
            Vec::new(),
            Some("browser"),
            2_200,
        );
        let out3 = store.ingest_record(&rtf_third, Some(raw_plain), SAME_PLAIN_MERGE_WINDOW_MS)?;
        assert_eq!(out3.id, out1.id);
        assert!(!out3.was_newly_created);

        let item = store.get_item(out1.id)?;
        assert_eq!(item.summary.kind, ClipKind::RichText);
        let batch = store.load_write_batch(out1.id, false, Some(OsKind::Windows))?;
        assert_eq!(
            batch.primary,
            ClipboardPayload::RichText {
                plain: raw_plain.to_owned(),
                html: Some("<b>SELECT * FROM items;</b>".to_owned()),
                rtf: Some("{\\rtf1 SELECT}".to_owned()),
            }
        );
        assert_eq!(batch.native_formats.len(), 1);

        // 3. Trimmed variant (`"SELECT * FROM items;"`) differs in whitespace and MUST NOT merge!
        let trimmed_plain = raw_plain.trim();
        let trimmed_rec = make_plain_rec(trimmed_plain, Some("Browser"), 2_250);
        let out_trimmed = store.ingest_record(
            &trimmed_rec,
            Some(trimmed_plain),
            SAME_PLAIN_MERGE_WINDOW_MS,
        )?;
        assert!(out_trimmed.was_newly_created);
        assert_ne!(out_trimmed.id, out1.id);

        // 4. Different source app (`"Terminal"` vs `"Browser"`) MUST NOT merge!
        let diff_app_plain = "unique-cross-app-line";
        let app_a = store.ingest_record(
            &make_plain_rec(diff_app_plain, Some("Browser"), 3_000),
            Some(diff_app_plain),
            SAME_PLAIN_MERGE_WINDOW_MS,
        )?;
        let app_b = store.ingest_record(
            &make_rich_rec(
                diff_app_plain,
                Some("<i>x</i>"),
                None,
                Vec::new(),
                Some("Terminal"),
                3_050,
            ),
            Some(diff_app_plain),
            SAME_PLAIN_MERGE_WINDOW_MS,
        )?;
        assert!(app_b.was_newly_created);
        assert_ne!(app_a.id, app_b.id);

        // 5. Capture outside 650ms window (`3_050 + 651 = 3_701`) MUST NOT merge into `app_b`!
        let late_plain = "window-expiry-line";
        let early = store.ingest_record(
            &make_plain_rec(late_plain, Some("Editor"), 4_000),
            Some(late_plain),
            SAME_PLAIN_MERGE_WINDOW_MS,
        )?;
        let expired = store.ingest_record(
            &make_rich_rec(
                late_plain,
                Some("<em>late</em>"),
                None,
                Vec::new(),
                Some("Editor"),
                4_651,
            ),
            Some(late_plain),
            SAME_PLAIN_MERGE_WINDOW_MS,
        )?;
        assert!(expired.was_newly_created);
        assert_ne!(early.id, expired.id);

        Ok(())
    }

    #[test]
    fn proptest_progressive_plain_merge_never_clobbers_user_metadata_or_downgrades_richtext()
    -> TestResult {
        let mut cfg = Config::with_cases(32);
        cfg.failure_persistence = None;
        let mut runner = TestRunner::new(cfg);

        // Tuple: (order_mode, lead_spaces, trail_spaces, delta_ms_raw, attr_mask, app_mode)
        let strategy = prop_vec(
            (any::<u8>(), 0u8..5, 0u8..5, 0u16..900, any::<u8>(), 0u8..4),
            8..20,
        );

        runner
            .run(&strategy, |cases| {
                let dir = TempDirGuard::new("prop_merge")
                    .map_err(|e| TestCaseError::fail(e.to_string()))?;
                let blobs: Arc<dyn BlobStorePort> = Arc::new(
                    BlobStore::new(dir.path().join("blobs"))
                        .map_err(|e| TestCaseError::fail(e.to_string()))?,
                );
                let store = HistoryStore::open(&dir.path().join("history.db"), blobs)
                    .map_err(|e| TestCaseError::fail(e.to_string()))?;
                let gid = store
                    .create_group("PropGroup", 100)
                    .map_err(|e| TestCaseError::fail(e.to_string()))?;

                let mut clock = 10_000i64;
                for (idx, (order_mode, lead_sp, trail_sp, delta_raw, attr_mask, app_mode)) in
                    cases.into_iter().enumerate()
                {
                    clock += 2_000;
                    let plain = format!(
                        "{}payload_body_{idx}{}",
                        " ".repeat(usize::from(lead_sp)),
                        "\t".repeat(usize::from(trail_sp))
                    );
                    let (app1, app2) = match app_mode {
                        0 => (Some("VSCode"), Some("vscode")),
                        1 => (Some("VSCode"), None),
                        2 => (None, Some("VSCode")),
                        _ => (Some("VSCode"), Some("Alacritty")),
                    };

                    let first_is_text = order_mode.is_multiple_of(2);
                    let rec1 = if first_is_text {
                        make_plain_rec(&plain, app1, clock)
                    } else {
                        make_rich_rec(&plain, Some("<b>rich</b>"), None, Vec::new(), app1, clock)
                    };

                    let out1 = store
                        .ingest_record(&rec1, Some(&plain), SAME_PLAIN_MERGE_WINDOW_MS)
                        .map_err(|e| TestCaseError::fail(e.to_string()))?;
                    let id1 = out1.id;

                    let want_fav = (attr_mask & 1) != 0;
                    let want_top_pin = (attr_mask & 2) != 0;
                    let want_group = (attr_mask & 4) != 0;
                    let want_alias = (attr_mask & 8) != 0;
                    let want_derived = (attr_mask & 16) != 0;
                    let want_tag = (attr_mask & 32) != 0;

                    if want_fav {
                        store
                            .toggle_pin(id1)
                            .map_err(|e| TestCaseError::fail(e.to_string()))?;
                    }
                    if want_top_pin {
                        store
                            .pin_item(id1)
                            .map_err(|e| TestCaseError::fail(e.to_string()))?;
                    }
                    if want_group {
                        store
                            .assign_group(id1, Some(gid))
                            .map_err(|e| TestCaseError::fail(e.to_string()))?;
                    }
                    if want_alias {
                        store
                            .update_alias(id1, "prop-alias")
                            .map_err(|e| TestCaseError::fail(e.to_string()))?;
                    }
                    if want_derived {
                        store
                            .set_derived_text(id1, Some("prop-derived"), clock + 1)
                            .map_err(|e| TestCaseError::fail(e.to_string()))?;
                    }
                    if want_tag {
                        store
                            .add_item_tag(id1, "prop-tag", clock + 2)
                            .map_err(|e| TestCaseError::fail(e.to_string()))?;
                    }

                    let delta = i64::from(delta_raw);
                    let ts2 = clock + delta;
                    let rec2 = if first_is_text {
                        make_rich_rec(&plain, Some("<b>rich</b>"), None, Vec::new(), app2, ts2)
                    } else {
                        make_plain_rec(&plain, app2, ts2)
                    };

                    let out2 = store
                        .ingest_record(&rec2, Some(&plain), SAME_PLAIN_MERGE_WINDOW_MS)
                        .map_err(|e| TestCaseError::fail(e.to_string()))?;

                    let should_merge =
                        delta <= SAME_PLAIN_MERGE_WINDOW_MS && source_apps_compatible(app1, app2);
                    if should_merge {
                        if out2.id != id1 || out2.was_newly_created {
                            return Err(TestCaseError::fail(format!(
                                "expected merge into {id1:?} at delta={delta}ms, got {out2:?}"
                            )));
                        }
                    } else if out2.id == id1 || !out2.was_newly_created {
                        return Err(TestCaseError::fail(format!(
                            "expected distinct item at delta={delta}ms apps=({app1:?},{app2:?}), got {out2:?}"
                        )));
                    }

                    let after = store
                        .get_item(id1)
                        .map_err(|e| TestCaseError::fail(e.to_string()))?;
                    if should_merge && after.summary.kind != ClipKind::RichText {
                        return Err(TestCaseError::fail(
                            "merged item must be RichText without ever downgrading to Text"
                                .to_owned(),
                        ));
                    }
                    if after.summary.is_pinned != want_fav
                        || after.summary.pin_order.is_some() != want_top_pin
                        || after.summary.group_id != want_group.then_some(gid)
                        || after.summary.alias != (if want_alias { "prop-alias" } else { "" })
                        || after.summary.derived_text.as_deref()
                            != want_derived.then_some("prop-derived")
                        || after.summary.tags
                            != (if want_tag {
                                vec!["prop-tag".to_owned()]
                            } else {
                                Vec::new()
                            })
                    {
                        return Err(TestCaseError::fail(format!(
                            "user metadata clobbered on {id1:?}: summary={:?}",
                            after.summary
                        )));
                    }
                }
                Ok(())
            })
            .map_err(|e| std::io::Error::other(e.to_string()))?;

        Ok(())
    }

    #[test]
    fn counterexample_dedup_refreshes_source_window_title_without_losing_existing_meta()
    -> TestResult {
        let dir = TempDirGuard::new("dedup_source_title")?;
        let blobs: Arc<dyn BlobStorePort> = Arc::new(BlobStore::new(dir.path().join("blobs"))?);
        let store = HistoryStore::open(&dir.path().join("history.db"), blobs)?;

        let mut rec1 = make_plain_rec("shared snippet", Some("Chrome"), 1_000);
        rec1.meta_json = json!({
            "chars": 14,
            "lines": 1,
            META_KEY_SOURCE_WINDOW_TITLE: "Page A"
        })
        .to_string();
        let out1 =
            store.ingest_record(&rec1, Some("shared snippet"), SAME_PLAIN_MERGE_WINDOW_MS)?;

        // Re-copying the exact same snippet from Page B refreshes `source_window_title` while
        // keeping `chars` and `lines` intact.
        let mut rec2 = make_plain_rec("shared snippet", Some("Chrome"), 5_000);
        rec2.meta_json = json!({
            "chars": 14,
            "lines": 1,
            META_KEY_SOURCE_WINDOW_TITLE: "Page B"
        })
        .to_string();
        let out2 =
            store.ingest_record(&rec2, Some("shared snippet"), SAME_PLAIN_MERGE_WINDOW_MS)?;
        assert_eq!(out2.id, out1.id);
        assert!(!out2.was_newly_created);

        let item_after_b = store.get_item(out1.id)?;
        let meta_b: Value = serde_json::from_str(&item_after_b.summary.meta_json)?;
        assert_eq!(meta_b[META_KEY_SOURCE_WINDOW_TITLE], "Page B");
        assert_eq!(meta_b["chars"], 14);
        assert_eq!(meta_b["lines"], 1);

        // Re-copying from an environment without window title (e.g. Wayland) keeps Page B intact.
        let mut rec3 = make_plain_rec("shared snippet", Some("Chrome"), 9_000);
        rec3.meta_json = json!({ "chars": 14, "lines": 1 }).to_string();
        let out3 =
            store.ingest_record(&rec3, Some("shared snippet"), SAME_PLAIN_MERGE_WINDOW_MS)?;
        assert_eq!(out3.id, out1.id);
        let item_after_c = store.get_item(out1.id)?;
        let meta_c: Value = serde_json::from_str(&item_after_c.summary.meta_json)?;
        assert_eq!(meta_c[META_KEY_SOURCE_WINDOW_TITLE], "Page B");
        Ok(())
    }
}
