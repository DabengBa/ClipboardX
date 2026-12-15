//! Standard plaintext SQLite 3 clipboard history write repository, one-time legacy encrypted
//! database migration hook, deduplication, tombstone soft-deletion, in-place record updates,
//! synchronization oplog recording, and archive imports.

use std::collections::{BTreeSet, HashMap};
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use cbx_model::{
    BlobStorePort, ClipItemId, ClipKind, ClipLifecycleState, ClipSummary, GroupId, HlcClock,
    HlcTimestamp, SmartSubtype, StorageError, SyncOpKind, UuidV7,
};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde_json::json;

use crate::crypto::{BlobStore, CryptoKeys};
pub use crate::history_formats::NewFormatRecord;
use crate::history_formats::{
    append_sync_oplog_tx, collect_item_format_blob_hashes_tx, merge_missing_item_formats_tx,
    replace_item_formats_tx, resolve_effective_formats,
};
use crate::history_maintenance::shift_pin_neighbors;
use crate::history_queries::{SUMMARY_SELECT_COLUMNS, map_summary_row};
use crate::legacy_decrypt::{
    is_plaintext_or_new_sqlite_file, migrate_legacy_history_db_to_plaintext,
};
use crate::migrations::migrate_history_db;

const MAX_TRACKED_PASTE_APPS: usize = 32;
const SQLITE_BUSY_TIMEOUT_MS: u64 = 5_000;

/// Input record produced by the content parser engine before persistence.
#[derive(Debug, Clone)]
pub struct NewClipRecord {
    pub content_hash: String,
    pub kind: ClipKind,
    pub subtype: SmartSubtype,
    pub detected_lang: Option<String>,
    pub preview_text: String,
    pub search_text: String,
    pub pinyin_index: String,
    pub payload_inline: Option<String>,
    pub blob_ref: Option<String>,
    pub thumb_ref: Option<String>,
    pub meta_json: String,
    pub source_app_name: Option<String>,
    pub source_app_id: Option<String>,
    pub byte_size: u64,
    pub timestamp_ms: i64,
    pub formats: Vec<NewFormatRecord>,
}

/// Metadata options used when importing an archived record idempotently.
#[derive(Debug, Clone, Copy)]
pub struct ImportClipOptions<'a> {
    pub is_pinned: bool,
    pub pin_order: Option<i64>,
    pub group_id: Option<GroupId>,
    pub alias: &'a str,
    pub ocr_text: &'a str,
    pub created_at_ms: i64,
}

/// Standard plaintext SQLite 3 history repository (`history.db`).
#[derive(Clone)]
pub struct HistoryStore {
    conn: Arc<Mutex<Connection>>,
    blobs: Arc<dyn BlobStorePort>,
    hlc: Arc<HlcClock>,
}

impl HistoryStore {
    /// Opens (or creates) a standard plaintext SQLite 3 `history.db` directly with zero OS keyring
    /// involvement and strict in-memory temporary tables (`PRAGMA temp_store = MEMORY`).
    ///
    /// Rejects non-plaintext legacy encrypted files; production startup should call
    /// [`Self::open_with_legacy_migration`] to perform automatic one-time shadow decryption.
    pub fn open(db_path: &Path, blobs: Arc<dyn BlobStorePort>) -> Result<Self, StorageError> {
        if let Some(parent) = db_path.parent() {
            std::fs::create_dir_all(parent).map_err(|err| {
                StorageError::Database(format!("create db directory failed: {err}"))
            })?;
        }

        if !is_plaintext_or_new_sqlite_file(db_path)? {
            return Err(StorageError::Crypto(
                "history.db is a legacy encrypted database; open via open_with_legacy_migration"
                    .to_owned(),
            ));
        }

        let conn = Connection::open(db_path)
            .map_err(|err| StorageError::Database(format!("open sqlite failed: {err}")))?;
        conn.busy_timeout(Duration::from_millis(SQLITE_BUSY_TIMEOUT_MS))
            .map_err(|err| {
                StorageError::Database(format!("set history.db busy_timeout failed: {err}"))
            })?;

        let pragma_sql = format!(
            "PRAGMA busy_timeout = {SQLITE_BUSY_TIMEOUT_MS}; PRAGMA auto_vacuum = INCREMENTAL; PRAGMA journal_mode = WAL; PRAGMA wal_autocheckpoint = {}; PRAGMA journal_size_limit = {}; PRAGMA synchronous = NORMAL; PRAGMA foreign_keys = ON; PRAGMA cache_size = -512; PRAGMA temp_store = MEMORY;",
            crate::SQLITE_WAL_AUTOCHECKPOINT_PAGES,
            crate::SQLITE_JOURNAL_SIZE_LIMIT_BYTES
        );
        conn.execute_batch(&pragma_sql).map_err(|err| {
            StorageError::Database(format!(
                "configure plaintext history.db pragmas failed: {err}"
            ))
        })?;

        let _: i64 = conn
            .query_row("SELECT count(*) FROM sqlite_master", [], |r| r.get(0))
            .map_err(|err| {
                StorageError::Database(format!("verify plaintext history.db header failed: {err}"))
            })?;

        migrate_history_db(&conn)?;

        let hlc = Arc::new(HlcClock::default());
        seed_hlc_from_existing_records(&conn, &hlc);

        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            blobs,
            hlc,
        })
    }

    /// Opens a standard plaintext `history.db` directly in 0ms without invoking `load_legacy_keys`,
    /// or performs a one-time crash-safe shadow decryption migration when `db_path` lacks the
    /// 16-byte `"SQLite format 3\0"` plaintext header.
    ///
    /// Returns `(store, migrated_from_legacy_encrypted)`.
    pub fn open_with_legacy_migration(
        db_path: &Path,
        blobs: Arc<BlobStore>,
        load_legacy_keys: impl FnOnce() -> Result<CryptoKeys, StorageError>,
    ) -> Result<(Self, bool), StorageError> {
        if let Some(parent) = db_path.parent() {
            std::fs::create_dir_all(parent).map_err(|err| {
                StorageError::Database(format!("create db directory failed: {err}"))
            })?;
        }

        let migrated = if is_plaintext_or_new_sqlite_file(db_path)? {
            false
        } else {
            let legacy_keys = load_legacy_keys()?;
            migrate_legacy_history_db_to_plaintext(db_path, &blobs, &legacy_keys)?;
            true
        };

        let blobs_port: Arc<dyn BlobStorePort> = blobs;
        let store = Self::open(db_path, blobs_port)?;
        Ok((store, migrated))
    }

    /// Returns the attached content-addressed blob store port.
    pub fn blobs(&self) -> &Arc<dyn BlobStorePort> {
        &self.blobs
    }

    /// Queries SQLite's `PRAGMA data_version`, which increments whenever any *other* database
    /// connection (e.g. the thin background daemon or sibling worker) commits changes to
    /// `history.db`, enabling `O(1)` skip of redundant full hot-index reloads.
    pub fn data_version(&self) -> Result<i64, StorageError> {
        let conn = self.lock_conn()?;
        conn.query_row("PRAGMA data_version", [], |row| row.get(0))
            .map_err(|err| {
                StorageError::Database(format!("query PRAGMA data_version failed: {err}"))
            })
    }

    /// Returns the monotonic Hybrid Logical Clock instance owned by this store.
    pub fn hlc_clock(&self) -> &Arc<HlcClock> {
        &self.hlc
    }

    pub(crate) fn next_hlc_sortable(&self, physical_now_ms: i64) -> String {
        self.hlc.tick_local(physical_now_ms).encode_sortable()
    }

    /// Queries the active SQLite connection's `PRAGMA temp_store` mode (`2` = `MEMORY`).
    pub fn pragma_temp_store(&self) -> Result<i64, StorageError> {
        let conn = self.lock_conn()?;
        conn.query_row("PRAGMA temp_store;", [], |r| r.get(0))
            .map_err(|err| StorageError::Database(format!("query temp_store failed: {err}")))
    }

    /// Checkpoints committed WAL frames into `history.db` and truncates the WAL journal file
    /// to zero bytes during synchronous OS shutdown/termination flush hooks.
    pub fn checkpoint_wal_truncate(&self) {
        if let Ok(conn) = self.lock_conn() {
            let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
        }
    }

    /// Fast-path deduplication check by `content_hash` over active items: when an existing active
    /// item matches, increments `use_count` (and bumps `updated_at` if `move_to_top` is `true`),
    /// advances `hlc_clock`, appends an `Upsert` synchronization oplog entry in the same
    /// transaction, and returns its updated [`ClipSummary`].
    pub fn touch_if_content_hash_exists(
        &self,
        content_hash: &str,
        now_ms: i64,
        move_to_top: bool,
    ) -> Result<Option<ClipSummary>, StorageError> {
        let mut conn = self.lock_conn()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|err| {
                StorageError::Database(format!("touch_if_content_hash_exists tx failed: {err}"))
            })?;
        let existing: Option<(i64, String, Option<i64>)> = tx
            .query_row(
                "SELECT id, COALESCE(sync_uuid, ''), pin_order
                 FROM clip_items
                 WHERE content_hash = ?1 AND lifecycle_state = 'active'",
                params![content_hash],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()
            .map_err(|err| {
                StorageError::Database(format!("touch_if_content_hash_exists lookup: {err}"))
            })?;

        let Some((id, existing_uuid, pin_order)) = existing else {
            return Ok(None);
        };

        let sync_uuid = if existing_uuid.is_empty() {
            UuidV7::generate(now_ms).to_string()
        } else {
            existing_uuid
        };
        let hlc = self.next_hlc_sortable(now_ms);

        if move_to_top {
            let bumped_at = if pin_order.is_none() {
                let max_other_unpinned: Option<i64> = tx
                    .query_row(
                        "SELECT updated_at
                         FROM clip_items
                         WHERE lifecycle_state = 'active' AND pin_order IS NULL AND id != ?1
                         ORDER BY updated_at DESC
                         LIMIT 1",
                        params![id],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(|err| {
                        StorageError::Database(format!(
                            "touch_if_content_hash_exists max unpinned: {err}"
                        ))
                    })?;
                max_other_unpinned.map_or(now_ms, |max_ts| now_ms.max(max_ts.saturating_add(1)))
            } else {
                now_ms
            };
            tx.execute(
                "UPDATE clip_items
                 SET updated_at = ?1,
                     use_count = use_count + 1,
                     sync_uuid = ?2,
                     hlc_clock = ?3
                 WHERE id = ?4",
                params![bumped_at, sync_uuid, hlc, id],
            )
            .map_err(|err| {
                StorageError::Database(format!("touch_if_content_hash_exists bump: {err}"))
            })?;
        } else {
            tx.execute(
                "UPDATE clip_items
                 SET use_count = use_count + 1,
                     sync_uuid = ?1,
                     hlc_clock = ?2
                 WHERE id = ?3",
                params![sync_uuid, hlc, id],
            )
            .map_err(|err| {
                StorageError::Database(format!("touch_if_content_hash_exists bump: {err}"))
            })?;
        }

        let oplog_json = json!({
            "content_hash": content_hash,
            "move_to_top": move_to_top,
        })
        .to_string();
        append_sync_oplog_tx(
            &tx,
            &sync_uuid,
            SyncOpKind::Upsert,
            &hlc,
            &oplog_json,
            now_ms,
        )?;

        let summary_sql = format!(
            "SELECT {SUMMARY_SELECT_COLUMNS}
             FROM clip_items c
             WHERE c.id = ?1 AND c.lifecycle_state = 'active'"
        );
        let summary = tx
            .query_row(&summary_sql, params![id], map_summary_row)
            .map_err(|err| {
                StorageError::Database(format!("touch_if_content_hash_exists summary: {err}"))
            })?;

        tx.commit().map_err(|err| {
            StorageError::Database(format!("touch_if_content_hash_exists commit: {err}"))
        })?;
        Ok(Some(summary))
    }

    /// Inserts a new item, resurrects a matching tombstoned item, or bumps an existing active
    /// duplicate (`content_hash`) inside a single SQLite transaction:
    /// - Preserves `is_pinned`, `pin_order`, `group_id`, `alias`, `ocr_text`, `derived_text`, and
    ///   `item_tags` on active duplicates while non-destructively merging missing `item_formats`.
    /// - Atomically records a `SyncOpKind::Upsert` entry inside `sync_oplog`.
    pub fn upsert_item(&self, rec: &NewClipRecord) -> Result<ClipItemId, StorageError> {
        Ok(self.ingest_record(rec, None, 0)?.id)
    }

    /// Records a paste or copy invocation for frecency and per-app contextual search ranking.
    /// When `move_to_top` is `true` and the item is not pinned (`pin_order IS NULL`), promotes its
    /// `updated_at` timestamp above all other unpinned active items while leaving pinned order untouched.
    /// Returns `true` if the item's `updated_at` was promoted to the top of the unpinned list.
    pub fn record_paste_usage(
        &self,
        id: ClipItemId,
        target_app_name: Option<&str>,
        now_ms: i64,
        move_to_top: bool,
    ) -> Result<bool, StorageError> {
        let mut conn = self.lock_conn()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|err| StorageError::Database(format!("record_paste_usage tx: {err}")))?;
        let row: Option<(String, Option<i64>)> = tx
            .query_row(
                "SELECT paste_apps_json, pin_order
                 FROM clip_items
                 WHERE id = ?1 AND lifecycle_state = 'active'",
                params![id.0],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(|err| StorageError::Database(format!("record_paste_usage lookup: {err}")))?;

        let Some((existing_json, pin_order)) = row else {
            return Err(StorageError::NotFound(id.to_string()));
        };

        let next_apps_json = update_paste_apps_json(&existing_json, target_app_name);
        let should_promote = move_to_top && pin_order.is_none();
        if should_promote {
            let max_other_unpinned: Option<i64> = tx
                .query_row(
                    "SELECT updated_at
                     FROM clip_items
                     WHERE lifecycle_state = 'active' AND pin_order IS NULL AND id != ?1
                     ORDER BY updated_at DESC
                     LIMIT 1",
                    params![id.0],
                    |r| r.get(0),
                )
                .optional()
                .map_err(|err| {
                    StorageError::Database(format!("record_paste_usage max unpinned: {err}"))
                })?;
            let promoted_at =
                max_other_unpinned.map_or(now_ms, |max_ts| now_ms.max(max_ts.saturating_add(1)));
            tx.execute(
                "UPDATE clip_items
                 SET paste_count = paste_count + 1,
                     last_pasted_at = ?1,
                     paste_apps_json = ?2,
                     updated_at = ?3
                 WHERE id = ?4 AND lifecycle_state = 'active'",
                params![now_ms, next_apps_json, promoted_at, id.0],
            )
            .map_err(|err| StorageError::Database(format!("record_paste_usage promote: {err}")))?;
        } else {
            tx.execute(
                "UPDATE clip_items
                 SET paste_count = paste_count + 1,
                     last_pasted_at = ?1,
                     paste_apps_json = ?2
                 WHERE id = ?3 AND lifecycle_state = 'active'",
                params![now_ms, next_apps_json, id.0],
            )
            .map_err(|err| StorageError::Database(format!("record_paste_usage update: {err}")))?;
        }
        tx.commit()
            .map_err(|err| StorageError::Database(format!("record_paste_usage commit: {err}")))?;
        Ok(should_promote)
    }

    /// Updates an active item's searchable alias/note and appends a `Metadata` sync oplog entry.
    pub fn update_alias(&self, id: ClipItemId, alias: &str) -> Result<(), StorageError> {
        let now_ms = current_unix_ms();
        let hlc = self.next_hlc_sortable(now_ms);
        let mut conn = self.lock_conn()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|err| StorageError::Database(format!("update_alias tx failed: {err}")))?;

        let sync_uuid: Option<String> = tx
            .query_row(
                "SELECT COALESCE(sync_uuid, '')
                 FROM clip_items
                 WHERE id = ?1 AND lifecycle_state = 'active'",
                params![id.0],
                |r| r.get(0),
            )
            .optional()
            .map_err(|err| StorageError::Database(format!("update_alias lookup: {err}")))?;

        let Some(sync_uuid) = sync_uuid else {
            return Err(StorageError::NotFound(id.to_string()));
        };

        tx.execute(
            "UPDATE clip_items SET alias = ?1, hlc_clock = ?2 WHERE id = ?3",
            params![alias, hlc, id.0],
        )
        .map_err(|err| StorageError::Database(format!("update_alias failed: {err}")))?;

        let payload = json!({ "field": "alias" }).to_string();
        append_sync_oplog_tx(
            &tx,
            &sync_uuid,
            SyncOpKind::Metadata,
            &hlc,
            &payload,
            now_ms,
        )?;
        tx.commit()
            .map_err(|err| StorageError::Database(format!("update_alias commit: {err}")))?;
        Ok(())
    }

    /// Updates an existing text/rich-text item's content in place, refreshing its subtype,
    /// preview, searchable text, pinyin index, inline/blob payload, and `1:N` `item_formats`.
    /// If another record already owns the resulting `content_hash`, merges cleanly inside a
    /// single transaction (tombstoning the merged source item) and returns the surviving ID.
    pub fn update_text_record(
        &self,
        id: ClipItemId,
        rec: &NewClipRecord,
    ) -> Result<ClipItemId, StorageError> {
        let effective_formats = resolve_effective_formats(rec);
        let (stale_blobs, duplicate_id): (BTreeSet<String>, Option<i64>) = {
            let mut conn = self.lock_conn()?;
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(|err| {
                    StorageError::Database(format!("update_text_record tx failed: {err}"))
                })?;
            let existing_meta: Option<(String, Option<String>, Option<i64>)> = tx
                .query_row(
                    "SELECT COALESCE(sync_uuid, ''), blob_ref, pin_order
                     FROM clip_items
                     WHERE id = ?1 AND lifecycle_state = 'active'",
                    params![id.0],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()
                .map_err(|err| StorageError::Database(format!("load old blob failed: {err}")))?;

            let Some((src_uuid, old_blob, old_pin_order)) = existing_meta else {
                return Err(StorageError::NotFound(id.to_string()));
            };

            let mut stale = BTreeSet::new();
            if let Some(b) = old_blob {
                stale.insert(b);
            }
            for h in collect_item_format_blob_hashes_tx(&tx, id.0)? {
                stale.insert(h);
            }

            let duplicate: Option<(i64, String, String)> = tx
                .query_row(
                    "SELECT id, COALESCE(sync_uuid, ''), lifecycle_state
                     FROM clip_items
                     WHERE content_hash = ?1 AND id != ?2",
                    params![rec.content_hash, id.0],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()
                .map_err(|err| StorageError::Database(format!("check dup hash failed: {err}")))?;

            if let Some((dup_id, dup_uuid_raw, dup_lifecycle)) = duplicate {
                let dup_uuid = if dup_uuid_raw.is_empty() {
                    UuidV7::generate(rec.timestamp_ms).to_string()
                } else {
                    dup_uuid_raw
                };
                let hlc_dup = self.next_hlc_sortable(rec.timestamp_ms);

                if ClipLifecycleState::parse(&dup_lifecycle) == ClipLifecycleState::Tombstone {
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
                             derived_text = NULL,
                             payload_inline = ?8,
                             blob_ref = ?9,
                             meta_json = ?10,
                             byte_size = ?11,
                             use_count = 1,
                             updated_at = ?12,
                             hlc_clock = ?13
                         WHERE id = ?14",
                        params![
                            dup_uuid,
                            rec.kind.as_str(),
                            rec.subtype.as_str(),
                            rec.detected_lang,
                            rec.preview_text,
                            rec.search_text,
                            rec.pinyin_index,
                            rec.payload_inline,
                            rec.blob_ref,
                            rec.meta_json,
                            rec.byte_size as i64,
                            rec.timestamp_ms,
                            hlc_dup,
                            dup_id,
                        ],
                    )
                    .map_err(|err| {
                        StorageError::Database(format!("resurrect dup item failed: {err}"))
                    })?;
                    replace_item_formats_tx(&tx, dup_id, &effective_formats)?;
                } else {
                    tx.execute(
                        "UPDATE clip_items
                         SET sync_uuid = ?1,
                             lifecycle_state = 'active',
                             deleted_at = NULL,
                             updated_at = ?2,
                             use_count = use_count + 1,
                             hlc_clock = ?3
                         WHERE id = ?4",
                        params![dup_uuid, rec.timestamp_ms, hlc_dup, dup_id],
                    )
                    .map_err(|err| {
                        StorageError::Database(format!("bump dup item failed: {err}"))
                    })?;
                    merge_missing_item_formats_tx(&tx, dup_id, &effective_formats)?;
                }

                let dup_payload = json!({ "content_hash": rec.content_hash }).to_string();
                append_sync_oplog_tx(
                    &tx,
                    &dup_uuid,
                    SyncOpKind::Upsert,
                    &hlc_dup,
                    &dup_payload,
                    rec.timestamp_ms,
                )?;

                let hlc_src = self.next_hlc_sortable(rec.timestamp_ms);
                for h in tombstone_item_tx(&tx, id.0, &src_uuid, &hlc_src, rec.timestamp_ms)? {
                    stale.insert(h);
                }
                shift_pin_neighbors(&tx, old_pin_order, None)?;
                tx.commit().map_err(|err| {
                    StorageError::Database(format!("update_text_record commit failed: {err}"))
                })?;
                (stale, Some(dup_id))
            } else {
                let hlc = self.next_hlc_sortable(rec.timestamp_ms);
                tx.execute(
                    "UPDATE clip_items
                     SET content_hash = ?1,
                         kind = ?2,
                         detected_subtype = ?3,
                         detected_lang = ?4,
                         preview_text = ?5,
                         search_text = ?6,
                         pinyin_index = ?7,
                         derived_text = NULL,
                         payload_inline = ?8,
                         blob_ref = ?9,
                         meta_json = ?10,
                         byte_size = ?11,
                         updated_at = ?12,
                         hlc_clock = ?13
                     WHERE id = ?14",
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
                        rec.meta_json,
                        rec.byte_size as i64,
                        rec.timestamp_ms,
                        hlc,
                        id.0,
                    ],
                )
                .map_err(|err| {
                    StorageError::Database(format!("update_text_record failed: {err}"))
                })?;

                replace_item_formats_tx(&tx, id.0, &effective_formats)?;
                let oplog_payload = json!({ "content_hash": rec.content_hash }).to_string();
                append_sync_oplog_tx(
                    &tx,
                    &src_uuid,
                    SyncOpKind::Upsert,
                    &hlc,
                    &oplog_payload,
                    rec.timestamp_ms,
                )?;
                tx.commit().map_err(|err| {
                    StorageError::Database(format!("update_text_record commit failed: {err}"))
                })?;
                (stale, None)
            }
        };

        for old_ref in stale_blobs {
            self.gc_blob_if_unreferenced(&old_ref)?;
        }

        Ok(ClipItemId(duplicate_id.unwrap_or(id.0)))
    }

    /// Persists recognized OCR text for an active image item, keeping the FTS5 index synchronized
    /// and appending a `Metadata` oplog entry in the same transaction.
    pub fn update_ocr_text(&self, id: ClipItemId, ocr_text: &str) -> Result<(), StorageError> {
        let now_ms = current_unix_ms();
        let hlc = self.next_hlc_sortable(now_ms);
        let mut conn = self.lock_conn()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|err| StorageError::Database(format!("update_ocr_text tx failed: {err}")))?;

        let sync_uuid: Option<String> = tx
            .query_row(
                "SELECT COALESCE(sync_uuid, '')
                 FROM clip_items
                 WHERE id = ?1 AND lifecycle_state = 'active'",
                params![id.0],
                |r| r.get(0),
            )
            .optional()
            .map_err(|err| StorageError::Database(format!("update_ocr_text lookup: {err}")))?;

        let Some(sync_uuid) = sync_uuid else {
            return Err(StorageError::NotFound(id.to_string()));
        };

        tx.execute(
            "UPDATE clip_items SET ocr_text = ?1, hlc_clock = ?2 WHERE id = ?3",
            params![ocr_text.trim(), hlc, id.0],
        )
        .map_err(|err| StorageError::Database(format!("update_ocr_text failed: {err}")))?;

        let payload = json!({ "field": "ocr_text" }).to_string();
        append_sync_oplog_tx(
            &tx,
            &sync_uuid,
            SyncOpKind::Metadata,
            &hlc,
            &payload,
            now_ms,
        )?;
        tx.commit()
            .map_err(|err| StorageError::Database(format!("update_ocr_text commit: {err}")))?;
        Ok(())
    }

    /// Inserts an archived record idempotently by `content_hash`, resurrecting tombstoned rows or
    /// preserving existing active metadata while filling blanks.
    /// Returns `Ok(true)` if inserted or resurrected as an active row, or `Ok(false)` if merged/skipped.
    pub fn import_item_with_options(
        &self,
        rec: &NewClipRecord,
        opts: &ImportClipOptions<'_>,
    ) -> Result<bool, StorageError> {
        Ok(self.import_item_returning_id(rec, opts)?.1)
    }

    /// Inserts or resurrects an archived record idempotently by `content_hash`, returning both the
    /// exact [`ClipItemId`] and whether a new/resurrected active row was created (`O(1)`).
    pub fn import_item_returning_id(
        &self,
        rec: &NewClipRecord,
        opts: &ImportClipOptions<'_>,
    ) -> Result<(ClipItemId, bool), StorageError> {
        let effective_formats = resolve_effective_formats(rec);
        let hlc = self.next_hlc_sortable(rec.timestamp_ms);
        let mut conn = self.lock_conn()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|err| StorageError::Database(format!("import tx failed: {err}")))?;

        let existing: Option<(i64, String, String, String, String, Option<i64>)> = tx
            .query_row(
                "SELECT id, COALESCE(sync_uuid, ''), lifecycle_state, alias, ocr_text, pin_order
                 FROM clip_items
                 WHERE content_hash = ?1",
                params![rec.content_hash],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                    ))
                },
            )
            .optional()
            .map_err(|err| StorageError::Database(format!("import lookup failed: {err}")))?;

        if let Some((id, cur_uuid, lifecycle_raw, cur_alias, cur_ocr, cur_pin_order)) = existing {
            let sync_uuid = if cur_uuid.is_empty() {
                UuidV7::generate(opts.created_at_ms).to_string()
            } else {
                cur_uuid
            };

            if ClipLifecycleState::parse(&lifecycle_raw) == ClipLifecycleState::Tombstone {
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
                         ocr_text = ?8,
                         alias = ?9,
                         derived_text = NULL,
                         payload_inline = ?10,
                         blob_ref = ?11,
                         thumb_ref = ?12,
                         meta_json = ?13,
                         source_app_name = ?14,
                         source_app_id = ?15,
                         is_pinned = ?16,
                         pin_order = ?17,
                         group_id = ?18,
                         byte_size = ?19,
                         created_at = ?20,
                         updated_at = ?21,
                         hlc_clock = ?22
                     WHERE id = ?23",
                    params![
                        sync_uuid,
                        rec.kind.as_str(),
                        rec.subtype.as_str(),
                        rec.detected_lang,
                        rec.preview_text,
                        rec.search_text,
                        rec.pinyin_index,
                        opts.ocr_text,
                        opts.alias,
                        rec.payload_inline,
                        rec.blob_ref,
                        rec.thumb_ref,
                        rec.meta_json,
                        rec.source_app_name,
                        rec.source_app_id,
                        i64::from(opts.is_pinned),
                        shift_pin_neighbors(&tx, None, opts.pin_order)?,
                        opts.group_id.map(|g| g.0),
                        rec.byte_size as i64,
                        opts.created_at_ms,
                        rec.timestamp_ms,
                        hlc,
                        id,
                    ],
                )
                .map_err(|err| {
                    StorageError::Database(format!("import resurrect tombstone failed: {err}"))
                })?;

                replace_item_formats_tx(&tx, id, &effective_formats)?;
                let payload = json!({ "content_hash": rec.content_hash }).to_string();
                append_sync_oplog_tx(
                    &tx,
                    &sync_uuid,
                    SyncOpKind::Upsert,
                    &hlc,
                    &payload,
                    rec.timestamp_ms,
                )?;
                tx.commit()
                    .map_err(|err| StorageError::Database(format!("import commit: {err}")))?;
                return Ok((ClipItemId(id), true));
            }

            let was_pending =
                ClipLifecycleState::parse(&lifecycle_raw) == ClipLifecycleState::PendingEviction;
            let next_alias = if cur_alias.is_empty() {
                opts.alias
            } else {
                &cur_alias
            };
            let next_ocr = if cur_ocr.is_empty() {
                opts.ocr_text
            } else {
                &cur_ocr
            };
            let next_pin_order =
                shift_pin_neighbors(&tx, cur_pin_order, cur_pin_order.or(opts.pin_order))?;
            merge_missing_item_formats_tx(&tx, id, &effective_formats)?;
            if was_pending
                || next_alias != cur_alias
                || next_ocr != cur_ocr
                || next_pin_order != cur_pin_order
            {
                tx.execute(
                    "UPDATE clip_items
                     SET lifecycle_state = 'active',
                         deleted_at = NULL,
                         alias = ?1,
                         ocr_text = ?2,
                         pin_order = ?3,
                         hlc_clock = ?4
                     WHERE id = ?5",
                    params![next_alias, next_ocr, next_pin_order, hlc, id],
                )
                .map_err(|err| StorageError::Database(format!("import merge failed: {err}")))?;
                let payload = json!({ "field": "import_merge" }).to_string();
                append_sync_oplog_tx(
                    &tx,
                    &sync_uuid,
                    SyncOpKind::Metadata,
                    &hlc,
                    &payload,
                    rec.timestamp_ms,
                )?;
            }
            tx.commit()
                .map_err(|err| StorageError::Database(format!("import merge commit: {err}")))?;
            return Ok((ClipItemId(id), was_pending));
        }

        let sync_uuid = UuidV7::generate(opts.created_at_ms).to_string();
        tx.execute(
            "INSERT INTO clip_items (
                content_hash, kind, detected_subtype, detected_lang,
                preview_text, search_text, pinyin_index, ocr_text, alias,
                payload_inline, blob_ref, thumb_ref, meta_json,
                source_app_name, source_app_id, is_pinned, pin_order, group_id,
                byte_size, created_at, updated_at,
                sync_uuid, lifecycle_state, hlc_clock
            ) VALUES (
                ?1, ?2, ?3, ?4,
                ?5, ?6, ?7, ?8, ?9,
                ?10, ?11, ?12, ?13,
                ?14, ?15, ?16, ?17, ?18,
                ?19, ?20, ?21,
                ?22, 'active', ?23
            )",
            params![
                rec.content_hash,
                rec.kind.as_str(),
                rec.subtype.as_str(),
                rec.detected_lang,
                rec.preview_text,
                rec.search_text,
                rec.pinyin_index,
                opts.ocr_text,
                opts.alias,
                rec.payload_inline,
                rec.blob_ref,
                rec.thumb_ref,
                rec.meta_json,
                rec.source_app_name,
                rec.source_app_id,
                i64::from(opts.is_pinned),
                shift_pin_neighbors(&tx, None, opts.pin_order)?,
                opts.group_id.map(|g| g.0),
                rec.byte_size as i64,
                opts.created_at_ms,
                rec.timestamp_ms,
                sync_uuid,
                hlc,
            ],
        )
        .map_err(|err| StorageError::Database(format!("import insert failed: {err}")))?;

        let id = tx.last_insert_rowid();
        replace_item_formats_tx(&tx, id, &effective_formats)?;
        let payload = json!({ "content_hash": rec.content_hash }).to_string();
        append_sync_oplog_tx(
            &tx,
            &sync_uuid,
            SyncOpKind::Upsert,
            &hlc,
            &payload,
            rec.timestamp_ms,
        )?;
        tx.commit()
            .map_err(|err| StorageError::Database(format!("import insert commit: {err}")))?;

        Ok((ClipItemId(id), true))
    }

    /// Soft-deletes a single item into a `'tombstone'` record inside one atomic transaction:
    /// clears `item_tags`, resets `is_pinned = 0` and `pin_order = NULL` (releasing the
    /// `favorite_locks` trigger guard and compacting remaining top-pin slots), deletes child
    /// `item_formats`, zeroes cold/sensitive columns, records `SyncOpKind::Tombstone` in
    /// `sync_oplog`, and garbage-collects unreferenced `.blob` files after commit.
    pub fn delete_item(&self, id: ClipItemId) -> Result<(), StorageError> {
        self.delete_items_batch(&[id]).map(|_| ())
    }

    pub(crate) fn lock_conn(&self) -> Result<MutexGuard<'_, Connection>, StorageError> {
        self.conn
            .lock()
            .map_err(|_| StorageError::Database("history db mutex poisoned".to_owned()))
    }
}

pub(crate) fn current_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn seed_hlc_from_existing_records(conn: &Connection, hlc: &HlcClock) {
    let now_ms = current_unix_ms();
    for sql in [
        "SELECT COALESCE(MAX(hlc_clock), '') FROM clip_items",
        "SELECT COALESCE(MAX(hlc_clock), '') FROM sync_oplog",
    ] {
        if let Ok(max_str) = conn.query_row(sql, [], |r| r.get::<_, String>(0))
            && let Some(ts) = HlcTimestamp::parse_sortable(&max_str)
        {
            let _ = hlc.observe_remote(ts, now_ms);
        }
    }
}

/// Converts an active `clip_items` row into a `'tombstone'` inside `tx`, releasing `item_tags`,
/// `favorite_locks`, and `item_formats`, appending a `Tombstone` entry to `sync_oplog`, and
/// returning deduplicated blob hashes eligible for post-commit reference-counted GC.
pub(crate) fn tombstone_item_tx(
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
        .map_err(|err| StorageError::Database(format!("tombstone read refs failed: {err}")))?;

    if let Some((b, t)) = item_refs {
        for hash in b.into_iter().chain(t) {
            blobs.insert(hash);
        }
    }
    for hash in collect_item_format_blob_hashes_tx(tx, item_id)? {
        blobs.insert(hash);
    }

    tx.execute("DELETE FROM item_tags WHERE item_id = ?1", params![item_id])
        .map_err(|err| StorageError::Database(format!("tombstone clear item_tags: {err}")))?;
    tx.execute(
        "DELETE FROM item_formats WHERE item_id = ?1",
        params![item_id],
    )
    .map_err(|err| StorageError::Database(format!("tombstone clear item_formats: {err}")))?;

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
    .map_err(|err| StorageError::Database(format!("tombstone update clip_items: {err}")))?;

    let payload = json!({ "deleted_at": now_ms }).to_string();
    append_sync_oplog_tx(tx, sync_uuid, SyncOpKind::Tombstone, hlc, &payload, now_ms)?;

    Ok(blobs.into_iter().collect())
}

fn update_paste_apps_json(existing_json: &str, target_app_name: Option<&str>) -> String {
    let mut counts: HashMap<String, u32> = serde_json::from_str(existing_json).unwrap_or_default();
    if let Some(app) = target_app_name.map(str::trim).filter(|s| !s.is_empty()) {
        let key = app.to_ascii_lowercase();
        let entry = counts.entry(key).or_insert(0);
        *entry = entry.saturating_add(1);
    }
    if counts.len() > MAX_TRACKED_PASTE_APPS {
        let mut pairs: Vec<(String, u32)> = counts.into_iter().collect();
        pairs.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        pairs.truncate(MAX_TRACKED_PASTE_APPS);
        counts = pairs.into_iter().collect();
    }
    serde_json::to_string(&counts).unwrap_or_else(|_| "{}".to_owned())
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::mpsc;

    use cbx_model::FilterTab;

    use super::*;
    use crate::crypto::BlobStore;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    struct TempDirGuard {
        path: PathBuf,
    }

    impl TempDirGuard {
        fn new(label: &str) -> Result<Self, std::io::Error> {
            let path = std::env::temp_dir().join(format!(
                "cbx_hist_repo_{label}_{}_{}",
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

    fn sample_text_rec(hash: &str, text: &str, ts: i64, blob_ref: Option<String>) -> NewClipRecord {
        NewClipRecord {
            content_hash: hash.to_owned(),
            kind: ClipKind::Text,
            subtype: SmartSubtype::Plain,
            detected_lang: None,
            preview_text: text.to_owned(),
            search_text: text.to_owned(),
            pinyin_index: String::new(),
            payload_inline: blob_ref.is_none().then(|| text.to_owned()),
            blob_ref,
            thumb_ref: None,
            meta_json: "{}".to_owned(),
            source_app_name: Some("Editor".to_owned()),
            source_app_id: None,
            byte_size: text.len() as u64,
            timestamp_ms: ts,
            formats: Vec::new(),
        }
    }

    #[test]
    fn history_db_sets_busy_timeout_memory_temp_store_and_waits_out_transient_write_lock()
    -> TestResult {
        let dir = TempDirGuard::new("busy_timeout")?;
        let db_path = dir.path().join("history.db");
        let blobs: Arc<dyn BlobStorePort> = Arc::new(BlobStore::new(dir.path().join("blobs"))?);
        let store = HistoryStore::open(&db_path, blobs)?;

        assert_eq!(store.pragma_temp_store()?, 2);
        {
            let conn = store.lock_conn()?;
            let timeout_ms: i64 = conn.query_row("PRAGMA busy_timeout;", [], |r| r.get(0))?;
            let journal_limit: i64 =
                conn.query_row("PRAGMA journal_size_limit;", [], |r| r.get(0))?;
            assert_eq!(timeout_ms, 5_000);
            assert_eq!(journal_limit, crate::SQLITE_JOURNAL_SIZE_LIMIT_BYTES);
        }

        let (tx, rx) = mpsc::channel();
        let lock_path = db_path.clone();
        let locker = std::thread::spawn(move || -> Result<(), String> {
            let conn = Connection::open(&lock_path).map_err(|e| e.to_string())?;
            conn.execute_batch("BEGIN IMMEDIATE;")
                .map_err(|e| e.to_string())?;
            tx.send(()).map_err(|e| e.to_string())?;
            std::thread::sleep(Duration::from_millis(150));
            conn.execute_batch("COMMIT;").map_err(|e| e.to_string())?;
            Ok(())
        });

        rx.recv()?;
        let rec = sample_text_rec(&"a".repeat(64), "hello busy timeout", 1_000, None);
        store.upsert_item(&rec)?;

        let locker_res = locker
            .join()
            .map_err(|_| std::io::Error::other("locker thread panicked"))?;
        locker_res.map_err(std::io::Error::other)?;
        assert_eq!(store.total_count()?, 1);

        Ok(())
    }

    #[test]
    fn touch_if_content_hash_exists_and_query_summary_rows_only_and_checkpoint_wal() -> TestResult {
        let dir = TempDirGuard::new("touch_and_summary_fastpath")?;
        let blobs: Arc<dyn BlobStorePort> = Arc::new(BlobStore::new(dir.path().join("blobs"))?);
        let store = HistoryStore::open(&dir.path().join("history.db"), blobs)?;

        assert!(
            store
                .touch_if_content_hash_exists("missing_hash", 1_000, true)?
                .is_none()
        );

        let id1 = store.upsert_item(&sample_text_rec("hash_a", "alpha", 1_000, None))?;
        let id2 = store.upsert_item(&sample_text_rec("hash_b", "beta", 2_000, None))?;

        // move_to_top = false increments use_count without changing updated_at.
        let touched_stay = store
            .touch_if_content_hash_exists("hash_a", 5_000, false)?
            .ok_or("expected hash_a hit")?;
        assert_eq!(touched_stay.id, id1);
        assert_eq!(touched_stay.use_count, 2);
        assert_eq!(touched_stay.updated_at_ms, 1_000);
        assert!(!touched_stay.sync_uuid.is_empty());

        // move_to_top = true bumps updated_at and promotes item above id2.
        let touched_top = store
            .touch_if_content_hash_exists("hash_a", 6_000, true)?
            .ok_or("expected hash_a hit")?;
        assert_eq!(touched_top.use_count, 3);
        assert_eq!(touched_top.updated_at_ms, 6_000);

        let rows = store.query_summary_rows_only(FilterTab::All, None, true, 10)?;
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].id, id1);
        assert_eq!(rows[1].id, id2);

        // Passive and truncating WAL checkpoints flush cleanly without error and persist across reopen.
        store.checkpoint_wal_passive();
        store.checkpoint_wal_truncate();
        drop(store);

        let blobs2: Arc<dyn BlobStorePort> = Arc::new(BlobStore::new(dir.path().join("blobs"))?);
        let reopened = HistoryStore::open(&dir.path().join("history.db"), blobs2)?;
        assert_eq!(reopened.total_count()?, 2);

        Ok(())
    }

    #[test]
    fn counterexample_history_db_upgrades_sparse_indexes_drops_redundant_v1_index_and_caps_wal_autocheckpoint()
    -> TestResult {
        let dir = TempDirGuard::new("sparse_indexes_and_wal")?;
        let db_path = dir.path().join("history.db");
        let blobs: Arc<dyn BlobStorePort> = Arc::new(BlobStore::new(dir.path().join("blobs"))?);
        let store = HistoryStore::open(&db_path, Arc::clone(&blobs))?;

        // Simulate a legacy v1/v2 database that still carried the redundant full indexes.
        {
            let conn = store.lock_conn()?;
            conn.execute_batch(
                "CREATE INDEX IF NOT EXISTS idx_items_pinned_updated ON clip_items(is_pinned DESC, updated_at DESC);
                 DROP INDEX IF EXISTS idx_items_group_updated;
                 CREATE INDEX idx_items_group_updated ON clip_items(group_id, updated_at DESC);
                 DROP INDEX IF EXISTS idx_items_source;
                 CREATE INDEX idx_items_source ON clip_items(source_app_id);
                 DROP INDEX IF EXISTS idx_items_last_pasted;
                 CREATE INDEX idx_items_last_pasted ON clip_items(last_pasted_at DESC);",
            )?;
        }
        drop(store);

        let reopened = HistoryStore::open(&db_path, blobs)?;
        let conn = reopened.lock_conn()?;
        let wal_auto: i64 = conn.query_row("PRAGMA wal_autocheckpoint;", [], |r| r.get(0))?;
        assert_eq!(wal_auto, crate::SQLITE_WAL_AUTOCHECKPOINT_PAGES);

        let redundant: Option<String> = conn
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type = 'index' AND name = 'idx_items_pinned_updated'",
                [],
                |r| r.get(0),
            )
            .optional()?;
        assert!(
            redundant.is_none(),
            "redundant v1 idx_items_pinned_updated must be dropped on migration"
        );

        for (idx_name, required_where) in [
            ("idx_items_group_updated", "WHERE group_id IS NOT NULL"),
            ("idx_items_source", "WHERE source_app_id IS NOT NULL"),
            ("idx_items_last_pasted", "WHERE last_pasted_at IS NOT NULL"),
        ] {
            let sql: String = conn.query_row(
                "SELECT sql FROM sqlite_master WHERE type = 'index' AND name = ?1",
                params![idx_name],
                |r| r.get(0),
            )?;
            assert!(
                sql.contains(required_where),
                "{idx_name} must be upgraded to a partial sparse index ({required_where}), got: {sql}"
            );
        }
        Ok(())
    }

    #[test]
    fn property_plain_text_ingest_preserves_formats_group_and_paste_queries_with_sparse_indexes()
    -> TestResult {
        let dir = TempDirGuard::new("prop_sparse_index_queries")?;
        let blobs: Arc<dyn BlobStorePort> = Arc::new(BlobStore::new(dir.path().join("blobs"))?);
        let store = HistoryStore::open(&dir.path().join("history.db"), blobs)?;
        let group_id = store.create_group("Work", 1_000)?;

        let mut ids = Vec::new();
        for i in 0..48usize {
            let text = format!("plain clip payload #{i}");
            let hash = format!("hash_{i:04}");
            let rec = sample_text_rec(&hash, &text, 10_000 + i as i64, None);
            let id = store.upsert_item(&rec)?;
            if i % 4 == 0 {
                store.assign_group(id, Some(group_id))?;
            }
            if i % 6 == 0 {
                let _ = store.record_paste_usage(id, Some("Terminal"), 20_000 + i as i64, false)?;
            }
            ids.push(id);
        }

        assert_eq!(store.total_count()?, 48);
        let grouped = store.query_summary_rows_only(FilterTab::All, Some(group_id), false, 100)?;
        assert_eq!(grouped.len(), 12);
        for &id in &ids {
            let item = store.get_item(id)?;
            assert!(
                !item.formats.is_empty(),
                "fresh insert must persist canonical item_formats for {id}"
            );
        }
        Ok(())
    }
}
