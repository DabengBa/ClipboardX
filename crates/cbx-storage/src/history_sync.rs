//! Causal, idempotent synchronization read/write primitives for [`HistoryStore`]:
//! - Platform-neutral [`SyncClipEnvelope`], [`SyncFormatPayload`], and [`SyncBatchEvent`] models
//!   that physically strip OS-specific `NativeRaw` streams and machine-local UI coordinates/hotkeys
//! - Stable per-repository node identity (`local_sync_node_id`) and monotonic watermark storage
//! - Coalesced `sync_oplog` batch export (`export_sync_events_since`)
//! - Echo-free HLC Last-Write-Wins remote event application (`apply_remote_sync_event`) with
//!   strict tombstone resurrection protection

use std::collections::{BTreeMap, BTreeSet};

use cbx_model::{
    CANONICAL_MIME_IMAGE_PNG, CANONICAL_MIME_TEXT_HTML, CANONICAL_MIME_TEXT_PLAIN,
    CANONICAL_MIME_TEXT_RTF, CANONICAL_MIME_URI_LIST, ClipKind, ClipLifecycleState, FormatTier,
    HlcTimestamp, SmartSubtype, StorageError, SyncOpKind, UuidV7, extract_visible_text_from_html,
};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::crypto::sha256_hex;
use crate::history_eviction_pool::{normalize_tag_input, resolve_or_insert_tag_tx};
use crate::history_formats::{
    NewFormatRecord, collect_item_format_blob_hashes_tx, derive_canonical_formats_from_columns,
    merge_missing_item_formats_tx, replace_item_formats_tx,
};
use crate::history_maintenance::shift_pin_neighbors;
use crate::history_repo::{HistoryStore, current_unix_ms};

/// Maximum inline byte budget (`64 KiB`) for canonical text/rich-text representations inside a
/// [`SyncFormatPayload`]; larger payloads and all `image/png` representations reference CAS blobs.
pub const SYNC_INLINE_FORMAT_MAX_BYTES: usize = 64 * 1024;

const SYNC_NODE_ID_META_KEY: &str = "sync_node_id";

/// Cross-platform canonical format representation carried inside a [`SyncClipEnvelope`].
///
/// Heterogeneous OS-private `FormatTier::NativeRaw` streams are never serialized into sync batches.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncFormatPayload {
    pub format_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inline_data: Option<Vec<u8>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blob_hash: Option<String>,
    pub byte_size: u64,
}

/// Complete platform-neutral clipboard item snapshot carried by non-delete [`SyncBatchEvent`]s.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncClipEnvelope {
    pub kind: ClipKind,
    pub content_hash: String,
    pub subtype: SmartSubtype,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detected_lang: Option<String>,
    pub preview_text: String,
    pub search_text: String,
    pub pinyin_index: String,
    pub ocr_text: String,
    pub alias: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub derived_text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_name: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    pub is_pinned: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pin_order: Option<i64>,
    pub meta_json: String,
    pub created_at: i64,
    pub updated_at: i64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub formats: Vec<SyncFormatPayload>,
}

/// Coalesced incremental synchronization event exported from `sync_oplog`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncBatchEvent {
    pub sync_uuid: String,
    pub op_kind: SyncOpKind,
    pub hlc_clock: String,
    pub created_at_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clip: Option<SyncClipEnvelope>,
}

impl SyncBatchEvent {
    /// Collects deduplicated CAS `blob_hash` digests referenced by this event's canonical formats.
    pub fn referenced_blob_hashes(&self) -> Vec<String> {
        let Some(ref clip) = self.clip else {
            return Vec::new();
        };
        let mut set = BTreeSet::new();
        for fmt in &clip.formats {
            if let Some(ref hash) = fmt.blob_hash
                && !hash.is_empty()
            {
                set.insert(hash.clone());
            }
        }
        set.into_iter().collect()
    }
}

/// Collects all unique CAS `blob_hash` digests referenced across a slice of [`SyncBatchEvent`]s.
pub fn collect_sync_batch_blob_hashes(events: &[SyncBatchEvent]) -> Vec<String> {
    let mut set = BTreeSet::new();
    for ev in events {
        if let Some(ref clip) = ev.clip {
            for fmt in &clip.formats {
                if let Some(ref hash) = fmt.blob_hash
                    && !hash.is_empty()
                {
                    set.insert(hash.clone());
                }
            }
        }
    }
    set.into_iter().collect()
}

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

fn parse_sync_op_kind(raw: &str) -> SyncOpKind {
    match raw.trim() {
        "tombstone" | "delete" => SyncOpKind::Tombstone,
        "metadata" => SyncOpKind::Metadata,
        _ => SyncOpKind::Upsert,
    }
}

/// Strips any machine-local window geometry, OS handle, or global shortcut keys if ever present in
/// `meta_json` while preserving pure content descriptors (`width`, `height`, `chars`, `lines`, etc.).
pub fn sanitize_meta_json_for_sync(raw: &str) -> String {
    let Ok(Value::Object(mut map)) = serde_json::from_str::<Value>(raw) else {
        return "{}".to_owned();
    };
    const FORBIDDEN_MACHINE_KEYS: &[&str] = &[
        cbx_model::META_KEY_SOURCE_WINDOW_TITLE,
        "window_origin",
        "remembered_window_origin",
        "window_bounds",
        "window_rect",
        "window_handle",
        "hwnd",
        "hotkey",
        "toggle_hotkey",
        "compact_hotkey",
        "pause_hotkey",
        "queue_paste_hotkey",
    ];
    for key in FORBIDDEN_MACHINE_KEYS {
        map.remove(*key);
    }
    Value::Object(map).to_string()
}

impl HistoryStore {
    /// Reads the stable 16-character lowercase hex synchronization node ID from `schema_meta`,
    /// generating and persisting one via [`UuidV7`] if not yet initialized.
    pub fn local_sync_node_id(&self) -> Result<String, StorageError> {
        let mut conn = self.lock_conn()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|err| StorageError::Database(format!("local_sync_node_id tx: {err}")))?;

        let existing: Option<String> = tx
            .query_row(
                "SELECT value FROM schema_meta WHERE key = ?1",
                params![SYNC_NODE_ID_META_KEY],
                |r| r.get(0),
            )
            .optional()
            .map_err(|err| StorageError::Database(format!("read sync_node_id: {err}")))?;

        if let Some(id) =
            existing.filter(|s| s.len() == 16 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            return Ok(id.to_ascii_lowercase());
        }

        let uuid = UuidV7::generate(current_unix_ms());
        let digest = sha256_hex(uuid.as_bytes());
        let node_id = digest[..16].to_owned();

        tx.execute(
            "INSERT OR REPLACE INTO schema_meta (key, value) VALUES (?1, ?2)",
            params![SYNC_NODE_ID_META_KEY, node_id],
        )
        .map_err(|err| StorageError::Database(format!("persist sync_node_id: {err}")))?;
        tx.commit()
            .map_err(|err| StorageError::Database(format!("commit sync_node_id: {err}")))?;
        Ok(node_id)
    }

    /// Reads a monotonic synchronization sequence watermark from `schema_meta`, defaulting to `0`
    /// when `key` has not been recorded yet.
    pub fn get_sync_watermark(&self, key: &str) -> Result<i64, StorageError> {
        let trimmed = key.trim();
        if trimmed.is_empty() {
            return Err(StorageError::Database(
                "sync watermark key cannot be empty".to_owned(),
            ));
        }
        let conn = self.lock_conn()?;
        let raw: Option<String> = conn
            .query_row(
                "SELECT value FROM schema_meta WHERE key = ?1",
                params![trimmed],
                |r| r.get(0),
            )
            .optional()
            .map_err(|err| {
                StorageError::Database(format!("read sync watermark {trimmed}: {err}"))
            })?;

        match raw {
            None => Ok(0),
            Some(val) => val.trim().parse::<i64>().map_err(|err| {
                StorageError::Database(format!("invalid sync watermark {trimmed}={val:?}: {err}"))
            }),
        }
    }

    /// Persists a synchronization sequence watermark into `schema_meta`.
    pub fn set_sync_watermark(&self, key: &str, seq: i64) -> Result<(), StorageError> {
        let trimmed = key.trim();
        if trimmed.is_empty() {
            return Err(StorageError::Database(
                "sync watermark key cannot be empty".to_owned(),
            ));
        }
        let conn = self.lock_conn()?;
        conn.execute(
            "INSERT OR REPLACE INTO schema_meta (key, value) VALUES (?1, ?2)",
            params![trimmed, seq.to_string()],
        )
        .map_err(|err| StorageError::Database(format!("write sync watermark {trimmed}: {err}")))?;
        Ok(())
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
        limit: usize,
    ) -> Result<(Vec<SyncBatchEvent>, i64), StorageError> {
        if limit == 0 {
            return Ok((Vec::new(), after_seq));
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
            .map_err(|err| StorageError::Database(format!("prepare export_sync_events: {err}")))?;

        let rows = stmt
            .query_map(params![after_seq, limit as i64], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, i64>(4)?,
                ))
            })
            .map_err(|err| StorageError::Database(format!("query export_sync_events: {err}")))?;

        let mut max_seq = after_seq;
        let mut by_uuid: BTreeMap<String, CoalescedOplogEntry> = BTreeMap::new();

        for row in rows {
            let (seq, sync_uuid, op_raw, hlc_clock, created_at_ms) =
                row.map_err(|err| StorageError::Database(err.to_string()))?;
            if seq > max_seq {
                max_seq = seq;
            }
            if sync_uuid.trim().is_empty() {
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

        if by_uuid.is_empty() {
            return Ok((Vec::new(), max_seq));
        }

        let mut ordered_entries: Vec<CoalescedOplogEntry> = by_uuid.into_values().collect();
        ordered_entries.sort_by(|a, b| {
            a.max_hlc
                .cmp(&b.max_hlc)
                .then_with(|| a.last_seq.cmp(&b.last_seq))
        });

        let mut events = Vec::with_capacity(ordered_entries.len());
        for entry in ordered_entries {
            let maybe_item = load_export_item_by_uuid_conn(&conn, &entry.sync_uuid)?;
            match maybe_item {
                None => {
                    events.push(SyncBatchEvent {
                        sync_uuid: entry.sync_uuid,
                        op_kind: SyncOpKind::Tombstone,
                        hlc_clock: entry.max_hlc,
                        created_at_ms: entry.latest_created_at_ms,
                        clip: None,
                    });
                }
                Some(item) if item.lifecycle == ClipLifecycleState::Tombstone => {
                    let effective_hlc = if item.hlc_clock > entry.max_hlc {
                        item.hlc_clock
                    } else {
                        entry.max_hlc
                    };
                    events.push(SyncBatchEvent {
                        sync_uuid: entry.sync_uuid,
                        op_kind: SyncOpKind::Tombstone,
                        hlc_clock: effective_hlc,
                        created_at_ms: entry.latest_created_at_ms,
                        clip: None,
                    });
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

                    events.push(SyncBatchEvent {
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
                    });
                }
            }
        }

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
                // Strict anti-resurrection invariant: local tombstone with `hlc >= remote_hlc`
                // must never be resurrected under any circumstance.
                if existing.lifecycle == ClipLifecycleState::Tombstone
                    && existing.hlc_clock.as_str() >= canonical_remote_hlc.as_str()
                {
                    return Ok(false);
                }

                // Idempotent / LWW guard: ignore stale or already-applied events.
                if existing.hlc_clock.as_str() >= canonical_remote_hlc.as_str() {
                    return Ok(false);
                }

                let mut stale_blobs = BTreeSet::new();
                let mut old_pin = existing.pin_order;
                // Resolve potential UNIQUE(content_hash) collision if another distinct row holds
                // `clip.content_hash`.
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
                }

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
                // Record a silent tombstone guard row so an out-of-order older Upsert for this
                // `sync_uuid` arriving later cannot resurrect the deleted item.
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

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    use cbx_model::{BlobStorePort, FilterTab, OsKind};

    use super::*;
    use crate::crypto::BlobStore;
    use crate::history_repo::NewClipRecord;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    struct TempDirGuard {
        path: PathBuf,
    }

    impl TempDirGuard {
        fn new(label: &str) -> std::io::Result<Self> {
            let path = std::env::temp_dir().join(format!(
                "cbx_hist_sync_{label}_{}_{}",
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

    #[test]
    fn node_id_watermarks_native_stripping_lww_and_tombstone_anti_resurrection() -> TestResult {
        let dir_a = TempDirGuard::new("node_a")?;
        let dir_b = TempDirGuard::new("node_b")?;
        let blobs_a: Arc<dyn BlobStorePort> = Arc::new(BlobStore::new(dir_a.path().join("blobs"))?);
        let blobs_b: Arc<dyn BlobStorePort> = Arc::new(BlobStore::new(dir_b.path().join("blobs"))?);
        let store_a = HistoryStore::open(&dir_a.path().join("history.db"), blobs_a)?;
        let store_b = HistoryStore::open(&dir_b.path().join("history.db"), blobs_b)?;

        let node_a1 = store_a.local_sync_node_id()?;
        let node_a2 = store_a.local_sync_node_id()?;
        assert_eq!(node_a1.len(), 16);
        assert_eq!(node_a1, node_a2);
        assert_ne!(node_a1, store_b.local_sync_node_id()?);

        assert_eq!(store_a.get_sync_watermark("sync_local_pushed_seq")?, 0);
        store_a.set_sync_watermark("sync_local_pushed_seq", 42)?;
        assert_eq!(store_a.get_sync_watermark("sync_local_pushed_seq")?, 42);

        // Insert rich text + Windows NativeRaw format + machine meta keys on store A.
        let plain = "cross-device synced rich snippet";
        let html = "<b>cross-device synced rich snippet</b>";
        let rich_json = json!({ "plain": plain, "html": html, "rtf": null }).to_string();
        let rec = NewClipRecord {
            content_hash: sha256_hex(rich_json.as_bytes()),
            kind: ClipKind::RichText,
            subtype: SmartSubtype::Plain,
            detected_lang: None,
            preview_text: plain.to_owned(),
            search_text: plain.to_owned(),
            pinyin_index: String::new(),
            payload_inline: Some(rich_json),
            blob_ref: None,
            thumb_ref: None,
            meta_json: json!({
                "chars": plain.len(),
                "source_window_title": "Confidential Spec - Google Chrome",
                "window_origin": [120, 340],
                "toggle_hotkey": "Alt+V"
            })
            .to_string(),
            source_app_name: Some("Editor".to_owned()),
            source_app_id: None,
            byte_size: plain.len() as u64,
            timestamp_ms: 1_000,
            formats: vec![
                NewFormatRecord::canonical_inline(
                    CANONICAL_MIME_TEXT_PLAIN,
                    plain.as_bytes().to_vec(),
                ),
                NewFormatRecord::canonical_inline(
                    CANONICAL_MIME_TEXT_HTML,
                    html.as_bytes().to_vec(),
                ),
                NewFormatRecord::native_inline(
                    OsKind::Windows,
                    "Biff12",
                    vec![0xDE, 0xAD, 0xBE, 0xEF],
                ),
            ],
        };
        let id_a = store_a.upsert_item(&rec)?;
        let grp_a = store_a.create_group("Architecture", 1_010)?;
        store_a.assign_group(id_a, Some(grp_a))?;
        store_a.set_item_tags(id_a, &["#sync".to_owned(), "#rust".to_owned()], 1_020)?;
        store_a.update_alias(id_a, "important note")?;

        let (exported, max_seq) = store_a.export_sync_events_since(0, 100)?;
        assert!(max_seq >= 4);
        assert_eq!(
            exported.len(),
            1,
            "multiple oplogs for same UUID must coalesce"
        );

        let ev = &exported[0];
        let clip = ev.clip.as_ref().ok_or("expected clip envelope")?;
        assert_eq!(clip.formats.len(), 2, "NativeRaw stream must be stripped");
        assert!(clip.formats.iter().all(|f| f.format_name != "Biff12"));
        assert!(!clip.meta_json.contains("source_window_title"));
        assert!(!clip.meta_json.contains("window_origin"));
        assert!(!clip.meta_json.contains("toggle_hotkey"));
        assert_eq!(clip.group_name.as_deref(), Some("Architecture"));
        assert_eq!(clip.tags, vec!["rust".to_owned(), "sync".to_owned()]);

        // Apply on store B -> zero echo oplog entries produced on store B!
        assert!(store_b.apply_remote_sync_event(ev, 2_000)?);
        assert!(
            !store_b.apply_remote_sync_event(ev, 2_001)?,
            "re-apply must be idempotent"
        );
        assert!(store_b.list_sync_oplog_since(0, 10)?.is_empty());

        let rows_b = store_b.query_summary_rows_only(FilterTab::All, None, false, 10)?;
        assert_eq!(rows_b.len(), 1);
        assert_eq!(rows_b[0].alias, "important note");
        assert_eq!(rows_b[0].tags, vec!["rust".to_owned(), "sync".to_owned()]);
        assert!(!rows_b[0].has_native_formats);
        assert_eq!(store_b.list_groups()?[0].name, "Architecture");

        // Delete on store B -> local tombstone must reject stale resurrection!
        store_b.delete_item(rows_b[0].id)?;
        assert!(!store_b.apply_remote_sync_event(ev, 3_000)?);
        assert_eq!(store_b.total_count()?, 0);

        Ok(())
    }
}
