//! Two-stage 72-hour pending-eviction retention buffer (`lifecycle_state = 'pending_eviction'`),
//! lossless multi-format and CAS-blob restoration, immediate buffer purging, idempotent tag-set
//! synchronization, and global active tag aggregation for [`HistoryStore`].

use std::collections::{BTreeMap, BTreeSet};

use cbx_model::{
    ClipItemId, PendingEvictionStats, RetentionPolicy, StorageError, SyncOpKind, TagSummary, UuidV7,
};
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};
use serde_json::json;

use crate::history_formats::append_sync_oplog_tx;
use crate::history_maintenance::UNPROTECTED_ACTIVE_CLAUSE;
use crate::history_repo::{HistoryStore, tombstone_item_tx};

/// Grace period (`72 hours` in milliseconds) during which automatically pruned ordinary clips
/// remain losslessly restorable inside the pending-eviction buffer before physical blob GC.
pub const PENDING_EVICTION_GRACE_MS: i64 = 72 * 60 * 60 * 1000;

/// Hard capacity cap (`500` items) for the pending-eviction buffer so burst screenshot captures
/// cannot grow disk consumption unboundedly within the 72-hour window.
pub const MAX_PENDING_EVICTION_POOL_ITEMS: usize = 500;

/// Hard byte budget (`256 MiB`) for the pending-eviction buffer so large images do not occupy
/// gigabytes of disk space while awaiting the 72-hour undo window.
pub const MAX_PENDING_EVICTION_POOL_BYTES: u64 = 256 * 1024 * 1024;

/// Maximum rows moved from `active` to `pending_eviction` per single retention transaction so
/// large historical backlogs never hold the SQLite write lock for multiple seconds.
pub const PRUNE_RETENTION_STAGE1_BATCH_LIMIT: usize = 500;

/// Outcome of a single [`HistoryStore::prune_retention_returning_ids`] pass enabling `O(k)`
/// incremental removal from in-memory indexes without reloading the entire database.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PruneRetentionOutcome {
    pub removed_active_ids: Vec<ClipItemId>,
    pub affected_count: usize,
}

/// Normalizes a raw user tag input by trimming surrounding whitespace and stripping leading `#`
/// prefixes. Returns `None` when the resulting tag name is empty or contains control characters.
pub fn normalize_tag_input(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_start_matches('#').trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
        return None;
    }
    Some(trimmed.to_owned())
}

fn ensure_item_uuid(cur: String, now_ms: i64) -> String {
    if cur.is_empty() {
        UuidV7::generate(now_ms).to_string()
    } else {
        cur
    }
}

pub(crate) fn resolve_or_insert_tag_tx(
    tx: &Transaction<'_>,
    normalized: &str,
    now_ms: i64,
) -> Result<(i64, String), StorageError> {
    let existing: Option<(i64, String)> = tx
        .query_row(
            "SELECT id, name FROM tags WHERE name = ?1 OR LOWER(name) = LOWER(?1) ORDER BY (name = ?1) DESC, id ASC LIMIT 1",
            params![normalized],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .map_err(|err| StorageError::Database(format!("lookup existing tag failed: {err}")))?;

    if let Some(found) = existing {
        return Ok(found);
    }

    tx.execute(
        "INSERT OR IGNORE INTO tags (name, created_at) VALUES (?1, ?2)",
        params![normalized, now_ms],
    )
    .map_err(|err| StorageError::Database(format!("insert tag failed: {err}")))?;

    tx.query_row(
        "SELECT id, name FROM tags WHERE name = ?1",
        params![normalized],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
    .map_err(|err| StorageError::Database(format!("read inserted tag failed: {err}")))
}

impl HistoryStore {
    /// Enforces two-stage retention limits (`max_days`, `max_items`) atomically:
    ///
    /// - **Stage 1 (`Active -> PendingEviction`)**: Unprotected active items exceeding `max_days`
    ///   or `max_items` (strictly exempting favorited, top-pinned, grouped, and `#tagged` items)
    ///   transition to `lifecycle_state = 'pending_eviction'` with `deleted_at = now_ms` while
    ///   preserving 100% of `item_formats`, `payload_inline`, `blob_ref`, and `thumb_ref`.
    /// - **Stage 2 (`PendingEviction -> Tombstone + Blob GC`)**: Buffer items whose `deleted_at`
    ///   has aged past [`PENDING_EVICTION_GRACE_MS`] (`72h`) or that overflow
    ///   [`MAX_PENDING_EVICTION_POOL_ITEMS`] (`500`) are converted to tombstones, recorded in
    ///   `sync_oplog`, and garbage-collected from the CAS blob directory.
    ///
    /// Returns the deduplicated count of items newly moved into the pending-eviction buffer or
    /// physically tombstoned during this invocation.
    pub fn prune_retention(
        &self,
        policy: &RetentionPolicy,
        now_ms: i64,
    ) -> Result<usize, StorageError> {
        Ok(self
            .prune_retention_returning_ids(policy, now_ms)?
            .affected_count)
    }

    /// Two-stage retention pass executing bounded [`PRUNE_RETENTION_STAGE1_BATCH_LIMIT`]-row
    /// `IMMEDIATE` transactions until retention converges, releasing the SQLite connection lock
    /// between micro-batches so foreground clipboard writes are never starved.
    ///
    /// Returns both the exact IDs evicted from `active` state (for `O(k)` incremental `HotIndex`
    /// updates) and the total deduplicated affected count.
    pub fn prune_retention_returning_ids(
        &self,
        policy: &RetentionPolicy,
        now_ms: i64,
    ) -> Result<PruneRetentionOutcome, StorageError> {
        let prune_by_days = policy.max_days > 0;
        let prune_by_items = policy.max_items > 0;
        let cutoff_ms = now_ms.saturating_sub((policy.max_days as i64) * 86_400_000);
        let grace_cutoff_ms = now_ms.saturating_sub(PENDING_EVICTION_GRACE_MS);

        let mut affected_ids = BTreeSet::new();
        let mut removed_active_ids = Vec::new();
        let mut orphaned_blobs = BTreeSet::new();
        let mut tombstoned_any = false;

        loop {
            let stage1_moved = {
                let mut conn = self.lock_conn()?;
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(|err| StorageError::Database(format!("prune_retention tx: {err}")))?;

                let mut moved_this_batch = 0usize;

                // Stage 1: Move overflowing unprotected `active` items into `pending_eviction`
                // in bounded micro-batches of `PRUNE_RETENTION_STAGE1_BATCH_LIMIT`.
                if prune_by_days || prune_by_items {
                    let mut conditions = Vec::new();
                    let mut bind_vals: Vec<rusqlite::types::Value> = Vec::new();

                    if prune_by_days {
                        bind_vals.push(rusqlite::types::Value::Integer(cutoff_ms));
                        conditions.push(format!("updated_at < ?{}", bind_vals.len()));
                    }
                    if prune_by_items {
                        let boundary_sql = format!(
                            "SELECT updated_at, id FROM clip_items
                             WHERE {UNPROTECTED_ACTIVE_CLAUSE}
                             ORDER BY updated_at DESC, id DESC
                             LIMIT 1 OFFSET ?1"
                        );
                        let overflow_boundary: Option<(i64, i64)> = tx
                            .query_row(&boundary_sql, params![policy.max_items as i64], |r| {
                                Ok((r.get(0)?, r.get(1)?))
                            })
                            .optional()
                            .map_err(|err| {
                                StorageError::Database(format!(
                                    "prune stage1 boundary lookup failed: {err}"
                                ))
                            })?;
                        if let Some((bound_updated_at, bound_id)) = overflow_boundary {
                            bind_vals.push(rusqlite::types::Value::Integer(bound_updated_at));
                            let ts_idx = bind_vals.len();
                            bind_vals.push(rusqlite::types::Value::Integer(bound_id));
                            let id_idx = bind_vals.len();
                            conditions.push(format!(
                                "(updated_at < ?{ts_idx} OR (updated_at = ?{ts_idx} AND id <= ?{id_idx}))"
                            ));
                        }
                    }

                    if !conditions.is_empty() {
                        bind_vals.push(rusqlite::types::Value::Integer(
                            PRUNE_RETENTION_STAGE1_BATCH_LIMIT as i64,
                        ));
                        let stage1_sql = format!(
                            "SELECT id, COALESCE(sync_uuid, '')
                             FROM clip_items
                             WHERE {UNPROTECTED_ACTIVE_CLAUSE}
                               AND ({})
                             ORDER BY updated_at ASC, id ASC
                             LIMIT ?{}",
                            conditions.join(" OR "),
                            bind_vals.len()
                        );

                        let stage1_targets: Vec<(i64, String)> = {
                            let mut stmt = tx.prepare(&stage1_sql).map_err(|err| {
                                StorageError::Database(format!(
                                    "prune stage1 prepare failed: {err}"
                                ))
                            })?;
                            let rows = stmt
                                .query_map(rusqlite::params_from_iter(bind_vals), |r| {
                                    Ok((r.get(0)?, r.get(1)?))
                                })
                                .map_err(|err| {
                                    StorageError::Database(format!(
                                        "prune stage1 query failed: {err}"
                                    ))
                                })?;
                            let mut list = Vec::new();
                            for row in rows {
                                list.push(
                                    row.map_err(|err| StorageError::Database(err.to_string()))?,
                                );
                            }
                            list
                        };

                        moved_this_batch = stage1_targets.len();
                        if !stage1_targets.is_empty() {
                            let mut upd = tx
                                .prepare(
                                    "UPDATE clip_items
                                     SET lifecycle_state = 'pending_eviction',
                                         deleted_at = ?1,
                                         sync_uuid = ?2,
                                         hlc_clock = ?3
                                     WHERE id = ?4",
                                )
                                .map_err(|err| {
                                    StorageError::Database(format!(
                                        "prune stage1 update prepare: {err}"
                                    ))
                                })?;

                            for (id, cur_uuid) in stage1_targets {
                                let sync_uuid = ensure_item_uuid(cur_uuid, now_ms);
                                let hlc = self.next_hlc_sortable(now_ms);
                                upd.execute(params![now_ms, sync_uuid, hlc, id]).map_err(
                                    |err| {
                                        StorageError::Database(format!(
                                            "prune stage1 update {id}: {err}"
                                        ))
                                    },
                                )?;
                                affected_ids.insert(id);
                                removed_active_ids.push(ClipItemId(id));
                            }
                        }
                    }
                }

                // Stage 2: Tombstone pending-eviction items older than 72h, overflowing the
                // 500-item pool cap, or exceeding the 256 MiB retained byte ceiling (oldest first).
                let pool_rows: Vec<(i64, String, i64, u64)> = {
                    let mut stmt = tx
                        .prepare(
                            "SELECT id, COALESCE(sync_uuid, ''), COALESCE(deleted_at, 0), MAX(byte_size, 0)
                             FROM clip_items
                             WHERE lifecycle_state = 'pending_eviction'
                             ORDER BY COALESCE(deleted_at, 0) ASC, updated_at ASC, id ASC",
                        )
                        .map_err(|err| {
                            StorageError::Database(format!("prune stage2 prepare failed: {err}"))
                        })?;
                    let rows = stmt
                        .query_map([], |r| {
                            let size_i64: i64 = r.get(3)?;
                            Ok((r.get(0)?, r.get(1)?, r.get(2)?, size_i64.max(0) as u64))
                        })
                        .map_err(|err| {
                            StorageError::Database(format!("prune stage2 query failed: {err}"))
                        })?;
                    let mut list = Vec::new();
                    for row in rows {
                        list.push(row.map_err(|err| StorageError::Database(err.to_string()))?);
                    }
                    list
                };

                let mut evict_flags = vec![false; pool_rows.len()];
                let mut kept_items = 0usize;
                let mut kept_bytes = 0u64;
                for idx in (0..pool_rows.len()).rev() {
                    let (_, _, deleted_at, item_bytes) = &pool_rows[idx];
                    if *deleted_at <= grace_cutoff_ms {
                        evict_flags[idx] = true;
                        continue;
                    }
                    let next_bytes = kept_bytes.saturating_add(*item_bytes);
                    let exceeds_items = kept_items >= MAX_PENDING_EVICTION_POOL_ITEMS;
                    let exceeds_bytes =
                        kept_items > 0 && next_bytes > MAX_PENDING_EVICTION_POOL_BYTES;
                    if exceeds_items || exceeds_bytes {
                        evict_flags[idx] = true;
                    } else {
                        kept_items += 1;
                        kept_bytes = next_bytes;
                    }
                }

                for (idx, (id, cur_uuid, _, _)) in pool_rows.into_iter().enumerate() {
                    if evict_flags[idx] {
                        let sync_uuid = ensure_item_uuid(cur_uuid, now_ms);
                        let hlc = self.next_hlc_sortable(now_ms);
                        for hash in tombstone_item_tx(&tx, id, &sync_uuid, &hlc, now_ms)? {
                            orphaned_blobs.insert(hash);
                        }
                        affected_ids.insert(id);
                        tombstoned_any = true;
                    }
                }

                tx.commit().map_err(|err| {
                    StorageError::Database(format!("prune_retention commit failed: {err}"))
                })?;
                moved_this_batch
            };

            if stage1_moved < PRUNE_RETENTION_STAGE1_BATCH_LIMIT {
                break;
            }
        }

        for hash in orphaned_blobs {
            self.gc_blob_if_unreferenced(&hash)?;
        }
        if tombstoned_any {
            let _ = self.reclaim_disk_space();
        }
        Ok(PruneRetentionOutcome {
            removed_active_ids,
            affected_count: affected_ids.len(),
        })
    }

    /// Queries live item count, total retained payload bytes, and oldest eviction timestamp
    /// across all entries currently residing in the `pending_eviction` buffer.
    pub fn pending_eviction_stats(&self) -> Result<PendingEvictionStats, StorageError> {
        let conn = self.lock_conn()?;
        let (count, total_bytes, oldest): (i64, i64, Option<i64>) = conn
            .query_row(
                "SELECT COUNT(*),
                        COALESCE(
                            SUM(
                                MAX(
                                    c.byte_size,
                                    COALESCE(
                                        (SELECT SUM(f.byte_size) FROM item_formats f WHERE f.item_id = c.id),
                                        0
                                    )
                                )
                            ),
                            0
                        ),
                        MIN(c.deleted_at)
                 FROM clip_items c
                 WHERE c.lifecycle_state = 'pending_eviction'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .map_err(|err| {
                StorageError::Database(format!("pending_eviction_stats query failed: {err}"))
            })?;

        let item_count = count.max(0) as u64;
        Ok(PendingEvictionStats {
            item_count,
            total_bytes: total_bytes.max(0) as u64,
            oldest_evicted_at_ms: if item_count == 0 { None } else { oldest },
        })
    }

    /// Losslessly restores every record in the `pending_eviction` buffer back to `active` status
    /// with its original `1:N` `item_formats`, inline payloads, and CAS image/native blobs intact.
    pub fn restore_all_pending_eviction(&self, now_ms: i64) -> Result<usize, StorageError> {
        let mut conn = self.lock_conn()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|err| {
                StorageError::Database(format!("restore_all_pending_eviction tx: {err}"))
            })?;

        let rows: Vec<(i64, String, String)> = {
            let mut stmt = tx
                .prepare(
                    "SELECT id, COALESCE(sync_uuid, ''), content_hash
                     FROM clip_items
                     WHERE lifecycle_state = 'pending_eviction'
                     ORDER BY updated_at ASC, id ASC",
                )
                .map_err(|err| {
                    StorageError::Database(format!("restore_all_pending_eviction prepare: {err}"))
                })?;
            let mapped = stmt
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .map_err(|err| {
                    StorageError::Database(format!("restore_all_pending_eviction query: {err}"))
                })?;
            let mut list = Vec::new();
            for row in mapped {
                list.push(row.map_err(|err| StorageError::Database(err.to_string()))?);
            }
            list
        };

        if rows.is_empty() {
            return Ok(0);
        }

        let restored_count = rows.len();
        {
            let mut upd = tx
                .prepare(
                    "UPDATE clip_items
                     SET lifecycle_state = 'active',
                         deleted_at = NULL,
                         sync_uuid = ?1,
                         hlc_clock = ?2
                     WHERE id = ?3",
                )
                .map_err(|err| {
                    StorageError::Database(format!(
                        "restore_all_pending_eviction update prepare: {err}"
                    ))
                })?;

            for (id, cur_uuid, content_hash) in rows {
                let sync_uuid = ensure_item_uuid(cur_uuid, now_ms);
                let hlc = self.next_hlc_sortable(now_ms);
                upd.execute(params![sync_uuid, hlc, id]).map_err(|err| {
                    StorageError::Database(format!("restore pending item {id} failed: {err}"))
                })?;
                let payload = json!({
                    "content_hash": content_hash,
                    "restored_from": "pending_eviction",
                })
                .to_string();
                append_sync_oplog_tx(&tx, &sync_uuid, SyncOpKind::Upsert, &hlc, &payload, now_ms)?;
            }
        }

        tx.commit().map_err(|err| {
            StorageError::Database(format!("restore_all_pending_eviction commit: {err}"))
        })?;
        Ok(restored_count)
    }

    /// Losslessly restores a single `pending_eviction` record back to `active` status.
    /// Returns `Ok(false)` when `id` does not exist or is not currently in `pending_eviction`.
    pub fn restore_pending_eviction_item(
        &self,
        id: ClipItemId,
        now_ms: i64,
    ) -> Result<bool, StorageError> {
        let mut conn = self.lock_conn()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|err| {
                StorageError::Database(format!("restore_pending_eviction_item tx: {err}"))
            })?;

        let row: Option<(String, String)> = tx
            .query_row(
                "SELECT COALESCE(sync_uuid, ''), content_hash
                 FROM clip_items
                 WHERE id = ?1 AND lifecycle_state = 'pending_eviction'",
                params![id.0],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(|err| {
                StorageError::Database(format!("restore_pending_eviction_item lookup: {err}"))
            })?;

        let Some((cur_uuid, content_hash)) = row else {
            return Ok(false);
        };

        let sync_uuid = ensure_item_uuid(cur_uuid, now_ms);
        let hlc = self.next_hlc_sortable(now_ms);
        tx.execute(
            "UPDATE clip_items
             SET lifecycle_state = 'active',
                 deleted_at = NULL,
                 sync_uuid = ?1,
                 hlc_clock = ?2
             WHERE id = ?3",
            params![sync_uuid, hlc, id.0],
        )
        .map_err(|err| {
            StorageError::Database(format!("restore_pending_eviction_item update: {err}"))
        })?;

        let payload = json!({
            "content_hash": content_hash,
            "restored_from": "pending_eviction",
        })
        .to_string();
        append_sync_oplog_tx(&tx, &sync_uuid, SyncOpKind::Upsert, &hlc, &payload, now_ms)?;

        tx.commit().map_err(|err| {
            StorageError::Database(format!("restore_pending_eviction_item commit: {err}"))
        })?;
        Ok(true)
    }

    /// Immediately converts every entry in the `pending_eviction` buffer into a `tombstone`,
    /// garbage-collects all unreferenced CAS blobs and thumbnails, and reclaims SQLite space.
    pub fn purge_pending_eviction_now(&self, now_ms: i64) -> Result<usize, StorageError> {
        let (orphaned, purged_count) = {
            let mut conn = self.lock_conn()?;
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(|err| {
                    StorageError::Database(format!("purge_pending_eviction_now tx: {err}"))
                })?;

            let targets: Vec<(i64, String)> = {
                let mut stmt = tx
                    .prepare(
                        "SELECT id, COALESCE(sync_uuid, '')
                         FROM clip_items
                         WHERE lifecycle_state = 'pending_eviction'",
                    )
                    .map_err(|err| {
                        StorageError::Database(format!("purge_pending_eviction_now prepare: {err}"))
                    })?;
                let rows = stmt
                    .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
                    .map_err(|err| {
                        StorageError::Database(format!("purge_pending_eviction_now query: {err}"))
                    })?;
                let mut list = Vec::new();
                for row in rows {
                    list.push(row.map_err(|err| StorageError::Database(err.to_string()))?);
                }
                list
            };

            let mut blobs = BTreeSet::new();
            for (id, cur_uuid) in &targets {
                let sync_uuid = ensure_item_uuid(cur_uuid.clone(), now_ms);
                let hlc = self.next_hlc_sortable(now_ms);
                for hash in tombstone_item_tx(&tx, *id, &sync_uuid, &hlc, now_ms)? {
                    blobs.insert(hash);
                }
            }
            let count = targets.len();
            tx.commit().map_err(|err| {
                StorageError::Database(format!("purge_pending_eviction_now commit: {err}"))
            })?;
            (blobs, count)
        };

        for hash in orphaned {
            self.gc_blob_if_unreferenced(&hash)?;
        }
        if purged_count > 0 {
            let _ = self.reclaim_disk_space();
        }
        Ok(purged_count)
    }

    /// Aggregates all tags bound to `lifecycle_state = 'active'` clips together with their active
    /// item counts, ordered by `item_count DESC, name ASC`.
    pub fn list_all_tags(&self) -> Result<Vec<TagSummary>, StorageError> {
        let conn = self.lock_conn()?;
        let mut stmt = conn
            .prepare(
                "SELECT t.name, COUNT(it.item_id) AS cnt
                 FROM tags t
                 JOIN item_tags it ON it.tag_id = t.id
                 JOIN clip_items c ON c.id = it.item_id
                 WHERE c.lifecycle_state = 'active'
                 GROUP BY t.id, t.name
                 HAVING cnt > 0
                 ORDER BY cnt DESC, t.name ASC",
            )
            .map_err(|err| StorageError::Database(format!("prepare list_all_tags: {err}")))?;

        let rows = stmt
            .query_map([], |r| {
                let name: String = r.get(0)?;
                let cnt: i64 = r.get(1)?;
                Ok(TagSummary {
                    name,
                    item_count: cnt.max(0) as u64,
                })
            })
            .map_err(|err| StorageError::Database(format!("query list_all_tags: {err}")))?;

        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(|err| StorageError::Database(err.to_string()))?);
        }
        Ok(out)
    }

    /// Idempotently synchronizes the tag set of an active item to `tags` inside a single
    /// `IMMEDIATE` transaction, stripping leading `#` prefixes, deduplicating case-insensitively,
    /// recording a differential `SyncOpKind::Metadata` oplog entry when modified, and returning
    /// the resulting sorted tag names.
    pub fn set_item_tags(
        &self,
        item_id: ClipItemId,
        tags: &[String],
        now_ms: i64,
    ) -> Result<Vec<String>, StorageError> {
        let mut desired_by_lower: BTreeMap<String, String> = BTreeMap::new();
        for raw in tags {
            if let Some(clean) = normalize_tag_input(raw) {
                let lower = clean.to_lowercase();
                desired_by_lower.entry(lower).or_insert(clean);
            }
        }

        let mut conn = self.lock_conn()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|err| StorageError::Database(format!("set_item_tags tx failed: {err}")))?;

        let cur_uuid: Option<String> = tx
            .query_row(
                "SELECT COALESCE(sync_uuid, '')
                 FROM clip_items
                 WHERE id = ?1 AND lifecycle_state = 'active'",
                params![item_id.0],
                |r| r.get(0),
            )
            .optional()
            .map_err(|err| StorageError::Database(format!("set_item_tags item lookup: {err}")))?;

        let Some(cur_uuid) = cur_uuid else {
            return Err(StorageError::NotFound(item_id.to_string()));
        };

        let existing_pairs: Vec<(i64, String)> = {
            let mut stmt = tx
                .prepare(
                    "SELECT t.id, t.name
                     FROM item_tags it
                     JOIN tags t ON t.id = it.tag_id
                     WHERE it.item_id = ?1
                     ORDER BY t.name ASC",
                )
                .map_err(|err| {
                    StorageError::Database(format!("set_item_tags read current prepare: {err}"))
                })?;
            let rows = stmt
                .query_map(params![item_id.0], |r| Ok((r.get(0)?, r.get(1)?)))
                .map_err(|err| {
                    StorageError::Database(format!("set_item_tags read current query: {err}"))
                })?;
            let mut list = Vec::new();
            for row in rows {
                list.push(row.map_err(|err| StorageError::Database(err.to_string()))?);
            }
            list
        };

        let mut current_by_lower: BTreeMap<String, (i64, String)> = BTreeMap::new();
        for (tid, tname) in existing_pairs {
            current_by_lower.insert(tname.to_lowercase(), (tid, tname));
        }

        let mut removed_names = Vec::new();
        for (lower_key, (tid, tname)) in &current_by_lower {
            if !desired_by_lower.contains_key(lower_key) {
                tx.execute(
                    "DELETE FROM item_tags WHERE item_id = ?1 AND tag_id = ?2",
                    params![item_id.0, tid],
                )
                .map_err(|err| {
                    StorageError::Database(format!("set_item_tags delete {tname}: {err}"))
                })?;
                removed_names.push(tname.clone());
            }
        }

        let mut added_names = Vec::new();
        let mut final_tags = Vec::with_capacity(desired_by_lower.len());
        for (lower_key, desired_name) in desired_by_lower {
            if let Some((_, existing_name)) = current_by_lower.get(&lower_key) {
                final_tags.push(existing_name.clone());
            } else {
                let (tag_id, canonical_name) =
                    resolve_or_insert_tag_tx(&tx, &desired_name, now_ms)?;
                tx.execute(
                    "INSERT OR IGNORE INTO item_tags (item_id, tag_id) VALUES (?1, ?2)",
                    params![item_id.0, tag_id],
                )
                .map_err(|err| {
                    StorageError::Database(format!("set_item_tags link {canonical_name}: {err}"))
                })?;
                added_names.push(canonical_name.clone());
                final_tags.push(canonical_name);
            }
        }

        final_tags.sort();
        final_tags.dedup();

        if !added_names.is_empty() || !removed_names.is_empty() {
            let sync_uuid = ensure_item_uuid(cur_uuid, now_ms);
            let hlc = self.next_hlc_sortable(now_ms);
            tx.execute(
                "UPDATE clip_items SET sync_uuid = ?1, hlc_clock = ?2 WHERE id = ?3",
                params![sync_uuid, hlc, item_id.0],
            )
            .map_err(|err| StorageError::Database(format!("set_item_tags update hlc: {err}")))?;

            let payload = json!({
                "field": "tags",
                "added": added_names,
                "removed": removed_names,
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
        }

        tx.commit()
            .map_err(|err| StorageError::Database(format!("set_item_tags commit failed: {err}")))?;
        Ok(final_tags)
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    use cbx_model::{
        BlobStorePort, CANONICAL_MIME_IMAGE_PNG, CANONICAL_MIME_TEXT_HTML,
        CANONICAL_MIME_TEXT_PLAIN, CapturedNativeFormat, ClipKind, ClipboardPayload, FilterTab,
        OsKind, SmartSubtype,
    };
    use proptest::prelude::*;
    use rusqlite::Connection;

    use super::*;
    use crate::crypto::{BlobStore, sha256_hex};
    use crate::history_formats::NewFormatRecord;
    use crate::history_merge::SAME_PLAIN_MERGE_WINDOW_MS;
    use crate::history_repo::NewClipRecord;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    struct TempDirGuard {
        path: PathBuf,
    }

    impl TempDirGuard {
        fn new(label: &str) -> Result<Self, std::io::Error> {
            let path = std::env::temp_dir().join(format!(
                "cbx_evict_pool_{label}_{}_{}",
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

    fn make_plain_record(plain: &str, app: &str, ts: i64) -> NewClipRecord {
        NewClipRecord {
            content_hash: sha256_hex(plain.as_bytes()),
            kind: ClipKind::Text,
            subtype: SmartSubtype::Plain,
            detected_lang: None,
            preview_text: plain.to_owned(),
            search_text: plain.to_owned(),
            pinyin_index: String::new(),
            payload_inline: Some(plain.to_owned()),
            blob_ref: None,
            thumb_ref: None,
            meta_json: "{}".to_owned(),
            source_app_name: Some(app.to_owned()),
            source_app_id: None,
            byte_size: plain.len() as u64,
            timestamp_ms: ts,
            formats: vec![NewFormatRecord::canonical_inline(
                CANONICAL_MIME_TEXT_PLAIN,
                plain.as_bytes().to_vec(),
            )],
        }
    }

    #[test]
    fn counterexample_reingest_duplicate_and_progressive_merge_preserve_item_tags_and_protect_from_eviction()
    -> TestResult {
        let dir = TempDirGuard::new("reingest_merge_tags")?;
        let blobs: Arc<dyn BlobStorePort> = Arc::new(BlobStore::new(dir.path().join("blobs"))?);
        let store = HistoryStore::open(&dir.path().join("history.db"), blobs)?;

        let plain = "critical tagged architecture snippet";
        let first_out = store.ingest_record(
            &make_plain_record(plain, "Editor", 1_000),
            Some(plain),
            SAME_PLAIN_MERGE_WINDOW_MS,
        )?;
        assert!(first_out.was_newly_created);
        let item_id = first_out.id;

        // Attach `#important` tag via set_item_tags.
        let assigned = store.set_item_tags(item_id, &["#important".to_owned()], 1_050)?;
        assert_eq!(assigned, vec!["important".to_owned()]);

        // 1. Progressive `<= 650ms` HTML rich-format merge with identical plain text must keep `#important`.
        let html = "<pre><code>critical tagged architecture snippet</code></pre>";
        let rich_json = json!({ "plain": plain, "html": html, "rtf": null }).to_string();
        let rich_rec = NewClipRecord {
            content_hash: sha256_hex(rich_json.as_bytes()),
            kind: ClipKind::RichText,
            subtype: SmartSubtype::Code,
            detected_lang: None,
            preview_text: plain.to_owned(),
            search_text: plain.to_owned(),
            pinyin_index: String::new(),
            payload_inline: Some(rich_json.clone()),
            blob_ref: None,
            thumb_ref: None,
            meta_json: "{}".to_owned(),
            source_app_name: Some("Editor".to_owned()),
            source_app_id: None,
            byte_size: rich_json.len() as u64,
            timestamp_ms: 1_250,
            formats: vec![
                NewFormatRecord::canonical_inline(
                    CANONICAL_MIME_TEXT_PLAIN,
                    plain.as_bytes().to_vec(),
                ),
                NewFormatRecord::canonical_inline(
                    CANONICAL_MIME_TEXT_HTML,
                    html.as_bytes().to_vec(),
                ),
            ],
        };
        let merged_out = store.ingest_record(&rich_rec, Some(plain), SAME_PLAIN_MERGE_WINDOW_MS)?;
        assert_eq!(merged_out.id, item_id);
        assert!(!merged_out.was_newly_created);
        assert_eq!(
            store.get_item(item_id)?.summary.tags,
            vec!["important".to_owned()]
        );

        // 2. Subsequent exact-duplicate re-copy and within-window plain re-copy must also keep `#important`.
        let mut dup_rich = rich_rec.clone();
        dup_rich.timestamp_ms = 5_000;
        let dup_out = store.ingest_record(&dup_rich, Some(plain), SAME_PLAIN_MERGE_WINDOW_MS)?;
        assert_eq!(dup_out.id, item_id);
        assert_eq!(
            store.get_item(item_id)?.summary.tags,
            vec!["important".to_owned()]
        );

        let plain_followup = store.ingest_record(
            &make_plain_record(plain, "Editor", 5_200),
            Some(plain),
            SAME_PLAIN_MERGE_WINDOW_MS,
        )?;
        assert_eq!(plain_followup.id, item_id);
        assert_eq!(
            store.get_item(item_id)?.summary.tags,
            vec!["important".to_owned()]
        );

        // 3. Insert newer untagged ordinary items and prune with `max_items = 1`:
        //    the older `#important` item must remain 100% exempt and active!
        let _untagged_1 = store.upsert_item(&make_plain_record("ephemeral 1", "Notes", 10_000))?;
        let untagged_2 = store.upsert_item(&make_plain_record("ephemeral 2", "Notes", 20_000))?;

        let strict_policy = RetentionPolicy {
            max_days: 0,
            max_items: 1,
            max_item_bytes: 1024 * 1024,
        };
        let evicted = store.prune_retention(&strict_policy, 30_000)?;
        assert_eq!(evicted, 1);
        assert_eq!(store.pending_eviction_stats()?.item_count, 1);

        let surviving_tagged = store.get_item(item_id)?;
        assert_eq!(surviving_tagged.summary.tags, vec!["important".to_owned()]);
        assert!(store.get_item(untagged_2).is_ok());
        assert_eq!(
            store.list_all_tags()?,
            vec![TagSummary {
                name: "important".to_owned(),
                item_count: 1,
            }]
        );

        Ok(())
    }

    #[test]
    fn two_stage_pending_eviction_preserves_multiformat_blobs_allows_lossless_restore_and_gcs_after_grace()
    -> TestResult {
        let dir = TempDirGuard::new("two_stage_multiformat_gc")?;
        let db_path = dir.path().join("history.db");
        let blobs: Arc<dyn BlobStorePort> = Arc::new(BlobStore::new(dir.path().join("blobs"))?);
        let store = HistoryStore::open(&db_path, Arc::clone(&blobs))?;

        // 1. Persist a multi-format RichText + large Windows native blob item and a blob-backed Image item.
        let native_stream: Vec<u8> = (0..(80 * 1024))
            .map(|i| ((i * 17 + 3) & 0xFF) as u8)
            .collect();
        let native_blob_hash = blobs.put_bytes(&native_stream)?;
        let rich_plain = "Sheet1!A1:B2";
        let rich_html = "<table><tr><td>42</td></tr></table>";
        let rich_json = json!({ "plain": rich_plain, "html": rich_html, "rtf": null }).to_string();
        let rich_id = store.upsert_item(&NewClipRecord {
            content_hash: sha256_hex(rich_json.as_bytes()),
            kind: ClipKind::RichText,
            subtype: SmartSubtype::Plain,
            detected_lang: None,
            preview_text: rich_plain.to_owned(),
            search_text: rich_plain.to_owned(),
            pinyin_index: String::new(),
            payload_inline: Some(rich_json.clone()),
            blob_ref: None,
            thumb_ref: None,
            meta_json: "{}".to_owned(),
            source_app_name: Some("Calc".to_owned()),
            source_app_id: None,
            byte_size: rich_json.len() as u64,
            timestamp_ms: 1_000,
            formats: vec![
                NewFormatRecord::canonical_inline(
                    CANONICAL_MIME_TEXT_PLAIN,
                    rich_plain.as_bytes().to_vec(),
                ),
                NewFormatRecord::canonical_inline(
                    CANONICAL_MIME_TEXT_HTML,
                    rich_html.as_bytes().to_vec(),
                ),
                NewFormatRecord::native_blob(
                    OsKind::Windows,
                    "Biff12",
                    native_blob_hash.clone(),
                    native_stream.len() as u64,
                ),
            ],
        })?;

        let fake_png_bytes: Vec<u8> = b"\x89PNG\r\n\x1a\nsynthetic-image-payload-bytes".to_vec();
        let img_blob_hash = blobs.put_uncompressed_bytes(&fake_png_bytes)?;
        let thumb_bytes: Vec<u8> = b"synthetic-thumbnail-bytes".to_vec();
        let thumb_blob_hash = blobs.put_uncompressed_bytes(&thumb_bytes)?;
        let img_id = store.upsert_item(&NewClipRecord {
            content_hash: sha256_hex(&fake_png_bytes),
            kind: ClipKind::Image,
            subtype: SmartSubtype::Plain,
            detected_lang: None,
            preview_text: "Image 100x80".to_owned(),
            search_text: "image 100x80".to_owned(),
            pinyin_index: String::new(),
            payload_inline: None,
            blob_ref: Some(img_blob_hash.clone()),
            thumb_ref: Some(thumb_blob_hash.clone()),
            meta_json: r#"{"width":100,"height":80}"#.to_owned(),
            source_app_name: Some("Capture".to_owned()),
            source_app_id: None,
            byte_size: fake_png_bytes.len() as u64,
            timestamp_ms: 2_000,
            formats: vec![NewFormatRecord::canonical_blob(
                CANONICAL_MIME_IMAGE_PNG,
                img_blob_hash.clone(),
                fake_png_bytes.len() as u64,
            )],
        })?;

        // Newer item pushes both `rich_id` and `img_id` past `max_items = 1`.
        let newest_id = store.upsert_item(&make_plain_record("newest keep", "Editor", 5_000))?;

        let policy = RetentionPolicy {
            max_days: 0,
            max_items: 1,
            max_item_bytes: 10 * 1024 * 1024,
        };
        let t0 = 10_000;
        assert_eq!(store.prune_retention(&policy, t0)?, 2);

        // Stage 1 verification: hidden from active queries, tracked in `pending_eviction_stats`,
        // and all CAS blobs remain untouched on disk.
        assert_eq!(store.total_count()?, 1);
        assert!(store.get_item(rich_id).is_err());
        assert!(store.get_item(img_id).is_err());
        assert!(store.get_item(newest_id).is_ok());

        let stats = store.pending_eviction_stats()?;
        assert_eq!(stats.item_count, 2);
        assert!(stats.total_bytes >= native_stream.len() as u64);
        assert_eq!(stats.oldest_evicted_at_ms, Some(t0));
        assert_eq!(blobs.get_bytes(&native_blob_hash)?, native_stream);
        assert_eq!(blobs.get_bytes(&img_blob_hash)?, fake_png_bytes);
        assert_eq!(blobs.get_bytes(&thumb_blob_hash)?, thumb_bytes);

        // Lossless restoration brings both multi-format and image records back with 100% fidelity.
        assert_eq!(store.restore_all_pending_eviction(t0 + 500)?, 2);
        assert_eq!(store.pending_eviction_stats()?.item_count, 0);
        assert_eq!(store.total_count()?, 3);

        let restored_batch = store.load_write_batch(rich_id, false, Some(OsKind::Windows))?;
        assert_eq!(
            restored_batch.primary,
            ClipboardPayload::RichText {
                plain: rich_plain.to_owned(),
                html: Some(rich_html.to_owned()),
                rtf: None,
            }
        );
        assert_eq!(
            restored_batch.native_formats,
            vec![CapturedNativeFormat {
                os_kind: OsKind::Windows,
                format_name: "Biff12".to_owned(),
                bytes: native_stream.clone(),
            }]
        );
        let restored_img_batch = store.load_write_batch(img_id, false, None)?;
        assert_eq!(
            restored_img_batch.primary,
            ClipboardPayload::Image {
                png_bytes: fake_png_bytes.clone(),
                width: 100,
                height: 80,
            }
        );

        // Evict again at `t1`, then advance past `t1 + PENDING_EVICTION_GRACE_MS + 1` -> Stage 2 tombstones & GCs blobs!
        let t1 = 50_000;
        assert_eq!(store.prune_retention(&policy, t1)?, 2);
        assert_eq!(store.pending_eviction_stats()?.item_count, 2);

        // Within grace period: 0 additional items affected, blobs still preserved.
        assert_eq!(
            store.prune_retention(&policy, t1 + PENDING_EVICTION_GRACE_MS - 1)?,
            0
        );
        assert_eq!(store.pending_eviction_stats()?.item_count, 2);
        assert!(blobs.get_bytes(&native_blob_hash).is_ok());

        // Past 72h grace period: Stage 2 converts both to tombstones and deletes unreferenced `.blob` files.
        let expired_gc = store.prune_retention(&policy, t1 + PENDING_EVICTION_GRACE_MS + 1)?;
        assert_eq!(expired_gc, 2);
        assert_eq!(store.pending_eviction_stats()?.item_count, 0);
        assert!(blobs.get_bytes(&native_blob_hash).is_err());
        assert!(blobs.get_bytes(&img_blob_hash).is_err());
        assert!(blobs.get_bytes(&thumb_blob_hash).is_err());

        let raw_conn = Connection::open(&db_path)?;
        for evicted_id in [rich_id.0, img_id.0] {
            let state: String = raw_conn.query_row(
                "SELECT lifecycle_state FROM clip_items WHERE id = ?1",
                params![evicted_id],
                |r| r.get(0),
            )?;
            assert_eq!(state, "tombstone");
        }

        // Also verify immediate `purge_pending_eviction_now` deletes blobs without waiting 72h.
        let extra_blob = blobs.put_uncompressed_bytes(b"immediate-purge-blob-payload")?;
        let extra_id = store.upsert_item(&NewClipRecord {
            content_hash: sha256_hex(b"immediate-purge-item"),
            kind: ClipKind::Text,
            subtype: SmartSubtype::Plain,
            detected_lang: None,
            preview_text: "older purge target".to_owned(),
            search_text: "older purge target".to_owned(),
            pinyin_index: String::new(),
            payload_inline: None,
            blob_ref: Some(extra_blob.clone()),
            thumb_ref: None,
            meta_json: "{}".to_owned(),
            source_app_name: None,
            source_app_id: None,
            byte_size: 28,
            timestamp_ms: 1_500,
            formats: vec![NewFormatRecord::canonical_blob(
                CANONICAL_MIME_TEXT_PLAIN,
                extra_blob.clone(),
                28,
            )],
        })?;
        assert_eq!(
            store.prune_retention(&policy, t1 + PENDING_EVICTION_GRACE_MS + 100)?,
            1
        );
        assert!(store.get_item(extra_id).is_err());
        assert!(blobs.get_bytes(&extra_blob).is_ok());

        assert_eq!(
            store.purge_pending_eviction_now(t1 + PENDING_EVICTION_GRACE_MS + 200)?,
            1
        );
        assert_eq!(store.pending_eviction_stats()?.item_count, 0);
        assert!(blobs.get_bytes(&extra_blob).is_err());

        let _ = FilterTab::All;
        Ok(())
    }

    #[test]
    fn counterexample_multibatch_prune_retention_converges_and_deduplicates_affected_ids()
    -> TestResult {
        let dir = TempDirGuard::new("multibatch_prune")?;
        let blobs: Arc<dyn BlobStorePort> = Arc::new(BlobStore::new(dir.path().join("blobs"))?);
        let store = HistoryStore::open(&dir.path().join("history.db"), blobs)?;

        let total = PRUNE_RETENTION_STAGE1_BATCH_LIMIT + 140;
        let keep = 20usize;
        let mut protected_id = ClipItemId(0);
        for idx in 0..total {
            let id = store.upsert_item(&make_plain_record(
                &format!("batch-item-{idx}"),
                "Editor",
                10_000 + idx as i64,
            ))?;
            if idx == 0 {
                store.toggle_pin(id)?;
                protected_id = id;
            }
        }

        let policy = RetentionPolicy {
            max_days: 0,
            max_items: keep as u32,
            max_item_bytes: 1024 * 1024,
        };
        let outcome = store.prune_retention_returning_ids(&policy, 900_000)?;
        let expected_evicted = total - 1 - keep;
        assert_eq!(outcome.removed_active_ids.len(), expected_evicted);
        assert_eq!(outcome.affected_count, expected_evicted);
        assert_eq!(store.total_count()?, (keep + 1) as u64);
        assert!(store.get_item(protected_id).is_ok());
        assert_eq!(
            store.pending_eviction_stats()?.item_count,
            MAX_PENDING_EVICTION_POOL_ITEMS as u64
        );
        Ok(())
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(16))]
        #[test]
        fn proptest_two_stage_eviction_exempts_protected_items_and_restores_losslessly(
            flags in prop::collection::vec((0u8..5, 1u16..1000), 6..24),
            max_items in 1u32..5,
        ) {
            let Ok(dir) = TempDirGuard::new("prop_evict") else {
                return Err(TestCaseError::fail("temp dir creation failed"));
            };
            let Ok(blob_store) = BlobStore::new(dir.path().join("blobs")) else {
                return Err(TestCaseError::fail("blob store creation failed"));
            };
            let blobs: Arc<dyn BlobStorePort> = Arc::new(blob_store);
            let Ok(store) = HistoryStore::open(&dir.path().join("history.db"), blobs) else {
                return Err(TestCaseError::fail("history store open failed"));
            };
            let Ok(gid) = store.create_group("ProtectedGroup", 500) else {
                return Err(TestCaseError::fail("group creation failed"));
            };

            let mut protected_ids = BTreeSet::new();
            let total_inserted = flags.len();

            for (idx, (protection_kind, salt)) in flags.into_iter().enumerate() {
                let text = format!("prop-entry-{idx}-{salt}");
                let ts = 1_000 + (idx as i64) * 10;
                let Ok(id) = store.upsert_item(&make_plain_record(&text, "PropApp", ts)) else {
                    return Err(TestCaseError::fail("upsert failed"));
                };
                match protection_kind {
                    1 => {
                        let _ = store.toggle_pin(id);
                        protected_ids.insert(id);
                    }
                    2 => {
                        let _ = store.pin_item(id);
                        protected_ids.insert(id);
                    }
                    3 => {
                        let _ = store.assign_group(id, Some(gid));
                        protected_ids.insert(id);
                    }
                    4 => {
                        let _ = store.set_item_tags(id, &["#shield".to_owned()], ts + 1);
                        protected_ids.insert(id);
                    }
                    _ => {}
                }
            }

            let policy = RetentionPolicy {
                max_days: 0,
                max_items,
                max_item_bytes: 1024 * 1024,
            };
            let Ok(evicted) = store.prune_retention(&policy, 50_000) else {
                return Err(TestCaseError::fail("prune_retention failed"));
            };

            // Every protected item must remain active.
            for &pid in &protected_ids {
                prop_assert!(store.get_item(pid).is_ok());
            }

            let Ok(stats) = store.pending_eviction_stats() else {
                return Err(TestCaseError::fail("stats failed"));
            };
            prop_assert_eq!(stats.item_count as usize, evicted);

            // Restoring all pending-eviction records must bring active total_count back to 100%.
            let Ok(restored) = store.restore_all_pending_eviction(51_000) else {
                return Err(TestCaseError::fail("restore failed"));
            };
            prop_assert_eq!(restored, evicted);
            let Ok(active_after_restore) = store.total_count() else {
                return Err(TestCaseError::fail("total_count failed"));
            };
            prop_assert_eq!(active_after_restore as usize, total_inserted);
        }
    }
}
