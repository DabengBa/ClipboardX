//! Echo-free causal HLC Last-Write-Wins remote synchronization replay for [`HistoryStore`],
//! enforcing strict tombstone anti-resurrection and atomic orphaned CAS blob garbage collection.

use std::collections::BTreeSet;

use cbx_model::{
    CANONICAL_MIME_IMAGE_PNG, CANONICAL_MIME_TEXT_HTML, CANONICAL_MIME_TEXT_PLAIN,
    CANONICAL_MIME_TEXT_RTF, CANONICAL_MIME_URI_LIST, ClipKind, ClipLifecycleState, HlcTimestamp,
    StorageError, SyncOpKind, extract_visible_text_from_html,
};
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};
use serde_json::json;

use crate::history_eviction_pool::{normalize_tag_input, resolve_or_insert_tag_tx};
use crate::history_formats::{
    NewFormatRecord, append_sync_oplog_tx, collect_item_format_blob_hashes_tx,
    merge_missing_item_formats_tx, replace_item_formats_tx,
};
use crate::history_maintenance::{shift_pin_neighbors, validate_group_name};
use crate::history_repo::HistoryStore;
use crate::history_sync::{
    SYNC_INLINE_FORMAT_MAX_BYTES, SyncBatchEvent, SyncClipEnvelope, SyncGroupOp,
    sanitize_meta_json_for_sync,
};

struct LocalMatchRow {
    id: i64,
    sync_uuid: String,
    content_hash: String,
    lifecycle: ClipLifecycleState,
    hlc_clock: String,
    pin_order: Option<i64>,
    ocr_text: String,
}

struct MaterializedClipColumns {
    payload_inline: Option<String>,
    blob_ref: Option<String>,
    thumb_ref: Option<String>,
    byte_size: u64,
    formats: Vec<NewFormatRecord>,
}

impl HistoryStore {
    /// Applies an incoming remote [`SyncBatchEvent`] causally and idempotently without writing
    /// echo entries back into `sync_oplog`:
    /// - Advances the local [`cbx_model::HlcClock`] past `event.hlc_clock`.
    /// - Never resurrects a local `'tombstone'` whose `hlc_clock >= event.hlc_clock`.
    /// - Executes remote deletes (`SyncOpKind::Tombstone`) and LWW insertions/updates atomically
    ///   inside a single `IMMEDIATE` SQLite transaction, garbage-collecting orphaned CAS blobs.
    ///
    /// Returns `Ok(true)` when local active history state changed, or `Ok(false)` when skipped/idempotent.
    pub fn apply_remote_sync_event(
        &self,
        event: &SyncBatchEvent,
        now_ms: i64,
    ) -> Result<bool, StorageError> {
        let sync_uuid = event.sync_uuid.trim();
        if sync_uuid.is_empty() {
            return Err(StorageError::Database(
                "remote sync event missing sync_uuid".to_owned(),
            ));
        }
        let remote_ts = HlcTimestamp::parse_sortable(&event.hlc_clock).ok_or_else(|| {
            StorageError::Database(format!(
                "remote sync event has malformed HLC timestamp {:?}",
                event.hlc_clock
            ))
        })?;
        let canonical_remote_hlc = remote_ts.encode_sortable();
        let _ = self.hlc_clock().observe_remote(remote_ts, now_ms);

        if let Some(ref group_op) = event.group_op {
            return self.apply_remote_group_op(group_op, now_ms);
        }

        if event.op_kind == SyncOpKind::Tombstone {
            return self.apply_remote_tombstone(sync_uuid, &canonical_remote_hlc, now_ms);
        }

        let clip = event.clip.as_ref().ok_or_else(|| {
            StorageError::Database(format!(
                "non-tombstone sync event {sync_uuid} missing clip envelope"
            ))
        })?;

        let materialized = self.materialize_remote_clip_columns(clip)?;

        let (applied, orphaned_blobs) = {
            let mut conn = self.lock_conn()?;
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(|err| {
                    StorageError::Database(format!("apply_remote_sync_event tx: {err}"))
                })?;

            let by_uuid = find_local_item_by_uuid_tx(&tx, sync_uuid)?;
            let target = match by_uuid {
                Some(row) => Some(row),
                None => find_local_item_by_hash_tx(&tx, &clip.content_hash)?,
            };

            if let Some(existing) = target {
                if existing.lifecycle == ClipLifecycleState::Tombstone
                    && existing.hlc_clock.as_str() >= canonical_remote_hlc.as_str()
                {
                    return Ok(false);
                }

                if existing.hlc_clock.as_str() >= canonical_remote_hlc.as_str() {
                    return Ok(false);
                }

                let mut stale_blobs = BTreeSet::new();
                let mut old_pin = existing.pin_order;
                if existing.content_hash != clip.content_hash
                    && let Some(conflict) = find_local_item_by_hash_tx(&tx, &clip.content_hash)?
                    && conflict.id != existing.id
                {
                    if let Some(removed) = conflict.pin_order {
                        shift_pin_neighbors(&tx, Some(removed), None)?;
                        old_pin = old_pin.map(|slot| slot - i64::from(slot > removed));
                    }
                    for h in tombstone_item_silent_tx(
                        &tx,
                        conflict.id,
                        &conflict.sync_uuid,
                        &canonical_remote_hlc,
                        now_ms,
                    )? {
                        stale_blobs.insert(h);
                    }
                    let placeholder_hash =
                        format!("tombstone:{}:{}", conflict.id, conflict.sync_uuid);
                    tx.execute(
                        "UPDATE clip_items SET content_hash = ?1 WHERE id = ?2",
                        params![placeholder_hash, conflict.id],
                    )
                    .map_err(|err| {
                        StorageError::Database(format!(
                            "relabel superseded conflict content_hash: {err}"
                        ))
                    })?;
                    if !conflict.sync_uuid.is_empty() && conflict.sync_uuid != sync_uuid {
                        let supersede_hlc = self.next_hlc_sortable(now_ms);
                        let payload = json!({
                            "reason": "superseded_by_hash_conflict",
                            "winner_uuid": sync_uuid,
                        })
                        .to_string();
                        append_sync_oplog_tx(
                            &tx,
                            &conflict.sync_uuid,
                            SyncOpKind::Tombstone,
                            &supersede_hlc,
                            &payload,
                            now_ms,
                        )?;
                    }
                }

                let superseded_uuid = (!existing.sync_uuid.is_empty()
                    && existing.sync_uuid != sync_uuid)
                    .then(|| existing.sync_uuid.clone());

                let group_id = resolve_or_create_group_tx(&tx, clip.group_name.as_deref(), now_ms)?;
                let next_pin = shift_pin_neighbors(&tx, old_pin, clip.pin_order)?;
                let was_tombstone = existing.lifecycle == ClipLifecycleState::Tombstone;
                let content_changed = was_tombstone || existing.content_hash != clip.content_hash;

                if content_changed {
                    for h in collect_item_format_blob_hashes_tx(&tx, existing.id)? {
                        stale_blobs.insert(h);
                    }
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
                             ocr_text = ?9,
                             alias = ?10,
                             derived_text = ?11,
                             payload_inline = ?12,
                             blob_ref = ?13,
                             thumb_ref = ?14,
                             meta_json = ?15,
                             is_pinned = ?16,
                             pin_order = ?17,
                             group_id = ?18,
                             byte_size = ?19,
                             created_at = ?20,
                             updated_at = ?21,
                             lifecycle_state = 'active',
                             deleted_at = NULL,
                             hlc_clock = ?22
                         WHERE id = ?23",
                        params![
                            sync_uuid,
                            clip.content_hash,
                            clip.kind.as_str(),
                            clip.subtype.as_str(),
                            clip.detected_lang,
                            clip.preview_text,
                            clip.search_text,
                            clip.pinyin_index,
                            clip.ocr_text,
                            clip.alias,
                            clip.derived_text,
                            materialized.payload_inline,
                            materialized.blob_ref,
                            materialized.thumb_ref,
                            sanitize_meta_json_for_sync(&clip.meta_json),
                            i64::from(clip.is_pinned),
                            next_pin,
                            group_id,
                            materialized.byte_size as i64,
                            clip.created_at,
                            clip.updated_at,
                            canonical_remote_hlc,
                            existing.id,
                        ],
                    )
                    .map_err(|err| {
                        StorageError::Database(format!("update remote content row: {err}"))
                    })?;
                    replace_item_formats_tx(&tx, existing.id, &materialized.formats)?;
                } else {
                    let merged_ocr = if clip.ocr_text.is_empty() {
                        existing.ocr_text.as_str()
                    } else {
                        clip.ocr_text.as_str()
                    };
                    tx.execute(
                        "UPDATE clip_items
                         SET sync_uuid = ?1,
                             ocr_text = ?2,
                             alias = ?3,
                             derived_text = ?4,
                             is_pinned = ?5,
                             pin_order = ?6,
                             group_id = ?7,
                             updated_at = ?8,
                             lifecycle_state = 'active',
                             deleted_at = NULL,
                             hlc_clock = ?9
                         WHERE id = ?10",
                        params![
                            sync_uuid,
                            merged_ocr,
                            clip.alias,
                            clip.derived_text,
                            i64::from(clip.is_pinned),
                            next_pin,
                            group_id,
                            clip.updated_at,
                            canonical_remote_hlc,
                            existing.id,
                        ],
                    )
                    .map_err(|err| {
                        StorageError::Database(format!("update remote metadata row: {err}"))
                    })?;
                    merge_missing_item_formats_tx(&tx, existing.id, &materialized.formats)?;
                }

                replace_item_tags_silent_tx(&tx, existing.id, &clip.tags, now_ms)?;

                if let Some(old_uuid) = superseded_uuid {
                    // Broadcast a tombstone for the superseded duplicate UUID so third peers
                    // never resurrect a later-deleted item through the retired UUID.
                    let supersede_hlc = self.next_hlc_sortable(now_ms);
                    let payload = json!({
                        "reason": "superseded_by_hash_merge",
                        "winner_uuid": sync_uuid,
                    })
                    .to_string();
                    append_sync_oplog_tx(
                        &tx,
                        &old_uuid,
                        SyncOpKind::Tombstone,
                        &supersede_hlc,
                        &payload,
                        now_ms,
                    )?;
                }

                tx.commit().map_err(|err| {
                    StorageError::Database(format!("commit remote update tx: {err}"))
                })?;
                (true, stale_blobs)
            } else {
                let group_id = resolve_or_create_group_tx(&tx, clip.group_name.as_deref(), now_ms)?;
                tx.execute(
                    "INSERT INTO clip_items (
                        content_hash, kind, detected_subtype, detected_lang,
                        preview_text, search_text, pinyin_index, ocr_text, alias,
                        derived_text, payload_inline, blob_ref, thumb_ref, meta_json,
                        source_app_name, source_app_id, is_pinned, pin_order, group_id,
                        use_count, byte_size, created_at, updated_at,
                        sync_uuid, lifecycle_state, hlc_clock
                    ) VALUES (
                        ?1, ?2, ?3, ?4,
                        ?5, ?6, ?7, ?8, ?9,
                        ?10, ?11, ?12, ?13, ?14,
                        NULL, NULL, ?15, ?16, ?17,
                        1, ?18, ?19, ?20,
                        ?21, 'active', ?22
                    )",
                    params![
                        clip.content_hash,
                        clip.kind.as_str(),
                        clip.subtype.as_str(),
                        clip.detected_lang,
                        clip.preview_text,
                        clip.search_text,
                        clip.pinyin_index,
                        clip.ocr_text,
                        clip.alias,
                        clip.derived_text,
                        materialized.payload_inline,
                        materialized.blob_ref,
                        materialized.thumb_ref,
                        sanitize_meta_json_for_sync(&clip.meta_json),
                        i64::from(clip.is_pinned),
                        shift_pin_neighbors(&tx, None, clip.pin_order)?,
                        group_id,
                        materialized.byte_size as i64,
                        clip.created_at,
                        clip.updated_at,
                        sync_uuid,
                        canonical_remote_hlc,
                    ],
                )
                .map_err(|err| StorageError::Database(format!("insert remote clip row: {err}")))?;

                let item_id = tx.last_insert_rowid();
                replace_item_formats_tx(&tx, item_id, &materialized.formats)?;
                replace_item_tags_silent_tx(&tx, item_id, &clip.tags, now_ms)?;

                tx.commit().map_err(|err| {
                    StorageError::Database(format!("commit remote insert tx: {err}"))
                })?;
                (true, BTreeSet::new())
            }
        };

        for hash in orphaned_blobs {
            self.gc_blob_if_unreferenced(&hash)?;
        }
        Ok(applied)
    }

    fn apply_remote_tombstone(
        &self,
        sync_uuid: &str,
        remote_hlc: &str,
        now_ms: i64,
    ) -> Result<bool, StorageError> {
        let (deleted_active, orphaned_blobs) = {
            let mut conn = self.lock_conn()?;
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(|err| StorageError::Database(format!("remote tombstone tx: {err}")))?;

            let Some(existing) = find_local_item_by_uuid_tx(&tx, sync_uuid)? else {
                let guard_hash = format!("tombstone:{sync_uuid}");
                tx.execute(
                    "INSERT OR IGNORE INTO clip_items (
                        content_hash, kind, detected_subtype, preview_text, search_text,
                        pinyin_index, ocr_text, alias, meta_json, is_pinned, use_count,
                        byte_size, created_at, updated_at, sync_uuid, lifecycle_state,
                        deleted_at, hlc_clock
                    ) VALUES (
                        ?1, 'text', 'plain', '', '',
                        '', '', '', '{}', 0, 0,
                        0, ?2, ?2, ?3, 'tombstone',
                        ?2, ?4
                    )",
                    params![guard_hash, now_ms, sync_uuid, remote_hlc],
                )
                .map_err(|err| {
                    StorageError::Database(format!("insert remote tombstone guard: {err}"))
                })?;
                tx.commit().map_err(|err| {
                    StorageError::Database(format!("commit remote tombstone guard: {err}"))
                })?;
                return Ok(false);
            };

            if existing.lifecycle == ClipLifecycleState::Tombstone {
                if remote_hlc > existing.hlc_clock.as_str() {
                    tx.execute(
                        "UPDATE clip_items SET hlc_clock = ?1 WHERE id = ?2",
                        params![remote_hlc, existing.id],
                    )
                    .map_err(|err| {
                        StorageError::Database(format!("advance tombstone hlc: {err}"))
                    })?;
                    tx.commit().map_err(|err| {
                        StorageError::Database(format!("commit tombstone hlc advance: {err}"))
                    })?;
                }
                return Ok(false);
            }

            if remote_hlc <= existing.hlc_clock.as_str() {
                return Ok(false);
            }

            let blobs = tombstone_item_silent_tx(&tx, existing.id, sync_uuid, remote_hlc, now_ms)?;
            shift_pin_neighbors(&tx, existing.pin_order, None)?;
            tx.commit()
                .map_err(|err| StorageError::Database(format!("commit remote tombstone: {err}")))?;
            (true, blobs)
        };

        for hash in orphaned_blobs {
            self.gc_blob_if_unreferenced(&hash)?;
        }
        Ok(deleted_active)
    }

    fn apply_remote_group_op(
        &self,
        group_op: &SyncGroupOp,
        now_ms: i64,
    ) -> Result<bool, StorageError> {
        let mut conn = self.lock_conn()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|err| StorageError::Database(format!("remote group op tx: {err}")))?;

        let changed = match group_op {
            SyncGroupOp::Create { name } => {
                let clean = validate_group_name(name)?;
                tx.execute(
                    "INSERT OR IGNORE INTO groups (name, created_at) VALUES (?1, ?2)",
                    params![clean, now_ms],
                )
                .map_err(|err| StorageError::Database(format!("remote group create: {err}")))?
                    > 0
            }
            SyncGroupOp::Rename { from_name, to_name } => {
                let clean_from = validate_group_name(from_name)?;
                let clean_to = validate_group_name(to_name)?;
                if clean_from == clean_to {
                    false
                } else {
                    let from_id: Option<i64> = tx
                        .query_row(
                            "SELECT id FROM groups WHERE name = ?1",
                            params![clean_from],
                            |r| r.get(0),
                        )
                        .optional()
                        .map_err(|err| {
                            StorageError::Database(format!(
                                "remote group rename lookup from: {err}"
                            ))
                        })?;
                    let to_id: Option<i64> = tx
                        .query_row(
                            "SELECT id FROM groups WHERE name = ?1",
                            params![clean_to],
                            |r| r.get(0),
                        )
                        .optional()
                        .map_err(|err| {
                            StorageError::Database(format!("remote group rename lookup to: {err}"))
                        })?;

                    match (from_id, to_id) {
                        (Some(src), Some(dst)) if src != dst => {
                            tx.execute(
                                "UPDATE clip_items SET group_id = ?1 WHERE group_id = ?2",
                                params![dst, src],
                            )
                            .map_err(|err| {
                                StorageError::Database(format!("remote group merge items: {err}"))
                            })?;
                            tx.execute("DELETE FROM groups WHERE id = ?1", params![src])
                                .map_err(|err| {
                                    StorageError::Database(format!(
                                        "remote group delete merged old name: {err}"
                                    ))
                                })?;
                            true
                        }
                        (Some(src), None) => {
                            tx.execute(
                                "UPDATE groups SET name = ?1 WHERE id = ?2",
                                params![clean_to, src],
                            )
                            .map_err(|err| {
                                StorageError::Database(format!("remote group rename update: {err}"))
                            })?;
                            true
                        }
                        (None, None) => {
                            tx.execute(
                                "INSERT OR IGNORE INTO groups (name, created_at) VALUES (?1, ?2)",
                                params![clean_to, now_ms],
                            )
                            .map_err(|err| {
                                StorageError::Database(format!(
                                    "remote group rename ensure target: {err}"
                                ))
                            })? > 0
                        }
                        _ => false,
                    }
                }
            }
            SyncGroupOp::Delete { name } => {
                let clean = validate_group_name(name)?;
                let target_id: Option<i64> = tx
                    .query_row(
                        "SELECT id FROM groups WHERE name = ?1",
                        params![clean],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(|err| {
                        StorageError::Database(format!("remote group delete lookup: {err}"))
                    })?;
                if let Some(gid) = target_id {
                    tx.execute(
                        "UPDATE clip_items SET group_id = NULL WHERE group_id = ?1",
                        params![gid],
                    )
                    .map_err(|err| {
                        StorageError::Database(format!("remote group delete ungroup items: {err}"))
                    })?;
                    tx.execute("DELETE FROM groups WHERE id = ?1", params![gid])
                        .map_err(|err| {
                            StorageError::Database(format!("remote group delete row: {err}"))
                        })?;
                    true
                } else {
                    false
                }
            }
        };

        tx.commit()
            .map_err(|err| StorageError::Database(format!("commit remote group op tx: {err}")))?;
        Ok(changed)
    }

    fn materialize_remote_clip_columns(
        &self,
        clip: &SyncClipEnvelope,
    ) -> Result<MaterializedClipColumns, StorageError> {
        let mut formats = Vec::with_capacity(clip.formats.len());
        for fmt in &clip.formats {
            if let Some(ref hash) = fmt.blob_hash
                && !hash.is_empty()
            {
                formats.push(NewFormatRecord::canonical_blob(
                    fmt.format_name.clone(),
                    hash.clone(),
                    fmt.byte_size,
                ));
            } else if let Some(ref inline) = fmt.inline_data {
                if fmt.format_name == CANONICAL_MIME_IMAGE_PNG {
                    let hash = self.blobs().put_bytes(inline)?;
                    formats.push(NewFormatRecord::canonical_blob(
                        CANONICAL_MIME_IMAGE_PNG,
                        hash,
                        inline.len() as u64,
                    ));
                } else {
                    formats.push(NewFormatRecord::canonical_inline(
                        fmt.format_name.clone(),
                        inline.clone(),
                    ));
                }
            }
        }

        match clip.kind {
            ClipKind::Text => {
                if formats.is_empty() {
                    formats.push(NewFormatRecord::canonical_inline(
                        CANONICAL_MIME_TEXT_PLAIN,
                        clip.search_text.as_bytes().to_vec(),
                    ));
                }
                let plain_fmt = formats
                    .iter()
                    .find(|f| f.format_name == CANONICAL_MIME_TEXT_PLAIN)
                    .or_else(|| formats.first());

                let (payload_inline, blob_ref, byte_size) = match plain_fmt {
                    Some(f) if f.blob_hash.is_some() => (None, f.blob_hash.clone(), f.byte_size),
                    Some(f) => {
                        let bytes = f.inline_data.as_deref().unwrap_or_default();
                        (
                            Some(String::from_utf8_lossy(bytes).into_owned()),
                            None,
                            bytes.len() as u64,
                        )
                    }
                    None => (
                        Some(clip.search_text.clone()),
                        None,
                        clip.search_text.len() as u64,
                    ),
                };

                Ok(MaterializedClipColumns {
                    payload_inline,
                    blob_ref,
                    thumb_ref: None,
                    byte_size,
                    formats,
                })
            }
            ClipKind::RichText => {
                let plain = self
                    .read_canonical_text_format(&formats, CANONICAL_MIME_TEXT_PLAIN)?
                    .or_else(|| {
                        self.read_canonical_text_format(&formats, CANONICAL_MIME_TEXT_HTML)
                            .ok()
                            .flatten()
                            .and_then(|h| extract_visible_text_from_html(&h))
                    })
                    .unwrap_or_else(|| clip.search_text.clone());
                let html = self.read_canonical_text_format(&formats, CANONICAL_MIME_TEXT_HTML)?;
                let rtf = self.read_canonical_text_format(&formats, CANONICAL_MIME_TEXT_RTF)?;

                if formats.is_empty() {
                    formats.push(NewFormatRecord::canonical_inline(
                        CANONICAL_MIME_TEXT_PLAIN,
                        plain.as_bytes().to_vec(),
                    ));
                }

                let serialized = json!({
                    "plain": plain,
                    "html": html,
                    "rtf": rtf,
                })
                .to_string();
                let byte_size = serialized.len() as u64;
                let (payload_inline, blob_ref) = if serialized.len() <= SYNC_INLINE_FORMAT_MAX_BYTES
                {
                    (Some(serialized), None)
                } else {
                    let hash = self.blobs().put_bytes(serialized.as_bytes())?;
                    (None, Some(hash))
                };

                Ok(MaterializedClipColumns {
                    payload_inline,
                    blob_ref,
                    thumb_ref: None,
                    byte_size,
                    formats,
                })
            }
            ClipKind::Image => {
                let img_fmt = formats
                    .iter()
                    .find(|f| f.format_name == CANONICAL_MIME_IMAGE_PNG)
                    .and_then(|f| f.blob_hash.clone().map(|h| (h, f.byte_size)));

                let (blob_hash, byte_size) = img_fmt.ok_or_else(|| {
                    StorageError::BlobIo(
                        "remote image sync event missing canonical image/png blob_hash".to_owned(),
                    )
                })?;

                let png_bytes = self.blobs().get_image_png_bytes(&blob_hash)?;
                let thumb_ref = self.blobs().put_image_thumbnail(&png_bytes).ok();

                Ok(MaterializedClipColumns {
                    payload_inline: None,
                    blob_ref: Some(blob_hash),
                    thumb_ref,
                    byte_size,
                    formats,
                })
            }
            ClipKind::Files => {
                let uri_list = self
                    .read_canonical_text_format(&formats, CANONICAL_MIME_URI_LIST)?
                    .unwrap_or_else(|| clip.search_text.clone());
                if formats.is_empty() {
                    formats.push(NewFormatRecord::canonical_inline(
                        CANONICAL_MIME_URI_LIST,
                        uri_list.as_bytes().to_vec(),
                    ));
                }
                let paths: Vec<String> = uri_list
                    .lines()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .collect();
                let serialized = serde_json::to_string(&paths).unwrap_or_else(|_| "[]".to_owned());

                Ok(MaterializedClipColumns {
                    payload_inline: Some(serialized),
                    blob_ref: None,
                    thumb_ref: None,
                    byte_size: uri_list.len() as u64,
                    formats,
                })
            }
        }
    }

    fn read_canonical_text_format(
        &self,
        formats: &[NewFormatRecord],
        mime: &str,
    ) -> Result<Option<String>, StorageError> {
        let Some(fmt) = formats.iter().find(|f| f.format_name == mime) else {
            return Ok(None);
        };
        if let Some(ref inline) = fmt.inline_data {
            return Ok(Some(String::from_utf8_lossy(inline).into_owned()));
        }
        if let Some(ref hash) = fmt.blob_hash {
            let bytes = self.blobs().get_bytes(hash)?;
            return Ok(Some(String::from_utf8_lossy(&bytes).into_owned()));
        }
        Ok(None)
    }
}

fn find_local_item_by_uuid_tx(
    tx: &Transaction<'_>,
    sync_uuid: &str,
) -> Result<Option<LocalMatchRow>, StorageError> {
    tx.query_row(
        "SELECT id, COALESCE(sync_uuid, ''), content_hash, lifecycle_state, hlc_clock, pin_order, ocr_text
         FROM clip_items
         WHERE sync_uuid = ?1",
        params![sync_uuid],
        map_local_match_row,
    )
    .optional()
    .map_err(|err| StorageError::Database(format!("lookup local item by sync_uuid: {err}")))
}

fn find_local_item_by_hash_tx(
    tx: &Transaction<'_>,
    content_hash: &str,
) -> Result<Option<LocalMatchRow>, StorageError> {
    tx.query_row(
        "SELECT id, COALESCE(sync_uuid, ''), content_hash, lifecycle_state, hlc_clock, pin_order, ocr_text
         FROM clip_items
         WHERE content_hash = ?1",
        params![content_hash],
        map_local_match_row,
    )
    .optional()
    .map_err(|err| StorageError::Database(format!("lookup local item by content_hash: {err}")))
}

fn map_local_match_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<LocalMatchRow> {
    let lifecycle_raw: String = r.get(3)?;
    Ok(LocalMatchRow {
        id: r.get(0)?,
        sync_uuid: r.get(1)?,
        content_hash: r.get(2)?,
        lifecycle: ClipLifecycleState::parse(&lifecycle_raw),
        hlc_clock: r.get(4)?,
        pin_order: r.get(5)?,
        ocr_text: r.get(6)?,
    })
}

fn resolve_or_create_group_tx(
    tx: &Transaction<'_>,
    group_name: Option<&str>,
    now_ms: i64,
) -> Result<Option<i64>, StorageError> {
    let Some(trimmed) = group_name.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    tx.execute(
        "INSERT OR IGNORE INTO groups (name, created_at) VALUES (?1, ?2)",
        params![trimmed, now_ms],
    )
    .map_err(|err| StorageError::Database(format!("create remote group {trimmed}: {err}")))?;

    let gid: i64 = tx
        .query_row(
            "SELECT id FROM groups WHERE name = ?1",
            params![trimmed],
            |r| r.get(0),
        )
        .map_err(|err| StorageError::Database(format!("lookup remote group {trimmed}: {err}")))?;
    Ok(Some(gid))
}

fn replace_item_tags_silent_tx(
    tx: &Transaction<'_>,
    item_id: i64,
    tags: &[String],
    now_ms: i64,
) -> Result<(), StorageError> {
    tx.execute("DELETE FROM item_tags WHERE item_id = ?1", params![item_id])
        .map_err(|err| StorageError::Database(format!("clear item_tags silent: {err}")))?;

    let mut seen_lower = BTreeSet::new();
    for raw in tags {
        if let Some(clean) = normalize_tag_input(raw)
            && seen_lower.insert(clean.to_lowercase())
        {
            let (tag_id, _) = resolve_or_insert_tag_tx(tx, &clean, now_ms)?;
            tx.execute(
                "INSERT OR IGNORE INTO item_tags (item_id, tag_id) VALUES (?1, ?2)",
                params![item_id, tag_id],
            )
            .map_err(|err| StorageError::Database(format!("insert item_tag silent: {err}")))?;
        }
    }
    Ok(())
}

/// Converts a local row into `'tombstone'` state inside `tx` without appending an echo entry to
/// `sync_oplog`, returning deduplicated CAS blob hashes eligible for post-commit GC.
fn tombstone_item_silent_tx(
    tx: &Transaction<'_>,
    item_id: i64,
    sync_uuid: &str,
    hlc: &str,
    now_ms: i64,
) -> Result<Vec<String>, StorageError> {
    let mut blobs = BTreeSet::new();
    let item_refs: Option<(Option<String>, Option<String>)> = tx
        .query_row(
            "SELECT blob_ref, thumb_ref FROM clip_items WHERE id = ?1",
            params![item_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .map_err(|err| StorageError::Database(format!("silent tombstone read refs: {err}")))?;

    if let Some((b, t)) = item_refs {
        for hash in b.into_iter().chain(t) {
            blobs.insert(hash);
        }
    }
    for hash in collect_item_format_blob_hashes_tx(tx, item_id)? {
        blobs.insert(hash);
    }

    tx.execute("DELETE FROM item_tags WHERE item_id = ?1", params![item_id])
        .map_err(|err| StorageError::Database(format!("silent tombstone clear tags: {err}")))?;
    tx.execute(
        "DELETE FROM item_formats WHERE item_id = ?1",
        params![item_id],
    )
    .map_err(|err| StorageError::Database(format!("silent tombstone clear formats: {err}")))?;

    tx.execute(
        "UPDATE clip_items
         SET sync_uuid = ?1,
             is_pinned = 0,
             pin_order = NULL,
             group_id = NULL,
             lifecycle_state = 'tombstone',
             deleted_at = ?2,
             payload_inline = NULL,
             blob_ref = NULL,
             thumb_ref = NULL,
             derived_text = NULL,
             preview_text = '',
             alias = '',
             search_text = '',
             pinyin_index = '',
             ocr_text = '',
             meta_json = '{}',
             byte_size = 0,
             hlc_clock = ?3
         WHERE id = ?4",
        params![sync_uuid, now_ms, hlc, item_id],
    )
    .map_err(|err| StorageError::Database(format!("silent tombstone update row: {err}")))?;

    Ok(blobs.into_iter().collect())
}
