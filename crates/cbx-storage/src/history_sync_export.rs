//! Incremental `sync_oplog` coalesced export for [`HistoryStore`], filtering out local-only
//! items (`PendingEviction`, ephemeral `Otp` codes, and machine-local `Files` paths) and
//! stripping OS-specific `NativeRaw` formats.

use cbx_domain::NewFormatRecord;
use std::collections::BTreeMap;

use cbx_domain::{
    CANONICAL_MIME_IMAGE_PNG, ClipKind, ClipLifecycleState, FormatTier, SmartSubtype, StorageError,
    SyncOpKind,
};
use rusqlite::{Connection, params};

use serde_json::Value;

use crate::history_repo::SyncOplogRepo;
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
    is_favorite: bool,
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

pub(crate) fn meta_json_is_otp(meta_json: &str) -> bool {
    if !meta_json.contains("is_otp") {
        return false;
    }
    serde_json::from_str::<Value>(meta_json)
        .ok()
        .and_then(|v| v.get("is_otp").and_then(Value::as_bool))
        .unwrap_or(false)
}

/// Reconciles the `is_otp` flag inside `meta_json` against `effective_text` using the canonical
/// OTP detector so in-place derived-text edits and incoming remote sync updates always keep
/// `meta_json.is_otp` accurate for both sync filtering and OTP auto-expiry pruning.
pub(crate) fn reconcile_meta_json_otp(meta_json: &str, effective_text: Option<&str>) -> String {
    let mut obj = serde_json::from_str::<Value>(meta_json)
        .ok()
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();
    let is_otp = effective_text
        .and_then(cbx_domain::detect_otp_code)
        .is_some();
    if is_otp {
        obj.insert("is_otp".to_owned(), Value::Bool(true));
    } else {
        obj.remove("is_otp");
        obj.remove("otp_code");
    }
    Value::Object(obj).to_string()
}

/// Returns `true` when an item should be treated as an ephemeral OTP code for remote sync
/// filtering (either already flagged in `meta_json` or carrying an OTP inside `derived_text`).
pub(crate) fn item_is_otp_for_sync(meta_json: &str, derived_text: Option<&str>) -> bool {
    meta_json_is_otp(meta_json) || derived_text.and_then(cbx_domain::detect_otp_code).is_some()
}

/// Returns `true` when an active clip is eligible to leave the local device during E2EE sync.
///
/// Ephemeral one-time verification codes (`meta_json.is_otp == true` or OTP `derived_text`),
/// machine-local filesystem paths (`ClipKind::Files`), and items waiting in `PendingEviction`
/// are never uploaded.
pub(crate) fn is_item_eligible_for_remote_sync(
    kind: ClipKind,
    lifecycle: ClipLifecycleState,
    meta_json: &str,
    derived_text: Option<&str>,
) -> bool {
    matches!(lifecycle, ClipLifecycleState::Active)
        && !matches!(kind, ClipKind::Files)
        && !item_is_otp_for_sync(meta_json, derived_text)
}

/// Coalesced UUID entries, group events, and the max oplog seq for an export window.
type SyncOplogWindow = (
    BTreeMap<String, CoalescedOplogEntry>,
    Vec<(i64, SyncBatchEvent)>,
    i64,
);

impl SyncOplogRepo<'_> {
    /// Returns the durable high sequence of the local oplog.
    pub fn latest_sync_sequence(&self) -> Result<i64, StorageError> {
        self.lock_conn()?
            .query_row("SELECT COALESCE(MAX(seq), 0) FROM sync_oplog", [], |row| {
                row.get(0)
            })
            .map_err(|error| StorageError::database(format!("read sync sequence: {error}")))
    }

    /// Exports incremental synchronization events from `sync_oplog WHERE seq > after_seq` up to
    /// `limit` oplog rows, coalescing multiple mutations of the same `sync_uuid` into its latest
    /// authoritative state and stripping all OS-specific `NativeRaw` formats.
    ///
    /// Returns `(coalesced_events, max_oplog_seq)`. When no new oplog rows exist, returns
    /// `(Vec::new(), after_seq)`.
    pub fn export_sync_events_since(
        &self,
        after_seq: i64,
        through_seq: i64,
        confirmed_seq: i64,
        limit: usize,
    ) -> Result<(Vec<SyncBatchEvent>, i64), StorageError> {
        if limit == 0 {
            return Ok((Vec::new(), after_seq));
        }

        let conn = self.lock_conn()?;
        let (by_uuid, group_events, max_seq) =
            self.query_sync_oplog_window(&conn, after_seq, through_seq, limit)?;

        if by_uuid.is_empty() && group_events.is_empty() {
            return Ok((Vec::new(), max_seq));
        }

        let previously_synced_uuids =
            self.load_previously_synced_uuids(&conn, &by_uuid, confirmed_seq)?;

        let mut ordered_entries: Vec<CoalescedOplogEntry> = by_uuid.into_values().collect();
        ordered_entries.sort_by(|a, b| {
            a.max_hlc
                .cmp(&b.max_hlc)
                .then_with(|| a.last_seq.cmp(&b.last_seq))
        });

        let mut stamped_events: Vec<(i64, SyncBatchEvent)> =
            Vec::with_capacity(ordered_entries.len().saturating_add(group_events.len()));
        stamped_events.extend(group_events);

        let uuids: Vec<String> = ordered_entries
            .iter()
            .map(|entry| entry.sync_uuid.clone())
            .collect();
        let mut items_by_uuid = load_export_items_by_uuids_conn(&conn, &uuids)?;
        let item_ids: Vec<i64> = items_by_uuid.values().map(|item| item.id).collect();
        let mut tags_by_item = load_item_tags_by_ids_conn(&conn, &item_ids)?;
        let mut formats_by_item = load_canonical_formats_by_ids_conn(&conn, &item_ids)?;

        for entry in ordered_entries {
            let maybe_item = items_by_uuid.remove(&entry.sync_uuid);
            let item_id = maybe_item.as_ref().map(|item| item.id);
            let tags = item_id
                .and_then(|id| tags_by_item.remove(&id))
                .unwrap_or_default();
            let raw_formats = item_id
                .and_then(|id| formats_by_item.remove(&id))
                .unwrap_or_default();
            let previously_synced = previously_synced_uuids
                .get(&entry.sync_uuid)
                .copied()
                .unwrap_or(false);
            if let Some(stamped) = self.build_stamped_event_for_item(
                entry,
                maybe_item,
                tags,
                raw_formats,
                previously_synced,
            )? {
                stamped_events.push(stamped);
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

    /// Reads the `sync_oplog` window after `after_seq` and coalesces clip mutations per UUID.
    fn query_sync_oplog_window(
        &self,
        conn: &Connection,
        after_seq: i64,
        through_seq: i64,
        limit: usize,
    ) -> Result<SyncOplogWindow, StorageError> {
        let mut stmt = conn
            .prepare(
                "SELECT seq, sync_uuid, op_kind, hlc_clock, payload_json, created_at
                 FROM sync_oplog
                 WHERE seq > ?1 AND seq <= ?2
                 ORDER BY seq ASC
                 LIMIT ?3",
            )
            .map_err(|err| StorageError::database(format!("prepare export_sync_events: {err}")))?;

        let rows = stmt
            .query_map(params![after_seq, through_seq, limit as i64], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, i64>(5)?,
                ))
            })
            .map_err(|err| StorageError::database(format!("query export_sync_events: {err}")))?;

        let mut max_seq = after_seq;
        let mut by_uuid: BTreeMap<String, CoalescedOplogEntry> = BTreeMap::new();
        let mut group_events: Vec<(i64, SyncBatchEvent)> = Vec::new();

        for row in rows {
            let (seq, sync_uuid, op_raw, hlc_clock, payload_json, created_at_ms) =
                row.map_err(|err| StorageError::database(err.to_string()))?;
            if seq > max_seq {
                max_seq = seq;
            }
            if sync_uuid.trim().is_empty() {
                continue;
            }
            if sync_uuid.starts_with(GROUP_SYNC_OP_UUID_PREFIX) {
                let group_op =
                    serde_json::from_str::<SyncGroupOp>(&payload_json).map_err(|err| {
                        StorageError::database(format!(
                            "corrupt outbound sync group op seq={seq} uuid={sync_uuid}: {err}"
                        ))
                    })?;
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
        Ok((by_uuid, group_events, max_seq))
    }

    /// Probes which coalesced UUIDs already had an upsert before the local push watermark.
    fn load_previously_synced_uuids(
        &self,
        conn: &Connection,
        by_uuid: &BTreeMap<String, CoalescedOplogEntry>,
        prior_pushed_seq: i64,
    ) -> Result<BTreeMap<String, bool>, StorageError> {
        // An item is "previously synced" only when an Upsert row for its `sync_uuid` was already
        // covered by the local push watermark in an earlier successful sync run. Later oplog rows
        // may carry only Metadata edits or an Upsert followed by OTP derivation, so we cannot rely
        // on the current window's `saw_upsert`/`latest_op`; newly captured OTP items (Upsert after
        // the watermark) must stay local-only.
        //
        let mut previously_synced_uuids: BTreeMap<String, bool> = BTreeMap::new();
        if prior_pushed_seq > 0 {
            let mut exists_stmt = conn
                .prepare(
                    "SELECT 1 FROM sync_oplog
                     WHERE sync_uuid = ?1 AND op_kind = 'upsert' AND seq <= ?2
                     LIMIT 1",
                )
                .map_err(|err| {
                    StorageError::database(format!("prepare prior upsert probe: {err}"))
                })?;
            for entry in by_uuid.values() {
                let exists = exists_stmt
                    .exists(params![entry.sync_uuid, prior_pushed_seq])
                    .map_err(|err| {
                        StorageError::database(format!(
                            "probe prior upsert for {}: {err}",
                            entry.sync_uuid
                        ))
                    })?;
                previously_synced_uuids.insert(entry.sync_uuid.clone(), exists);
            }
        }
        Ok(previously_synced_uuids)
    }

    /// Builds the stamped outbound event (tombstone, retraction, or upsert/metadata) for one entry.
    fn build_stamped_event_for_item(
        &self,
        entry: CoalescedOplogEntry,
        maybe_item: Option<ExportItemRow>,
        tags: Vec<String>,
        raw_formats: Vec<NewFormatRecord>,
        previously_synced: bool,
    ) -> Result<Option<(i64, SyncBatchEvent)>, StorageError> {
        match maybe_item {
            None => Ok(Some((
                entry.last_seq,
                SyncBatchEvent {
                    sync_uuid: entry.sync_uuid,
                    op_kind: SyncOpKind::Tombstone,
                    hlc_clock: entry.max_hlc,
                    created_at_ms: entry.latest_created_at_ms,
                    clip: None,
                    group_op: None,
                },
            ))),
            Some(item) if item.lifecycle == ClipLifecycleState::Tombstone => {
                let effective_hlc = if item.hlc_clock > entry.max_hlc {
                    item.hlc_clock
                } else {
                    entry.max_hlc
                };
                Ok(Some((
                    entry.last_seq,
                    SyncBatchEvent {
                        sync_uuid: entry.sync_uuid,
                        op_kind: SyncOpKind::Tombstone,
                        hlc_clock: effective_hlc,
                        created_at_ms: entry.latest_created_at_ms,
                        clip: None,
                        group_op: None,
                    },
                )))
            }
            Some(item)
                if !is_item_eligible_for_remote_sync(
                    item.kind,
                    item.lifecycle,
                    &item.meta_json,
                    item.derived_text.as_deref(),
                ) =>
            {
                // If a previously synced active clip was edited into an OTP code, emit a
                // tombstone so peers retract the older non-OTP copy. Newly captured OTP items
                // (their Upsert is at or after the push watermark) remain silently local.
                // Retraction depends on prior export, not on `latest_op`/`saw_upsert`:
                // in-place edits and re-copies emit Upsert and may be followed by Metadata.
                if matches!(item.lifecycle, ClipLifecycleState::Active)
                    && !matches!(item.kind, ClipKind::Files)
                    && item_is_otp_for_sync(&item.meta_json, item.derived_text.as_deref())
                    && previously_synced
                {
                    let effective_hlc = if item.hlc_clock > entry.max_hlc {
                        item.hlc_clock
                    } else {
                        entry.max_hlc
                    };
                    return Ok(Some((
                        entry.last_seq,
                        SyncBatchEvent {
                            sync_uuid: entry.sync_uuid,
                            op_kind: SyncOpKind::Tombstone,
                            hlc_clock: effective_hlc,
                            created_at_ms: entry.latest_created_at_ms,
                            clip: None,
                            group_op: None,
                        },
                    )));
                }
                Ok(None)
            }
            Some(item) => {
                let formats = self.export_canonical_formats_for_rows(&item, raw_formats)?;
                let effective_hlc = if item.hlc_clock > entry.max_hlc {
                    item.hlc_clock
                } else {
                    entry.max_hlc
                };
                let effective_op = if entry.saw_upsert || entry.latest_op == SyncOpKind::Upsert {
                    SyncOpKind::Upsert
                } else {
                    SyncOpKind::Metadata
                };

                Ok(Some((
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
                            is_favorite: item.is_favorite,
                            pin_order: item.pin_order,
                            meta_json: sanitize_meta_json_for_sync(&item.meta_json),
                            created_at: item.created_at,
                            updated_at: item.updated_at,
                            formats,
                        }),
                        group_op: None,
                    },
                )))
            }
        }
    }

    fn export_canonical_formats_for_rows(
        &self,
        item: &ExportItemRow,
        mut raw_formats: Vec<NewFormatRecord>,
    ) -> Result<Vec<SyncFormatPayload>, StorageError> {
        if raw_formats.is_empty() && matches!(item.kind, ClipKind::Text | ClipKind::RichText) {
            raw_formats.push(NewFormatRecord::canonical_inline(
                cbx_domain::CANONICAL_MIME_TEXT_PLAIN,
                item.search_text.as_bytes().to_vec(),
            ));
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

fn sql_placeholders(count: usize) -> String {
    vec!["?"; count].join(",")
}

fn load_export_items_by_uuids_conn(
    conn: &Connection,
    uuids: &[String],
) -> Result<BTreeMap<String, ExportItemRow>, StorageError> {
    let mut out = BTreeMap::new();
    for chunk in uuids.chunks(400) {
        let sql = format!(
            "SELECT c.sync_uuid, c.id, c.content_hash, c.kind, c.detected_subtype, c.detected_lang,
                    c.preview_text, c.search_text, c.pinyin_index, c.ocr_text, c.alias,
                    c.derived_text, c.is_pinned, c.pin_order, g.name, c.meta_json,
                    c.created_at, c.updated_at, c.lifecycle_state, c.hlc_clock
             FROM clip_items c
             LEFT JOIN groups g ON g.id = c.group_id
             WHERE c.sync_uuid IN ({})",
            sql_placeholders(chunk.len())
        );
        let mut stmt = conn
            .prepare(&sql)
            .map_err(|err| StorageError::database(format!("prepare batch export items: {err}")))?;
        let rows = stmt
            .query_map(rusqlite::params_from_iter(chunk.iter()), |r| {
                let sync_uuid: String = r.get(0)?;
                let kind_raw: String = r.get(3)?;
                let subtype_raw: String = r.get(4)?;
                let pinned_i64: i64 = r.get(12)?;
                let lifecycle_raw: String = r.get(18)?;
                Ok((
                    sync_uuid,
                    ExportItemRow {
                        id: r.get(1)?,
                        content_hash: r.get(2)?,
                        kind: ClipKind::parse(&kind_raw).unwrap_or(ClipKind::Text),
                        subtype: SmartSubtype::parse(&subtype_raw),
                        detected_lang: r.get(5)?,
                        preview_text: r.get(6)?,
                        search_text: r.get(7)?,
                        pinyin_index: r.get(8)?,
                        ocr_text: r.get(9)?,
                        alias: r.get(10)?,
                        derived_text: r.get(11)?,
                        is_favorite: pinned_i64 != 0,
                        pin_order: r.get(13)?,
                        group_name: r.get(14)?,
                        meta_json: r.get(15)?,
                        created_at: r.get(16)?,
                        updated_at: r.get(17)?,
                        lifecycle: ClipLifecycleState::parse(&lifecycle_raw),
                        hlc_clock: r.get(19)?,
                    },
                ))
            })
            .map_err(|err| StorageError::database(format!("query batch export items: {err}")))?;
        for row in rows {
            let (uuid, item) = row.map_err(|err| StorageError::database(err.to_string()))?;
            out.insert(uuid, item);
        }
    }
    Ok(out)
}

fn load_item_tags_by_ids_conn(
    conn: &Connection,
    ids: &[i64],
) -> Result<BTreeMap<i64, Vec<String>>, StorageError> {
    let mut out: BTreeMap<i64, Vec<String>> = BTreeMap::new();
    for chunk in ids.chunks(400) {
        let sql = format!(
            "SELECT it.item_id, t.name
             FROM item_tags it
             JOIN tags t ON t.id = it.tag_id
             WHERE it.item_id IN ({})
             ORDER BY it.item_id ASC, t.name ASC",
            sql_placeholders(chunk.len())
        );
        let mut stmt = conn
            .prepare(&sql)
            .map_err(|err| StorageError::database(format!("prepare batch tags: {err}")))?;
        let rows = stmt
            .query_map(rusqlite::params_from_iter(chunk.iter()), |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
            })
            .map_err(|err| StorageError::database(format!("query batch tags: {err}")))?;
        for row in rows {
            let (id, name) = row.map_err(|err| StorageError::database(err.to_string()))?;
            out.entry(id).or_default().push(name);
        }
    }
    Ok(out)
}

fn load_canonical_formats_by_ids_conn(
    conn: &Connection,
    ids: &[i64],
) -> Result<BTreeMap<i64, Vec<NewFormatRecord>>, StorageError> {
    let mut out: BTreeMap<i64, Vec<NewFormatRecord>> = BTreeMap::new();
    for chunk in ids.chunks(400) {
        let sql = format!(
            "SELECT item_id, format_name, inline_data, blob_hash, byte_size
             FROM item_formats
             WHERE tier = 'canonical' AND item_id IN ({})
             ORDER BY item_id ASC, sort_order ASC, id ASC",
            sql_placeholders(chunk.len())
        );
        let mut stmt = conn.prepare(&sql).map_err(|err| {
            StorageError::database(format!("prepare batch canonical formats: {err}"))
        })?;
        let rows = stmt
            .query_map(rusqlite::params_from_iter(chunk.iter()), |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    NewFormatRecord {
                        tier: FormatTier::Canonical,
                        os_kind: None,
                        format_name: r.get(1)?,
                        inline_data: r.get(2)?,
                        blob_hash: r.get(3)?,
                        byte_size: r.get::<_, i64>(4)?.max(0) as u64,
                    },
                ))
            })
            .map_err(|err| {
                StorageError::database(format!("query batch canonical formats: {err}"))
            })?;
        for row in rows {
            let (id, format) = row.map_err(|err| StorageError::database(err.to_string()))?;
            out.entry(id).or_default().push(format);
        }
    }
    Ok(out)
}
