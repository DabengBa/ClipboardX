//! Incremental `sync_oplog` coalesced export for [`HistoryStore`], filtering out local-only
//! items (`PendingEviction`, ephemeral `Otp` codes, and machine-local `Files` paths) and
//! stripping OS-specific `NativeRaw` formats.

use std::collections::BTreeMap;

use cbx_model::{
    CANONICAL_MIME_IMAGE_PNG, ClipKind, ClipLifecycleState, FormatTier, SmartSubtype, StorageError,
    SyncOpKind,
};
use rusqlite::{Connection, OptionalExtension, params};

use serde_json::Value;

use crate::history_formats::{NewFormatRecord, derive_canonical_formats_from_columns};
use crate::history_repo::HistoryStore;
use crate::history_sync::{
    GROUP_SYNC_OP_UUID_PREFIX, SYNC_INLINE_FORMAT_MAX_BYTES, SyncBatchEvent, SyncClipEnvelope,
    SyncFormatPayload, SyncGroupOp, sanitize_meta_json_for_sync,
};

struct CoalescedOplogEntry {
    sync_uuid: String,
    saw_upsert: bool,
    latest_op: SyncOpKind,
    max_hlc: String,
    latest_created_at_ms: i64,
    last_seq: i64,
}

struct ExportItemRow {
    id: i64,
    content_hash: String,
    kind: ClipKind,
    subtype: SmartSubtype,
    detected_lang: Option<String>,
    preview_text: String,
    search_text: String,
    pinyin_index: String,
    ocr_text: String,
    alias: String,
    derived_text: Option<String>,
    payload_inline: Option<String>,
    blob_ref: Option<String>,
    byte_size: u64,
    is_pinned: bool,
    pin_order: Option<i64>,
    group_name: Option<String>,
    meta_json: String,
    created_at: i64,
    updated_at: i64,
    lifecycle: ClipLifecycleState,
    hlc_clock: String,
}

fn parse_sync_op_kind(raw: &str) -> SyncOpKind {
    match raw.trim() {
        "tombstone" | "delete" => SyncOpKind::Tombstone,
        "metadata" => SyncOpKind::Metadata,
        _ => SyncOpKind::Upsert,
    }
}

fn meta_json_is_otp(meta_json: &str) -> bool {
    if !meta_json.contains("is_otp") {
        return false;
    }
    serde_json::from_str::<Value>(meta_json)
        .ok()
        .and_then(|v| v.get("is_otp").and_then(Value::as_bool))
        .unwrap_or(false)
}

/// Returns `true` when an active clip is eligible to leave the local device during E2EE sync.
///
/// Ephemeral one-time verification codes (`meta_json.is_otp == true`), machine-local filesystem
/// paths (`ClipKind::Files`), and items waiting in `PendingEviction` are never uploaded.
pub(crate) fn is_item_eligible_for_remote_sync(
    kind: ClipKind,
    lifecycle: ClipLifecycleState,
    meta_json: &str,
) -> bool {
    matches!(lifecycle, ClipLifecycleState::Active)
        && !matches!(kind, ClipKind::Files)
        && !meta_json_is_otp(meta_json)
}

impl HistoryStore {
    /// Exports incremental synchronization events from `sync_oplog WHERE seq > after_seq` up to
    /// `limit` oplog rows, coalescing multiple mutations of the same `sync_uuid` into its latest
    /// authoritative state and stripping all OS-specific `NativeRaw` formats.
    ///
    /// Returns `(coalesced_events, max_oplog_seq)`. When no new oplog rows exist, returns
    /// `(Vec::new(), after_seq)`.
    pub fn export_sync_events_since(
        &self,
        after_seq: i64,
        limit: usize,
    ) -> Result<(Vec<SyncBatchEvent>, i64), StorageError> {
        if limit == 0 {
            return Ok((Vec::new(), after_seq));
        }

        let conn = self.lock_conn()?;
        let mut stmt = conn
            .prepare(
                "SELECT seq, sync_uuid, op_kind, hlc_clock, payload_json, created_at
                 FROM sync_oplog
                 WHERE seq > ?1
                 ORDER BY seq ASC
                 LIMIT ?2",
            )
            .map_err(|err| StorageError::Database(format!("prepare export_sync_events: {err}")))?;

        let rows = stmt
            .query_map(params![after_seq, limit as i64], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, i64>(5)?,
                ))
            })
            .map_err(|err| StorageError::Database(format!("query export_sync_events: {err}")))?;

        let mut max_seq = after_seq;
        let mut by_uuid: BTreeMap<String, CoalescedOplogEntry> = BTreeMap::new();
        let mut group_events: Vec<(i64, SyncBatchEvent)> = Vec::new();

        for row in rows {
            let (seq, sync_uuid, op_raw, hlc_clock, payload_json, created_at_ms) =
                row.map_err(|err| StorageError::Database(err.to_string()))?;
            if seq > max_seq {
                max_seq = seq;
            }
            if sync_uuid.trim().is_empty() {
                continue;
            }
            if sync_uuid.starts_with(GROUP_SYNC_OP_UUID_PREFIX) {
                if let Ok(group_op) = serde_json::from_str::<SyncGroupOp>(&payload_json) {
                    group_events.push((
                        seq,
                        SyncBatchEvent {
                            sync_uuid,
                            op_kind: SyncOpKind::Metadata,
                            hlc_clock,
                            created_at_ms,
                            clip: None,
                            group_op: Some(group_op),
                        },
                    ));
                }
                continue;
            }
            let op_kind = parse_sync_op_kind(&op_raw);
            match by_uuid.get_mut(&sync_uuid) {
                Some(entry) => {
                    entry.saw_upsert |= op_kind == SyncOpKind::Upsert;
                    entry.latest_op = op_kind;
                    if hlc_clock > entry.max_hlc {
                        entry.max_hlc = hlc_clock;
                    }
                    entry.latest_created_at_ms = created_at_ms;
                    entry.last_seq = seq;
                }
                None => {
                    by_uuid.insert(
                        sync_uuid.clone(),
                        CoalescedOplogEntry {
                            sync_uuid,
                            saw_upsert: op_kind == SyncOpKind::Upsert,
                            latest_op: op_kind,
                            max_hlc: hlc_clock,
                            latest_created_at_ms: created_at_ms,
                            last_seq: seq,
                        },
                    );
                }
            }
        }

        if by_uuid.is_empty() && group_events.is_empty() {
            return Ok((Vec::new(), max_seq));
        }

        let mut ordered_entries: Vec<CoalescedOplogEntry> = by_uuid.into_values().collect();
        ordered_entries.sort_by(|a, b| {
            a.max_hlc
                .cmp(&b.max_hlc)
                .then_with(|| a.last_seq.cmp(&b.last_seq))
        });

        let mut stamped_events: Vec<(i64, SyncBatchEvent)> =
            Vec::with_capacity(ordered_entries.len().saturating_add(group_events.len()));
        stamped_events.extend(group_events);

        for entry in ordered_entries {
            let maybe_item = load_export_item_by_uuid_conn(&conn, &entry.sync_uuid)?;
            match maybe_item {
                None => {
                    stamped_events.push((
                        entry.last_seq,
                        SyncBatchEvent {
                            sync_uuid: entry.sync_uuid,
                            op_kind: SyncOpKind::Tombstone,
                            hlc_clock: entry.max_hlc,
                            created_at_ms: entry.latest_created_at_ms,
                            clip: None,
                            group_op: None,
                        },
                    ));
                }
                Some(item) if item.lifecycle == ClipLifecycleState::Tombstone => {
                    let effective_hlc = if item.hlc_clock > entry.max_hlc {
                        item.hlc_clock
                    } else {
                        entry.max_hlc
                    };
                    stamped_events.push((
                        entry.last_seq,
                        SyncBatchEvent {
                            sync_uuid: entry.sync_uuid,
                            op_kind: SyncOpKind::Tombstone,
                            hlc_clock: effective_hlc,
                            created_at_ms: entry.latest_created_at_ms,
                            clip: None,
                            group_op: None,
                        },
                    ));
                }
                Some(item)
                    if !is_item_eligible_for_remote_sync(
                        item.kind,
                        item.lifecycle,
                        &item.meta_json,
                    ) =>
                {
                    // If a previously synced active clip was edited into an OTP code, emit a
                    // tombstone so peers retract the older non-OTP copy; newly captured OTP items,
                    // PendingEviction entries, and local-only Files remain silently local.
                    if matches!(item.lifecycle, ClipLifecycleState::Active)
                        && !matches!(item.kind, ClipKind::Files)
                        && meta_json_is_otp(&item.meta_json)
                        && entry.latest_op == SyncOpKind::Metadata
                        && !entry.saw_upsert
                    {
                        let effective_hlc = if item.hlc_clock > entry.max_hlc {
                            item.hlc_clock
                        } else {
                            entry.max_hlc
                        };
                        stamped_events.push((
                            entry.last_seq,
                            SyncBatchEvent {
                                sync_uuid: entry.sync_uuid,
                                op_kind: SyncOpKind::Tombstone,
                                hlc_clock: effective_hlc,
                                created_at_ms: entry.latest_created_at_ms,
                                clip: None,
                                group_op: None,
                            },
                        ));
                    }
                    continue;
                }
                Some(item) => {
                    let tags = load_item_tags_conn(&conn, item.id)?;
                    let formats = self.export_canonical_formats_conn(&conn, &item)?;
                    let effective_hlc = if item.hlc_clock > entry.max_hlc {
                        item.hlc_clock
                    } else {
                        entry.max_hlc
                    };
                    let effective_op = if entry.saw_upsert || entry.latest_op == SyncOpKind::Upsert
                    {
                        SyncOpKind::Upsert
                    } else {
                        SyncOpKind::Metadata
                    };

                    stamped_events.push((
                        entry.last_seq,
                        SyncBatchEvent {
                            sync_uuid: entry.sync_uuid,
                            op_kind: effective_op,
                            hlc_clock: effective_hlc,
                            created_at_ms: entry.latest_created_at_ms,
                            clip: Some(SyncClipEnvelope {
                                kind: item.kind,
                                content_hash: item.content_hash,
                                subtype: item.subtype,
                                detected_lang: item.detected_lang,
                                preview_text: item.preview_text,
                                search_text: item.search_text,
                                pinyin_index: item.pinyin_index,
                                ocr_text: item.ocr_text,
                                alias: item.alias,
                                derived_text: item.derived_text,
                                group_name: item.group_name,
                                tags,
                                is_pinned: item.is_pinned,
                                pin_order: item.pin_order,
                                meta_json: sanitize_meta_json_for_sync(&item.meta_json),
                                created_at: item.created_at,
                                updated_at: item.updated_at,
                                formats,
                            }),
                            group_op: None,
                        },
                    ));
                }
            }
        }

        stamped_events.sort_by(|(seq_a, ev_a), (seq_b, ev_b)| {
            ev_a.hlc_clock
                .cmp(&ev_b.hlc_clock)
                .then_with(|| seq_a.cmp(seq_b))
        });
        let events = stamped_events.into_iter().map(|(_, ev)| ev).collect();

        Ok((events, max_seq))
    }

    fn export_canonical_formats_conn(
        &self,
        conn: &Connection,
        item: &ExportItemRow,
    ) -> Result<Vec<SyncFormatPayload>, StorageError> {
        let mut stmt = conn
            .prepare(
                "SELECT format_name, inline_data, blob_hash, byte_size
                 FROM item_formats
                 WHERE item_id = ?1 AND tier = 'canonical'
                 ORDER BY sort_order ASC, id ASC",
            )
            .map_err(|err| StorageError::Database(format!("prepare canonical formats: {err}")))?;

        let rows = stmt
            .query_map(params![item.id], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<Vec<u8>>>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, i64>(3)?,
                ))
            })
            .map_err(|err| StorageError::Database(format!("query canonical formats: {err}")))?;

        let mut raw_formats = Vec::new();
        for row in rows {
            let (format_name, inline_data, blob_hash, byte_size_i64) =
                row.map_err(|err| StorageError::Database(err.to_string()))?;
            raw_formats.push(NewFormatRecord {
                tier: FormatTier::Canonical,
                os_kind: None,
                format_name,
                inline_data,
                blob_hash,
                byte_size: byte_size_i64.max(0) as u64,
            });
        }

        if raw_formats.is_empty() {
            raw_formats = derive_canonical_formats_from_columns(
                item.kind,
                item.payload_inline.as_deref(),
                item.blob_ref.as_deref(),
                item.byte_size,
                &item.search_text,
            );
        }

        let mut out = Vec::with_capacity(raw_formats.len());
        for fmt in raw_formats {
            if fmt.tier != FormatTier::Canonical {
                continue;
            }
            if let Some(hash) = fmt.blob_hash.filter(|s| !s.is_empty()) {
                out.push(SyncFormatPayload {
                    format_name: fmt.format_name,
                    inline_data: None,
                    blob_hash: Some(hash),
                    byte_size: fmt.byte_size,
                });
            } else if let Some(bytes) = fmt.inline_data {
                let must_externalize = fmt.format_name == CANONICAL_MIME_IMAGE_PNG
                    || bytes.len() > SYNC_INLINE_FORMAT_MAX_BYTES;
                if must_externalize {
                    let byte_size = bytes.len() as u64;
                    let hash = self.blobs().put_bytes(&bytes)?;
                    out.push(SyncFormatPayload {
                        format_name: fmt.format_name,
                        inline_data: None,
                        blob_hash: Some(hash),
                        byte_size,
                    });
                } else {
                    let byte_size = bytes.len() as u64;
                    out.push(SyncFormatPayload {
                        format_name: fmt.format_name,
                        inline_data: Some(bytes),
                        blob_hash: None,
                        byte_size,
                    });
                }
            }
        }
        Ok(out)
    }
}

fn load_export_item_by_uuid_conn(
    conn: &Connection,
    sync_uuid: &str,
) -> Result<Option<ExportItemRow>, StorageError> {
    conn.query_row(
        "SELECT c.id, c.content_hash, c.kind, c.detected_subtype, c.detected_lang,
                c.preview_text, c.search_text, c.pinyin_index, c.ocr_text, c.alias,
                c.derived_text, c.payload_inline, c.blob_ref, c.byte_size,
                c.is_pinned, c.pin_order, g.name, c.meta_json,
                c.created_at, c.updated_at, c.lifecycle_state, c.hlc_clock
         FROM clip_items c
         LEFT JOIN groups g ON g.id = c.group_id
         WHERE c.sync_uuid = ?1",
        params![sync_uuid],
        |r| {
            let kind_raw: String = r.get(2)?;
            let subtype_raw: String = r.get(3)?;
            let byte_size_i64: i64 = r.get(13)?;
            let pinned_i64: i64 = r.get(14)?;
            let lifecycle_raw: String = r.get(20)?;
            Ok(ExportItemRow {
                id: r.get(0)?,
                content_hash: r.get(1)?,
                kind: ClipKind::parse(&kind_raw).unwrap_or(ClipKind::Text),
                subtype: SmartSubtype::parse(&subtype_raw),
                detected_lang: r.get(4)?,
                preview_text: r.get(5)?,
                search_text: r.get(6)?,
                pinyin_index: r.get(7)?,
                ocr_text: r.get(8)?,
                alias: r.get(9)?,
                derived_text: r.get(10)?,
                payload_inline: r.get(11)?,
                blob_ref: r.get(12)?,
                byte_size: byte_size_i64.max(0) as u64,
                is_pinned: pinned_i64 != 0,
                pin_order: r.get(15)?,
                group_name: r.get(16)?,
                meta_json: r.get(17)?,
                created_at: r.get(18)?,
                updated_at: r.get(19)?,
                lifecycle: ClipLifecycleState::parse(&lifecycle_raw),
                hlc_clock: r.get(21)?,
            })
        },
    )
    .optional()
    .map_err(|err| StorageError::Database(format!("load export item {sync_uuid}: {err}")))
}

fn load_item_tags_conn(conn: &Connection, item_id: i64) -> Result<Vec<String>, StorageError> {
    let mut stmt = conn
        .prepare(
            "SELECT t.name
             FROM item_tags it
             JOIN tags t ON t.id = it.tag_id
             WHERE it.item_id = ?1
             ORDER BY t.name ASC",
        )
        .map_err(|err| StorageError::Database(format!("prepare load_item_tags_conn: {err}")))?;
    let rows = stmt
        .query_map(params![item_id], |r| r.get::<_, String>(0))
        .map_err(|err| StorageError::Database(format!("query load_item_tags_conn: {err}")))?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row.map_err(|err| StorageError::Database(err.to_string()))?);
    }
    Ok(out)
}
