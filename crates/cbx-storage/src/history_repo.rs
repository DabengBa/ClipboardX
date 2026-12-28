//! Standard plaintext SQLite 3 clipboard history write repository, deduplication,
//! tombstone soft-deletion, in-place record updates, synchronization oplog recording,
//! and archive imports.

use std::collections::{BTreeSet, HashMap};
use std::io::Read;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, TryLockError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use cbx_domain::{
    BlobStorePort, ClipItemId, ClipKind, ClipLifecycleState, ClipSummary, GroupId, HlcClock,
    HlcTimestamp, SmartSubtype, StorageError, SyncOpKind, UuidV7,
};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde_json::json;

use crate::history_formats::{
    append_sync_oplog_tx, collect_item_format_blob_hashes_tx, merge_missing_item_formats_tx,
    replace_item_formats_tx, resolve_effective_formats,
};
use crate::history_maintenance::shift_pin_neighbors;
use crate::history_queries::{SUMMARY_SELECT_COLUMNS, map_summary_row};
use crate::migrations::migrate_history_db;
use crate::pending_blob_gc::{
    PendingBlobCleanupQueue, PendingBlobCleanupRetryReport, PostCommitGcReport, StorageFaultHook,
    StorageFaultStage,
};
pub use cbx_domain::NewFormatRecord;

/// Standard 16-byte header magic present at offset 0 of every plaintext SQLite 3 database file.
pub const SQLITE3_PLAINTEXT_HEADER: &[u8; 16] = b"SQLite format 3\0";

const MAX_TRACKED_PASTE_APPS: usize = 32;
const SQLITE_BUSY_TIMEOUT_MS: u64 = 5_000;

fn ensure_plaintext_or_new_sqlite_file(db_path: &Path) -> Result<(), StorageError> {
    let Ok(meta) = std::fs::metadata(db_path) else {
        return Ok(());
    };
    if meta.len() == 0 {
        return Ok(());
    }
    let mut file = std::fs::File::open(db_path).map_err(|err| {
        StorageError::database(format!("open history.db header check failed: {err}"))
    })?;
    let mut header = [0u8; 16];
    let n = file
        .read(&mut header)
        .map_err(|err| StorageError::database(format!("read history.db header failed: {err}")))?;
    if n < 16 || &header != SQLITE3_PLAINTEXT_HEADER {
        return Err(StorageError::database(
            "history.db is not a valid plaintext SQLite 3 database".to_owned(),
        ));
    }
    Ok(())
}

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
    pub is_favorite: bool,
    pub pin_order: Option<i64>,
    pub group_id: Option<GroupId>,
    pub alias: &'a str,
    pub ocr_text: &'a str,
    pub derived_text: Option<&'a str>,
    pub tags: &'a [String],
    pub created_at_ms: i64,
}

/// Standard plaintext SQLite 3 history repository handle (`history.db`).
///
/// Domain queries and mutations are partitioned across four zero-cost aggregate-root views:
/// [`ClipRepo`], [`TaxonomyRepo`], [`RetentionRepo`], and [`SyncOplogRepo`].
#[derive(Clone)]
pub struct HistoryStore {
    conn: Arc<Mutex<Connection>>,
    blobs: Arc<dyn BlobStorePort>,
    hlc: Arc<HlcClock>,
    pending_blob_cleanups: Arc<Mutex<PendingBlobCleanupQueue>>,
    fault_hook: Arc<Mutex<Option<StorageFaultHook>>>,
}

/// Zero-cost borrowed repository view for clip rows, multi-format records, ordering, and queries.
#[derive(Clone, Copy)]
pub struct ClipRepo<'a>(
    pub(crate) &'a HistoryStore,
    pub(crate) Option<&'a SearchProgress>,
);

/// Callback polled by SQLite during an interruptible history read.
pub type SearchProgress = Arc<dyn Fn() -> bool + Send + Sync>;

/// Zero-cost borrowed repository view for user-defined groups and `#tag` taxonomy records.
#[derive(Clone, Copy)]
pub struct TaxonomyRepo<'a>(pub(crate) &'a HistoryStore);

/// Zero-cost borrowed repository view for retention pruning, pending-eviction buffers, and OTP expiry.
#[derive(Clone, Copy)]
pub struct RetentionRepo<'a>(pub(crate) &'a HistoryStore);

/// Zero-cost borrowed repository view for synchronization oplog watermarks and batch replication.
#[derive(Clone, Copy)]
pub struct SyncOplogRepo<'a>(pub(crate) &'a HistoryStore);

macro_rules! impl_repo_store_access {
    ($($repo:ident),+ $(,)?) => {
        $(
            impl $repo<'_> {
                #[inline]
                pub(crate) fn lock_conn(&self) -> Result<MutexGuard<'_, Connection>, StorageError> {
                    self.0.lock_conn()
                }

                #[inline]
                pub(crate) fn next_hlc_sortable(&self, physical_now_ms: i64) -> String {
                    self.0.next_hlc_sortable(physical_now_ms)
                }
            }
        )+
    };
}

macro_rules! impl_repo_blobs {
    ($($repo:ident),+ $(,)?) => {
        $(
            impl $repo<'_> {
                #[inline]
                pub(crate) fn blobs(&self) -> &Arc<dyn BlobStorePort> {
                    self.0.blobs()
                }
            }
        )+
    };
}

macro_rules! impl_repo_blob_gc {
    ($($repo:ident),+ $(,)?) => {
        $(
            impl $repo<'_> {
                #[inline]
                pub(crate) fn gc_blobs_post_commit<I, S>(&self, hashes: I) -> PostCommitGcReport
                where
                    I: IntoIterator<Item = S>,
                    S: AsRef<str>,
                {
                    self.0.gc_blobs_post_commit(hashes)
                }
            }
        )+
    };
}

impl SyncOplogRepo<'_> {
    #[inline]
    pub(crate) fn gc_blobs_post_commit<I, S>(&self, hashes: I) -> PostCommitGcReport
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        self.0.gc_blobs_post_commit(hashes)
    }
}

impl_repo_store_access!(ClipRepo, TaxonomyRepo, RetentionRepo, SyncOplogRepo);
impl_repo_blobs!(ClipRepo, SyncOplogRepo);
impl_repo_blob_gc!(ClipRepo, RetentionRepo);

impl HistoryStore {
    /// Opens (or creates) a standard plaintext SQLite 3 `history.db` directly with zero OS keyring
    /// involvement and strict in-memory temporary tables (`PRAGMA temp_store = MEMORY`).
    pub fn open(db_path: &Path, blobs: Arc<dyn BlobStorePort>) -> Result<Self, StorageError> {
        if let Some(parent) = db_path.parent() {
            std::fs::create_dir_all(parent).map_err(|err| {
                StorageError::database(format!("create db directory failed: {err}"))
            })?;
        }

        ensure_plaintext_or_new_sqlite_file(db_path)?;

        let conn = Connection::open(db_path)
            .map_err(|err| StorageError::database(format!("open sqlite failed: {err}")))?;
        conn.busy_timeout(Duration::from_millis(SQLITE_BUSY_TIMEOUT_MS))
            .map_err(|err| {
                StorageError::database(format!("set history.db busy_timeout failed: {err}"))
            })?;

        let pragma_sql = format!(
            "PRAGMA busy_timeout = {SQLITE_BUSY_TIMEOUT_MS}; PRAGMA auto_vacuum = INCREMENTAL; PRAGMA journal_mode = WAL; PRAGMA wal_autocheckpoint = {}; PRAGMA journal_size_limit = {}; PRAGMA synchronous = NORMAL; PRAGMA foreign_keys = ON; PRAGMA cache_size = -512; PRAGMA temp_store = MEMORY;",
            crate::SQLITE_WAL_AUTOCHECKPOINT_PAGES,
            crate::SQLITE_JOURNAL_SIZE_LIMIT_BYTES
        );
        conn.execute_batch(&pragma_sql).map_err(|err| {
            StorageError::database(format!(
                "configure plaintext history.db pragmas failed: {err}"
            ))
        })?;

        let _: i64 = conn
            .query_row("SELECT count(*) FROM sqlite_master", [], |r| r.get(0))
            .map_err(|err| {
                StorageError::database(format!("verify plaintext history.db header failed: {err}"))
            })?;

        migrate_history_db(&conn, blobs.as_ref())?;
        crate::history_queries::register_search_functions(&conn)?;

        let hlc = Arc::new(HlcClock::default());
        seed_hlc_from_existing_records(&conn, &hlc);

        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            blobs,
            hlc,
            pending_blob_cleanups: Arc::new(Mutex::new(PendingBlobCleanupQueue::default())),
            fault_hook: Arc::new(Mutex::new(None)),
        })
    }

    /// Installs or clears a deterministic storage fault hook for commit/GC boundary tests.
    pub fn set_fault_hook(&self, hook: Option<StorageFaultHook>) {
        if let Ok(mut slot) = self.fault_hook.lock() {
            *slot = hook;
        }
    }

    pub(crate) fn check_fault_stage(&self, stage: StorageFaultStage) -> Result<(), StorageError> {
        let hook = self.fault_hook.lock().ok().and_then(|slot| slot.clone());
        if let Some(hook) = hook {
            hook(stage)?;
        }
        Ok(())
    }

    pub(crate) fn pending_blob_cleanups(&self) -> &Arc<Mutex<PendingBlobCleanupQueue>> {
        &self.pending_blob_cleanups
    }

    /// Returns the number of distinct CAS blob hashes queued for deferred post-commit cleanup.
    pub fn pending_blob_cleanup_count(&self) -> usize {
        self.pending_blob_cleanups
            .lock()
            .map(|q| q.len())
            .unwrap_or(0)
    }

    /// Returns `true` when `hash` is currently queued in the deferred post-commit cleanup queue.
    pub fn is_blob_cleanup_pending(&self, hash: &str) -> bool {
        self.pending_blob_cleanups
            .lock()
            .map(|q| q.contains(hash))
            .unwrap_or(false)
    }

    /// Returns the retry attempt counter for a queued deferred cleanup hash, if present.
    pub fn pending_blob_cleanup_attempts(&self, hash: &str) -> Option<u32> {
        self.pending_blob_cleanups
            .lock()
            .ok()
            .and_then(|q| q.attempts_for(hash))
    }

    /// Retries deferred post-commit CAS blob cleanups without modifying SQLite business rows or
    /// replaying deletes. Each candidate is re-verified against live SQLite references first.
    pub fn retry_pending_blob_cleanups(&self) -> PendingBlobCleanupRetryReport {
        self.retry_pending_blob_cleanups_impl()
    }

    /// Returns the aggregate repository view for clip rows, formats, pinning, and queries.
    #[inline]
    pub fn clips(&self) -> ClipRepo<'_> {
        ClipRepo(self, None)
    }

    /// Returns the aggregate repository view for custom groups and `#tag` assignments.
    #[inline]
    pub fn taxonomy(&self) -> TaxonomyRepo<'_> {
        TaxonomyRepo(self)
    }

    /// Returns the aggregate repository view for retention eviction, OTP expiry, and orphan GC.
    #[inline]
    pub fn retention(&self) -> RetentionRepo<'_> {
        RetentionRepo(self)
    }

    /// Returns the aggregate repository view for E2EE synchronization watermarks and oplog events.
    #[inline]
    pub fn sync_oplog(&self) -> SyncOplogRepo<'_> {
        SyncOplogRepo(self)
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
                StorageError::database(format!("query PRAGMA data_version failed: {err}"))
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
            .map_err(|err| StorageError::database(format!("query temp_store failed: {err}")))
    }

    /// Checkpoints committed WAL frames into `history.db` and truncates the WAL journal file
    /// to zero bytes during synchronous OS shutdown/termination flush hooks.
    pub fn checkpoint_wal_truncate(&self) {
        if let Ok(conn) = self.lock_conn() {
            crate::fault_log::wal_checkpoint_truncate(&conn);
        }
    }

    pub(crate) fn lock_conn(&self) -> Result<MutexGuard<'_, Connection>, StorageError> {
        self.conn
            .lock()
            .map_err(|_| StorageError::database("history db mutex poisoned".to_owned()))
    }

    pub(crate) fn try_lock_conn(&self) -> Result<Option<MutexGuard<'_, Connection>>, StorageError> {
        match self.conn.try_lock() {
            Ok(conn) => Ok(Some(conn)),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Poisoned(_)) => Err(StorageError::database(
                "history db mutex poisoned".to_owned(),
            )),
        }
    }
}

impl ClipRepo<'_> {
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
                StorageError::database(format!("touch_if_content_hash_exists tx failed: {err}"))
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
                StorageError::database(format!("touch_if_content_hash_exists lookup: {err}"))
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
                        StorageError::database(format!(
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
                StorageError::database(format!("touch_if_content_hash_exists bump: {err}"))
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
                StorageError::database(format!("touch_if_content_hash_exists bump: {err}"))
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
                StorageError::database(format!("touch_if_content_hash_exists summary: {err}"))
            })?;

        tx.commit().map_err(|err| {
            StorageError::database(format!("touch_if_content_hash_exists commit: {err}"))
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
            .map_err(|err| StorageError::database(format!("record_paste_usage tx: {err}")))?;
        let row: Option<(String, Option<i64>)> = tx
            .query_row(
                "SELECT paste_apps_json, pin_order
                 FROM clip_items
                 WHERE id = ?1 AND lifecycle_state = 'active'",
                params![id.0],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(|err| StorageError::database(format!("record_paste_usage lookup: {err}")))?;

        let Some((existing_json, pin_order)) = row else {
            return Err(StorageError::not_found(id.to_string()));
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
                    StorageError::database(format!("record_paste_usage max unpinned: {err}"))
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
            .map_err(|err| StorageError::database(format!("record_paste_usage promote: {err}")))?;
        } else {
            tx.execute(
                "UPDATE clip_items
                 SET paste_count = paste_count + 1,
                     last_pasted_at = ?1,
                     paste_apps_json = ?2
                 WHERE id = ?3 AND lifecycle_state = 'active'",
                params![now_ms, next_apps_json, id.0],
            )
            .map_err(|err| StorageError::database(format!("record_paste_usage update: {err}")))?;
        }
        tx.commit()
            .map_err(|err| StorageError::database(format!("record_paste_usage commit: {err}")))?;
        Ok(should_promote)
    }

    /// Updates an active item's searchable alias/note and appends a `Metadata` sync oplog entry.
    pub fn update_alias(&self, id: ClipItemId, alias: &str) -> Result<(), StorageError> {
        let now_ms = current_unix_ms();
        let hlc = self.next_hlc_sortable(now_ms);
        let mut conn = self.lock_conn()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|err| StorageError::database(format!("update_alias tx failed: {err}")))?;

        let sync_uuid: Option<String> = tx
            .query_row(
                "SELECT COALESCE(sync_uuid, '')
                 FROM clip_items
                 WHERE id = ?1 AND lifecycle_state = 'active'",
                params![id.0],
                |r| r.get(0),
            )
            .optional()
            .map_err(|err| StorageError::database(format!("update_alias lookup: {err}")))?;

        let Some(sync_uuid) = sync_uuid else {
            return Err(StorageError::not_found(id.to_string()));
        };

        tx.execute(
            "UPDATE clip_items SET alias = ?1, hlc_clock = ?2 WHERE id = ?3",
            params![alias, hlc, id.0],
        )
        .map_err(|err| StorageError::database(format!("update_alias failed: {err}")))?;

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
            .map_err(|err| StorageError::database(format!("update_alias commit: {err}")))?;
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
                    StorageError::database(format!("update_text_record tx failed: {err}"))
                })?;
            let existing_meta: Option<(String, Option<i64>)> = tx
                .query_row(
                    "SELECT COALESCE(sync_uuid, ''), pin_order
                     FROM clip_items
                     WHERE id = ?1 AND lifecycle_state = 'active'",
                    params![id.0],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()
                .map_err(|err| {
                    StorageError::database(format!("load old metadata failed: {err}"))
                })?;

            let Some((src_uuid, old_pin_order)) = existing_meta else {
                return Err(StorageError::not_found(id.to_string()));
            };

            let mut stale = BTreeSet::new();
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
                .map_err(|err| StorageError::database(format!("check dup hash failed: {err}")))?;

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
                             meta_json = ?8,
                             byte_size = ?9,
                             use_count = 1,
                             updated_at = ?10,
                             hlc_clock = ?11
                         WHERE id = ?12",
                        params![
                            dup_uuid,
                            rec.kind.as_str(),
                            rec.subtype.as_str(),
                            rec.detected_lang,
                            rec.preview_text,
                            rec.search_text,
                            rec.pinyin_index,
                            rec.meta_json,
                            rec.byte_size as i64,
                            rec.timestamp_ms,
                            hlc_dup,
                            dup_id,
                        ],
                    )
                    .map_err(|err| {
                        StorageError::database(format!("resurrect dup item failed: {err}"))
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
                        StorageError::database(format!("bump dup item failed: {err}"))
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
                    StorageError::database(format!("update_text_record commit failed: {err}"))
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
                         meta_json = ?8,
                         byte_size = ?9,
                         updated_at = ?10,
                         hlc_clock = ?11
                     WHERE id = ?12",
                    params![
                        rec.content_hash,
                        rec.kind.as_str(),
                        rec.subtype.as_str(),
                        rec.detected_lang,
                        rec.preview_text,
                        rec.search_text,
                        rec.pinyin_index,
                        rec.meta_json,
                        rec.byte_size as i64,
                        rec.timestamp_ms,
                        hlc,
                        id.0,
                    ],
                )
                .map_err(|err| {
                    StorageError::database(format!("update_text_record failed: {err}"))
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
                    StorageError::database(format!("update_text_record commit failed: {err}"))
                })?;
                (stale, None)
            }
        };

        let _gc_report = self.gc_blobs_post_commit(stale_blobs);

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
            .map_err(|err| StorageError::database(format!("update_ocr_text tx failed: {err}")))?;

        let sync_uuid: Option<String> = tx
            .query_row(
                "SELECT COALESCE(sync_uuid, '')
                 FROM clip_items
                 WHERE id = ?1 AND lifecycle_state = 'active'",
                params![id.0],
                |r| r.get(0),
            )
            .optional()
            .map_err(|err| StorageError::database(format!("update_ocr_text lookup: {err}")))?;

        let Some(sync_uuid) = sync_uuid else {
            return Err(StorageError::not_found(id.to_string()));
        };

        tx.execute(
            "UPDATE clip_items SET ocr_text = ?1, hlc_clock = ?2 WHERE id = ?3",
            params![ocr_text.trim(), hlc, id.0],
        )
        .map_err(|err| StorageError::database(format!("update_ocr_text failed: {err}")))?;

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
            .map_err(|err| StorageError::database(format!("update_ocr_text commit: {err}")))?;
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

    /// Inserts or merges a batch of archived records inside a single atomic `IMMEDIATE`
    /// transaction so a mid-batch failure rolls back the entire batch with zero partial writes.
    /// Returns `(imported_count, skipped_duplicates)`.
    pub fn import_items_batch_with_options(
        &self,
        items: &[(NewClipRecord, ImportClipOptions<'_>)],
    ) -> Result<(usize, usize), StorageError> {
        if items.is_empty() {
            return Ok((0, 0));
        }
        let mut conn = self.lock_conn()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|err| StorageError::database(format!("import batch tx failed: {err}")))?;
        let mut imported = 0usize;
        let mut skipped_duplicates = 0usize;
        for (rec, opts) in items {
            let (_, inserted) = self.import_item_returning_id_tx(&tx, rec, opts)?;
            if inserted {
                imported += 1;
            } else {
                skipped_duplicates += 1;
            }
        }
        tx.commit()
            .map_err(|err| StorageError::database(format!("import batch commit: {err}")))?;
        Ok((imported, skipped_duplicates))
    }

    fn resurrect_imported_tombstone_tx(
        tx: &Transaction<'_>,
        id: i64,
        sync_uuid: &str,
        rec: &NewClipRecord,
        opts: &ImportClipOptions<'_>,
        effective_formats: &[NewFormatRecord],
        hlc: &str,
    ) -> Result<(), StorageError> {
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
                 derived_text = ?10,
                 thumb_ref = ?11,
                 meta_json = ?12,
                 source_app_name = ?13,
                 source_app_id = ?14,
                 is_pinned = ?15,
                 pin_order = ?16,
                 group_id = ?17,
                 byte_size = ?18,
                 created_at = ?19,
                 updated_at = ?20,
                 hlc_clock = ?21
             WHERE id = ?22",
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
                opts.derived_text,
                rec.thumb_ref,
                rec.meta_json,
                rec.source_app_name,
                rec.source_app_id,
                i64::from(opts.is_favorite),
                shift_pin_neighbors(tx, None, opts.pin_order)?,
                opts.group_id.map(|g| g.0),
                rec.byte_size as i64,
                opts.created_at_ms,
                rec.timestamp_ms,
                hlc,
                id,
            ],
        )
        .map_err(|err| {
            StorageError::database(format!("import resurrect tombstone failed: {err}"))
        })?;

        replace_item_formats_tx(tx, id, effective_formats)?;
        attach_import_tags_tx(tx, id, opts.tags, rec.timestamp_ms)?;
        let payload = json!({ "content_hash": rec.content_hash }).to_string();
        append_sync_oplog_tx(
            tx,
            sync_uuid,
            SyncOpKind::Upsert,
            hlc,
            &payload,
            rec.timestamp_ms,
        )?;
        Ok(())
    }

    /// Inserts or resurrects an archived record idempotently by `content_hash`, returning both the
    /// exact [`ClipItemId`] and whether a new/resurrected active row was created (`O(1)`).
    pub fn import_item_returning_id(
        &self,
        rec: &NewClipRecord,
        opts: &ImportClipOptions<'_>,
    ) -> Result<(ClipItemId, bool), StorageError> {
        let mut conn = self.lock_conn()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|err| StorageError::database(format!("import tx failed: {err}")))?;
        let res = self.import_item_returning_id_tx(&tx, rec, opts)?;
        tx.commit()
            .map_err(|err| StorageError::database(format!("import commit: {err}")))?;
        Ok(res)
    }

    fn import_item_returning_id_tx(
        &self,
        tx: &Transaction<'_>,
        rec: &NewClipRecord,
        opts: &ImportClipOptions<'_>,
    ) -> Result<(ClipItemId, bool), StorageError> {
        let effective_formats = resolve_effective_formats(rec);
        let hlc = self.next_hlc_sortable(rec.timestamp_ms);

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
            .map_err(|err| StorageError::database(format!("import lookup failed: {err}")))?;

        if let Some((id, cur_uuid, lifecycle_raw, cur_alias, cur_ocr, cur_pin_order)) = existing {
            let sync_uuid = if cur_uuid.is_empty() {
                UuidV7::generate(opts.created_at_ms).to_string()
            } else {
                cur_uuid
            };

            if ClipLifecycleState::parse(&lifecycle_raw) == ClipLifecycleState::Tombstone {
                Self::resurrect_imported_tombstone_tx(
                    tx,
                    id,
                    &sync_uuid,
                    rec,
                    opts,
                    &effective_formats,
                    &hlc,
                )?;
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
                shift_pin_neighbors(tx, cur_pin_order, cur_pin_order.or(opts.pin_order))?;
            merge_missing_item_formats_tx(tx, id, &effective_formats)?;
            let added_tags = attach_import_tags_tx(tx, id, opts.tags, rec.timestamp_ms)?;
            if was_pending
                || added_tags
                || opts.derived_text.is_some()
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
                         derived_text = COALESCE(derived_text, ?3),
                         pin_order = ?4,
                         hlc_clock = ?5
                     WHERE id = ?6",
                    params![
                        next_alias,
                        next_ocr,
                        opts.derived_text,
                        next_pin_order,
                        hlc,
                        id
                    ],
                )
                .map_err(|err| StorageError::database(format!("import merge failed: {err}")))?;
                let payload = json!({ "field": "import_merge" }).to_string();
                append_sync_oplog_tx(
                    tx,
                    &sync_uuid,
                    SyncOpKind::Metadata,
                    &hlc,
                    &payload,
                    rec.timestamp_ms,
                )?;
            }
            return Ok((ClipItemId(id), was_pending));
        }

        let sync_uuid = UuidV7::generate(opts.created_at_ms).to_string();
        tx.execute(
            "INSERT INTO clip_items (
                content_hash, kind, detected_subtype, detected_lang,
                preview_text, search_text, pinyin_index, ocr_text, alias,
                derived_text, thumb_ref, meta_json,
                source_app_name, source_app_id, is_pinned, pin_order, group_id,
                byte_size, created_at, updated_at,
                sync_uuid, lifecycle_state, hlc_clock
            ) VALUES (
                ?1, ?2, ?3, ?4,
                ?5, ?6, ?7, ?8, ?9,
                ?10, ?11, ?12,
                ?13, ?14, ?15, ?16, ?17,
                ?18, ?19, ?20,
                ?21, 'active', ?22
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
                opts.derived_text,
                rec.thumb_ref,
                rec.meta_json,
                rec.source_app_name,
                rec.source_app_id,
                i64::from(opts.is_favorite),
                shift_pin_neighbors(tx, None, opts.pin_order)?,
                opts.group_id.map(|g| g.0),
                rec.byte_size as i64,
                opts.created_at_ms,
                rec.timestamp_ms,
                sync_uuid,
                hlc,
            ],
        )
        .map_err(|err| StorageError::database(format!("import insert failed: {err}")))?;

        let id = tx.last_insert_rowid();
        replace_item_formats_tx(tx, id, &effective_formats)?;
        attach_import_tags_tx(tx, id, opts.tags, rec.timestamp_ms)?;
        let payload = json!({ "content_hash": rec.content_hash }).to_string();
        append_sync_oplog_tx(
            tx,
            &sync_uuid,
            SyncOpKind::Upsert,
            &hlc,
            &payload,
            rec.timestamp_ms,
        )?;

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
    let thumb_ref: Option<String> = tx
        .query_row(
            "SELECT thumb_ref FROM clip_items WHERE id = ?1",
            params![item_id],
            |r| r.get(0),
        )
        .optional()
        .map_err(|err| StorageError::database(format!("tombstone read refs failed: {err}")))?
        .flatten();

    if let Some(t) = thumb_ref {
        blobs.insert(t);
    }
    for hash in collect_item_format_blob_hashes_tx(tx, item_id)? {
        blobs.insert(hash);
    }

    tx.execute("DELETE FROM item_tags WHERE item_id = ?1", params![item_id])
        .map_err(|err| StorageError::database(format!("tombstone clear item_tags: {err}")))?;
    tx.execute(
        "DELETE FROM item_formats WHERE item_id = ?1",
        params![item_id],
    )
    .map_err(|err| StorageError::database(format!("tombstone clear item_formats: {err}")))?;

    tx.execute(
        "UPDATE clip_items
         SET sync_uuid = ?1,
             is_pinned = 0,
             pin_order = NULL,
             group_id = NULL,
             lifecycle_state = 'tombstone',
             deleted_at = ?2,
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
    .map_err(|err| StorageError::database(format!("tombstone update clip_items: {err}")))?;

    let payload = json!({ "deleted_at": now_ms }).to_string();
    append_sync_oplog_tx(tx, sync_uuid, SyncOpKind::Tombstone, hlc, &payload, now_ms)?;

    Ok(blobs.into_iter().collect())
}

fn attach_import_tags_tx(
    tx: &Transaction<'_>,
    item_id: i64,
    tags: &[String],
    now_ms: i64,
) -> Result<bool, StorageError> {
    let mut added = false;
    for raw in tags {
        let Some(normalized) = crate::history_eviction_pool::normalize_tag_input(raw) else {
            continue;
        };
        let (tag_id, _) =
            crate::history_eviction_pool::resolve_or_insert_tag_tx(tx, &normalized, now_ms)?;
        let changed = tx
            .execute(
                "INSERT OR IGNORE INTO item_tags(item_id, tag_id) VALUES (?1, ?2)",
                params![item_id, tag_id],
            )
            .map_err(|err| StorageError::database(format!("attach import tag failed: {err}")))?;
        if changed > 0 {
            added = true;
        }
    }
    Ok(added)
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
#[path = "history_repo_tests.rs"]
mod tests;
