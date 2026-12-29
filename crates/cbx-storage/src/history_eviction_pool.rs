//! Two-stage 72-hour pending-eviction retention buffer (`lifecycle_state = 'pending_eviction'`),
//! lossless multi-format and CAS-blob restoration, immediate buffer purging, idempotent tag-set
//! synchronization, and global active tag aggregation for [`HistoryStore`].

use std::collections::{BTreeMap, BTreeSet};

use cbx_domain::{
    ClipItemId, PendingEvictionStats, RetentionPolicy, StorageError, SyncOpKind, TagSummary, UuidV7,
};
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};
use serde_json::json;

use crate::history_formats::append_sync_oplog_tx;
use crate::history_maintenance::UNPROTECTED_ACTIVE_CLAUSE;
use crate::history_repo::{RetentionRepo, TaxonomyRepo, tombstone_item_tx};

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
        .map_err(|err| StorageError::database(format!("lookup existing tag failed: {err}")))?;

    if let Some(found) = existing {
        return Ok(found);
    }

    tx.execute(
        "INSERT OR IGNORE INTO tags (name, created_at) VALUES (?1, ?2)",
        params![normalized, now_ms],
    )
    .map_err(|err| StorageError::database(format!("insert tag failed: {err}")))?;

    tx.query_row(
        "SELECT id, name FROM tags WHERE name = ?1",
        params![normalized],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
    .map_err(|err| StorageError::database(format!("read inserted tag failed: {err}")))
}

impl RetentionRepo<'_> {
    /// Enforces two-stage retention limits (`max_days`, `max_items`) atomically:
    ///
    /// - **Stage 1 (`Active -> PendingEviction`)**: Unprotected active items exceeding `max_days`
    ///   or `max_items` (strictly exempting favorited, top-pinned, grouped, and `#tagged` items)
    ///   transition to `lifecycle_state = 'pending_eviction'` with `deleted_at = now_ms` while
    ///   preserving 100% of `item_formats` and `thumb_ref`.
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
                    .map_err(|err| StorageError::database(format!("prune_retention tx: {err}")))?;

                let moved_this_batch = self.enqueue_retention_overflow_batch(
                    &tx,
                    policy,
                    now_ms,
                    &mut affected_ids,
                    &mut removed_active_ids,
                )?;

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
                            StorageError::database(format!("prune stage2 prepare failed: {err}"))
                        })?;
                    let rows = stmt
                        .query_map([], |r| {
                            let size_i64: i64 = r.get(3)?;
                            Ok((r.get(0)?, r.get(1)?, r.get(2)?, size_i64.max(0) as u64))
                        })
                        .map_err(|err| {
                            StorageError::database(format!("prune stage2 query failed: {err}"))
                        })?;
                    let mut list = Vec::new();
                    for row in rows {
                        list.push(row.map_err(|err| StorageError::database(err.to_string()))?);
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
                    StorageError::database(format!("prune_retention commit failed: {err}"))
                })?;
                moved_this_batch
            };

            if stage1_moved < PRUNE_RETENTION_STAGE1_BATCH_LIMIT {
                break;
            }
        }

        let _gc_report = self.gc_blobs_post_commit(orphaned_blobs);
        if tombstoned_any {
            crate::fault_log::reclaim(self.0.reclaim_disk_space(), "prune_retention");
        }
        Ok(PruneRetentionOutcome {
            removed_active_ids,
            affected_count: affected_ids.len(),
        })
    }

    fn enqueue_retention_overflow_batch(
        &self,
        tx: &Transaction<'_>,
        policy: &RetentionPolicy,
        now_ms: i64,
        affected_ids: &mut BTreeSet<i64>,
        removed_active_ids: &mut Vec<ClipItemId>,
    ) -> Result<usize, StorageError> {
        // Stage 1: Move overflowing unprotected `active` items into `pending_eviction`
        // in bounded micro-batches of `PRUNE_RETENTION_STAGE1_BATCH_LIMIT`.
        if !policy.has_separate_image_policy() {
            return self.enqueue_scoped_retention_overflow_batch(
                tx,
                None,
                policy.max_days,
                policy.max_items,
                now_ms,
                PRUNE_RETENTION_STAGE1_BATCH_LIMIT,
                affected_ids,
                removed_active_ids,
            );
        }

        let mut moved_this_batch = 0usize;
        let scopes = [
            (
                "kind = 'image'",
                policy.effective_image_max_days(),
                policy.effective_image_max_items(),
            ),
            ("kind != 'image'", policy.max_days, policy.max_items),
        ];

        for (kind_predicate, max_days, max_items) in scopes {
            let remaining = PRUNE_RETENTION_STAGE1_BATCH_LIMIT.saturating_sub(moved_this_batch);
            if remaining == 0 {
                break;
            }
            moved_this_batch += self.enqueue_scoped_retention_overflow_batch(
                tx,
                Some(kind_predicate),
                max_days,
                max_items,
                now_ms,
                remaining,
                affected_ids,
                removed_active_ids,
            )?;
        }

        Ok(moved_this_batch)
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "scoped eviction helper receives transaction, kind filter, limits, clock, batch cap, and output accumulators"
    )]
    fn enqueue_scoped_retention_overflow_batch(
        &self,
        tx: &Transaction<'_>,
        kind_predicate: Option<&str>,
        max_days: u32,
        max_items: u32,
        now_ms: i64,
        batch_limit: usize,
        affected_ids: &mut BTreeSet<i64>,
        removed_active_ids: &mut Vec<ClipItemId>,
    ) -> Result<usize, StorageError> {
        let prune_by_days = max_days > 0;
        let prune_by_items = max_items > 0;
        if (!prune_by_days && !prune_by_items) || batch_limit == 0 {
            return Ok(0);
        }

        let cutoff_ms = now_ms.saturating_sub((max_days as i64) * 86_400_000);
        let scope_where = match kind_predicate {
            Some(predicate) => format!("{UNPROTECTED_ACTIVE_CLAUSE} AND {predicate}"),
            None => UNPROTECTED_ACTIVE_CLAUSE.to_owned(),
        };

        let mut conditions = Vec::new();
        let mut bind_vals: Vec<rusqlite::types::Value> = Vec::new();

        if prune_by_days {
            bind_vals.push(rusqlite::types::Value::Integer(cutoff_ms));
            conditions.push(format!("updated_at < ?{}", bind_vals.len()));
        }
        if prune_by_items {
            let boundary_sql = format!(
                "SELECT updated_at, id FROM clip_items
                 WHERE {scope_where}
                 ORDER BY updated_at DESC, id DESC
                 LIMIT 1 OFFSET ?1"
            );
            let overflow_boundary: Option<(i64, i64)> = tx
                .query_row(&boundary_sql, params![max_items as i64], |r| {
                    Ok((r.get(0)?, r.get(1)?))
                })
                .optional()
                .map_err(|err| {
                    StorageError::database(format!("prune stage1 boundary lookup failed: {err}"))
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

        if conditions.is_empty() {
            return Ok(0);
        }

        bind_vals.push(rusqlite::types::Value::Integer(batch_limit as i64));
        let stage1_sql = format!(
            "SELECT id, COALESCE(sync_uuid, '')
             FROM clip_items
             WHERE {scope_where}
               AND ({})
             ORDER BY updated_at ASC, id ASC
             LIMIT ?{}",
            conditions.join(" OR "),
            bind_vals.len()
        );

        let stage1_targets: Vec<(i64, String)> = {
            let mut stmt = tx.prepare(&stage1_sql).map_err(|err| {
                StorageError::database(format!("prune stage1 prepare failed: {err}"))
            })?;
            let rows = stmt
                .query_map(rusqlite::params_from_iter(bind_vals), |r| {
                    Ok((r.get(0)?, r.get(1)?))
                })
                .map_err(|err| {
                    StorageError::database(format!("prune stage1 query failed: {err}"))
                })?;
            let mut list = Vec::new();
            for row in rows {
                list.push(row.map_err(|err| StorageError::database(err.to_string()))?);
            }
            list
        };

        let moved_this_batch = stage1_targets.len();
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
                    StorageError::database(format!("prune stage1 update prepare: {err}"))
                })?;

            for (id, cur_uuid) in stage1_targets {
                let sync_uuid = ensure_item_uuid(cur_uuid, now_ms);
                let hlc = self.next_hlc_sortable(now_ms);
                upd.execute(params![now_ms, sync_uuid, hlc, id])
                    .map_err(|err| {
                        StorageError::database(format!("prune stage1 update {id}: {err}"))
                    })?;
                affected_ids.insert(id);
                removed_active_ids.push(ClipItemId(id));
            }
        }

        Ok(moved_this_batch)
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
                StorageError::database(format!("pending_eviction_stats query failed: {err}"))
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
                StorageError::database(format!("restore_all_pending_eviction tx: {err}"))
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
                    StorageError::database(format!("restore_all_pending_eviction prepare: {err}"))
                })?;
            let mapped = stmt
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .map_err(|err| {
                    StorageError::database(format!("restore_all_pending_eviction query: {err}"))
                })?;
            let mut list = Vec::new();
            for row in mapped {
                list.push(row.map_err(|err| StorageError::database(err.to_string()))?);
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
                    StorageError::database(format!(
                        "restore_all_pending_eviction update prepare: {err}"
                    ))
                })?;

            for (id, cur_uuid, content_hash) in rows {
                let sync_uuid = ensure_item_uuid(cur_uuid, now_ms);
                let hlc = self.next_hlc_sortable(now_ms);
                upd.execute(params![sync_uuid, hlc, id]).map_err(|err| {
                    StorageError::database(format!("restore pending item {id} failed: {err}"))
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
            StorageError::database(format!("restore_all_pending_eviction commit: {err}"))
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
                StorageError::database(format!("restore_pending_eviction_item tx: {err}"))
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
                StorageError::database(format!("restore_pending_eviction_item lookup: {err}"))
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
            StorageError::database(format!("restore_pending_eviction_item update: {err}"))
        })?;

        let payload = json!({
            "content_hash": content_hash,
            "restored_from": "pending_eviction",
        })
        .to_string();
        append_sync_oplog_tx(&tx, &sync_uuid, SyncOpKind::Upsert, &hlc, &payload, now_ms)?;

        tx.commit().map_err(|err| {
            StorageError::database(format!("restore_pending_eviction_item commit: {err}"))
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
                    StorageError::database(format!("purge_pending_eviction_now tx: {err}"))
                })?;

            let targets: Vec<(i64, String)> = {
                let mut stmt = tx
                    .prepare(
                        "SELECT id, COALESCE(sync_uuid, '')
                         FROM clip_items
                         WHERE lifecycle_state = 'pending_eviction'",
                    )
                    .map_err(|err| {
                        StorageError::database(format!("purge_pending_eviction_now prepare: {err}"))
                    })?;
                let rows = stmt
                    .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
                    .map_err(|err| {
                        StorageError::database(format!("purge_pending_eviction_now query: {err}"))
                    })?;
                let mut list = Vec::new();
                for row in rows {
                    list.push(row.map_err(|err| StorageError::database(err.to_string()))?);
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
                StorageError::database(format!("purge_pending_eviction_now commit: {err}"))
            })?;
            (blobs, count)
        };

        let _gc_report = self.gc_blobs_post_commit(orphaned);
        if purged_count > 0 {
            crate::fault_log::reclaim(self.0.reclaim_disk_space(), "purge_expired_otp");
        }
        Ok(purged_count)
    }
}

impl TaxonomyRepo<'_> {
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
            .map_err(|err| StorageError::database(format!("prepare list_all_tags: {err}")))?;

        let rows = stmt
            .query_map([], |r| {
                let name: String = r.get(0)?;
                let cnt: i64 = r.get(1)?;
                Ok(TagSummary {
                    name,
                    item_count: cnt.max(0) as u64,
                })
            })
            .map_err(|err| StorageError::database(format!("query list_all_tags: {err}")))?;

        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(|err| StorageError::database(err.to_string()))?);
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
            .map_err(|err| StorageError::database(format!("set_item_tags tx failed: {err}")))?;

        let cur_uuid: Option<String> = tx
            .query_row(
                "SELECT COALESCE(sync_uuid, '')
                 FROM clip_items
                 WHERE id = ?1 AND lifecycle_state = 'active'",
                params![item_id.0],
                |r| r.get(0),
            )
            .optional()
            .map_err(|err| StorageError::database(format!("set_item_tags item lookup: {err}")))?;

        let Some(cur_uuid) = cur_uuid else {
            return Err(StorageError::not_found(item_id.to_string()));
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
                    StorageError::database(format!("set_item_tags read current prepare: {err}"))
                })?;
            let rows = stmt
                .query_map(params![item_id.0], |r| Ok((r.get(0)?, r.get(1)?)))
                .map_err(|err| {
                    StorageError::database(format!("set_item_tags read current query: {err}"))
                })?;
            let mut list = Vec::new();
            for row in rows {
                list.push(row.map_err(|err| StorageError::database(err.to_string()))?);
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
                    StorageError::database(format!("set_item_tags delete {tname}: {err}"))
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
                    StorageError::database(format!("set_item_tags link {canonical_name}: {err}"))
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
            .map_err(|err| StorageError::database(format!("set_item_tags update hlc: {err}")))?;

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
            .map_err(|err| StorageError::database(format!("set_item_tags commit failed: {err}")))?;
        Ok(final_tags)
    }
}

#[cfg(test)]
#[path = "history_eviction_pool_tests.rs"]
mod tests;
