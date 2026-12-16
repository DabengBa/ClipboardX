//! Top-pin slot compaction, favorite toggling, custom collection group CRUD,
//! retention policy eviction, expired OTP cleanup, multi-table reference-counted blob GC,
//! and SQLite space reclamation.

use std::collections::{BTreeSet, HashSet};
use std::fs;
use std::path::Path;
use std::time::{Duration, SystemTime};

use cbx_model::{
    ClipItemId, ClipLifecycleState, Group, GroupId, MAX_GROUP_NAME_CHARS, PinMoveDirection,
    StorageError, SyncOpKind, UuidV7,
};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde_json::json;

use crate::history_formats::append_sync_oplog_tx;
use crate::history_queries::collect_mapped_rows;
use crate::history_repo::{HistoryStore, current_unix_ms, tombstone_item_tx};
use crate::history_sync::{SyncGroupOp, append_group_sync_op_tx};

pub(crate) const GC_BLOB_REFERENCED_EXISTS_SQL: &str = "
    SELECT EXISTS(SELECT 1 FROM clip_items WHERE blob_ref = ?1 AND blob_ref IS NOT NULL)
        OR EXISTS(SELECT 1 FROM clip_items WHERE thumb_ref = ?1 AND thumb_ref IS NOT NULL)
        OR EXISTS(SELECT 1 FROM item_formats WHERE blob_hash = ?1 AND blob_hash IS NOT NULL)
";

pub(crate) const UNPROTECTED_ACTIVE_CLAUSE: &str = "
    lifecycle_state = 'active'
    AND is_pinned = 0
    AND pin_order IS NULL
    AND group_id IS NULL
    AND NOT EXISTS (SELECT 1 FROM item_tags WHERE item_id = clip_items.id)
";

/// Validates and trims a custom group name, rejecting empty strings, control characters,
/// and overly long names.
pub fn validate_group_name(raw: &str) -> Result<&str, StorageError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(StorageError::Database(
            "group name cannot be empty".to_owned(),
        ));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(StorageError::Database(
            "group name cannot contain control characters".to_owned(),
        ));
    }
    if trimmed.chars().count() > MAX_GROUP_NAME_CHARS {
        return Err(StorageError::Database(format!(
            "group name cannot exceed {MAX_GROUP_NAME_CHARS} characters"
        )));
    }
    Ok(trimmed)
}

impl HistoryStore {
    /// Asks SQLite to release non-essential page cache memory during idle standby.
    pub fn shrink_memory(&self) {
        if let Ok(conn) = self.lock_conn() {
            let _ = conn.execute_batch("PRAGMA shrink_memory;");
        }
    }

    /// Flushes committed WAL frames back to `history.db` without blocking active readers.
    /// Intended for graceful shutdown / exit persistence.
    pub fn checkpoint_wal_passive(&self) {
        if let Ok(conn) = self.lock_conn() {
            let _ = conn.execute_batch("PRAGMA wal_checkpoint(PASSIVE);");
        }
    }

    /// Reclaims freed SQLite pages, truncates the WAL journal, and shrinks SQLite heap memory.
    pub fn reclaim_disk_space(&self) -> Result<(), StorageError> {
        let conn = self.lock_conn()?;
        conn.execute_batch(
            "PRAGMA incremental_vacuum; PRAGMA wal_checkpoint(TRUNCATE); PRAGMA shrink_memory;",
        )
        .map_err(|err| StorageError::Database(format!("reclaim_disk_space failed: {err}")))?;
        Ok(())
    }

    /// Toggles the favorite (`is_pinned`) status of an active item, updating `hlc_clock` and
    /// appending a `Metadata` synchronization oplog entry in the same transaction.
    pub fn toggle_pin(&self, id: ClipItemId) -> Result<bool, StorageError> {
        let now_ms = current_unix_ms();
        let hlc = self.next_hlc_sortable(now_ms);
        let mut conn = self.lock_conn()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|err| StorageError::Database(format!("toggle_pin tx failed: {err}")))?;

        let row: Option<(String, i64)> = tx
            .query_row(
                "SELECT COALESCE(sync_uuid, ''), is_pinned
                 FROM clip_items
                 WHERE id = ?1 AND lifecycle_state = 'active'",
                params![id.0],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(|err| StorageError::Database(format!("toggle_pin lookup failed: {err}")))?;

        let Some((cur_uuid, cur_pinned)) = row else {
            return Err(StorageError::NotFound(id.to_string()));
        };
        let sync_uuid = ensure_uuid(cur_uuid, now_ms);
        let next_pinned = i64::from(cur_pinned == 0);

        tx.execute(
            "UPDATE clip_items SET is_pinned = ?1, sync_uuid = ?2, hlc_clock = ?3 WHERE id = ?4",
            params![next_pinned, sync_uuid, hlc, id.0],
        )
        .map_err(|err| StorageError::Database(format!("toggle_pin failed: {err}")))?;

        let payload = json!({ "field": "is_pinned", "value": next_pinned != 0 }).to_string();
        append_sync_oplog_tx(
            &tx,
            &sync_uuid,
            SyncOpKind::Metadata,
            &hlc,
            &payload,
            now_ms,
        )?;

        tx.commit()
            .map_err(|err| StorageError::Database(format!("toggle_pin commit failed: {err}")))?;
        Ok(next_pinned != 0)
    }

    /// Appends an active item to the independent top-pin list, preserving any existing slot.
    pub fn pin_item(&self, id: ClipItemId) -> Result<i64, StorageError> {
        self.edit_pin(id, PinEdit::Append)?
            .ok_or_else(|| StorageError::NotFound(id.to_string()))
    }

    /// Removes a top pin and closes its slot. Returns whether the item was pinned.
    pub fn unpin_item(&self, id: ClipItemId) -> Result<bool, StorageError> {
        Ok(self.edit_pin(id, PinEdit::Remove)?.is_some())
    }

    pub fn move_pinned_item(
        &self,
        id: ClipItemId,
        direction: PinMoveDirection,
    ) -> Result<Option<i64>, StorageError> {
        self.edit_pin(id, PinEdit::Relative(direction))
    }

    /// Moves a pinned item to a zero-based index, clamped to the last available slot.
    pub fn move_pinned_to(
        &self,
        id: ClipItemId,
        target_index: usize,
    ) -> Result<Option<i64>, StorageError> {
        self.edit_pin(id, PinEdit::At(target_index))
    }

    fn edit_pin(&self, id: ClipItemId, edit: PinEdit) -> Result<Option<i64>, StorageError> {
        let mut conn = self.lock_conn()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|err| StorageError::Database(format!("edit pin tx: {err}")))?;
        let row: Option<(String, Option<i64>)> = tx
            .query_row(
                "SELECT COALESCE(sync_uuid, ''), pin_order FROM clip_items
                 WHERE id = ?1 AND lifecycle_state = 'active'",
                [id.0],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(|err| StorageError::Database(format!("edit pin lookup: {err}")))?;
        let Some((uuid, old)) = row else {
            return Ok(None);
        };
        let requested = match (edit, old) {
            (PinEdit::Append, None) => Some(i64::MAX),
            (PinEdit::Append, _) | (_, None) => return Ok(old),
            (PinEdit::Remove, _) => None,
            (PinEdit::Relative(direction), Some(slot)) => Some(match direction {
                PinMoveDirection::Up => slot.saturating_sub(1),
                PinMoveDirection::Down => slot.saturating_add(1),
                PinMoveDirection::Top => 1,
            }),
            (PinEdit::At(index), _) => {
                Some(i64::try_from(index).unwrap_or(i64::MAX).saturating_add(1))
            }
        };
        let next = shift_pin_neighbors(&tx, old, requested)?;
        if next == old {
            return Ok(old);
        }
        let now_ms = current_unix_ms();
        let sync_uuid = ensure_uuid(uuid, now_ms);
        let hlc = self.next_hlc_sortable(now_ms);
        tx.execute(
            "UPDATE clip_items SET pin_order = ?1, sync_uuid = ?2, hlc_clock = ?3 WHERE id = ?4",
            params![next, sync_uuid, hlc, id.0],
        )
        .map_err(|err| StorageError::Database(format!("edit pin update: {err}")))?;
        let payload = json!({ "field": "pin_order", "value": next }).to_string();
        append_sync_oplog_tx(
            &tx,
            &sync_uuid,
            SyncOpKind::Metadata,
            &hlc,
            &payload,
            now_ms,
        )?;
        tx.commit()
            .map_err(|err| StorageError::Database(format!("edit pin commit: {err}")))?;
        Ok(next.or(old))
    }

    /// Returns all active top pins in slot order without acquiring a write lock.
    pub fn list_pinned_ids(&self) -> Result<Vec<ClipItemId>, StorageError> {
        let conn = self.lock_conn()?;
        collect_mapped_rows(
            &conn,
            "SELECT id FROM clip_items
             WHERE lifecycle_state = 'active' AND pin_order IS NOT NULL
             ORDER BY pin_order, id",
            [],
            "load pinned ids",
            0,
            |r| r.get(0).map(ClipItemId),
        )
    }

    /// Lists all user-defined groups.
    pub fn list_groups(&self) -> Result<Vec<Group>, StorageError> {
        let conn = self.lock_conn()?;
        collect_mapped_rows(
            &conn,
            "SELECT id, name, color, sort_order, created_at FROM groups ORDER BY sort_order ASC, id ASC",
            [],
            "list_groups",
            0,
            |row| {
                Ok(Group {
                    id: GroupId(row.get(0)?),
                    name: row.get(1)?,
                    color: row.get(2)?,
                    sort_order: row.get(3)?,
                    created_at_ms: row.get(4)?,
                })
            },
        )
    }

    /// Creates a new custom group (or returns the existing group ID with the same name) and
    /// appends a causal group-creation oplog event when a new group is inserted.
    pub fn create_group(&self, name: &str, now_ms: i64) -> Result<GroupId, StorageError> {
        let trimmed = validate_group_name(name)?;
        let mut conn = self.lock_conn()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|err| StorageError::Database(format!("create_group tx: {err}")))?;
        let inserted = tx
            .execute(
                "INSERT OR IGNORE INTO groups (name, created_at) VALUES (?1, ?2)",
                params![trimmed, now_ms],
            )
            .map_err(|err| StorageError::Database(format!("create_group failed: {err}")))?;

        let id: i64 = tx
            .query_row(
                "SELECT id FROM groups WHERE name = ?1",
                params![trimmed],
                |r| r.get(0),
            )
            .map_err(|err| StorageError::Database(format!("lookup group failed: {err}")))?;

        if inserted > 0 {
            let hlc = self.next_hlc_sortable(now_ms);
            append_group_sync_op_tx(
                &tx,
                &hlc,
                &SyncGroupOp::Create {
                    name: trimmed.to_owned(),
                },
                now_ms,
            )?;
        }

        tx.commit()
            .map_err(|err| StorageError::Database(format!("create_group commit: {err}")))?;
        Ok(GroupId(id))
    }

    /// Renames an existing custom group atomically, returning [`StorageError::NotFound`] if the
    /// group does not exist or [`StorageError::Conflict`] if another group already owns `new_name`.
    /// Active clips assigned to this group emit `Metadata` oplog entries so E2EE sync converges.
    pub fn rename_group(&self, id: GroupId, new_name: &str) -> Result<String, StorageError> {
        let trimmed = validate_group_name(new_name)?;
        let now_ms = current_unix_ms();
        let payload = json!({ "field": "group_name", "value": trimmed }).to_string();

        let mut conn = self.lock_conn()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|err| StorageError::Database(format!("rename_group tx: {err}")))?;

        let current_name: Option<String> = tx
            .query_row(
                "SELECT name FROM groups WHERE id = ?1",
                params![id.0],
                |r| r.get(0),
            )
            .optional()
            .map_err(|err| StorageError::Database(format!("rename_group lookup: {err}")))?;
        let Some(current_name) = current_name else {
            return Err(StorageError::NotFound(format!("group {}", id.0)));
        };

        if current_name == trimmed {
            return Ok(current_name);
        }

        let conflicting: Option<i64> = tx
            .query_row(
                "SELECT id FROM groups WHERE name = ?1 AND id != ?2",
                params![trimmed, id.0],
                |r| r.get(0),
            )
            .optional()
            .map_err(|err| StorageError::Database(format!("rename_group conflict check: {err}")))?;
        if conflicting.is_some() {
            return Err(StorageError::Conflict(format!(
                "group name '{trimmed}' already exists"
            )));
        }

        tx.execute(
            "UPDATE groups SET name = ?1 WHERE id = ?2",
            params![trimmed, id.0],
        )
        .map_err(|err| StorageError::Database(format!("rename_group update: {err}")))?;

        let affected: Vec<(i64, String)> = {
            let mut stmt = tx
                .prepare(
                    "SELECT id, COALESCE(sync_uuid, '')
                     FROM clip_items
                     WHERE group_id = ?1 AND lifecycle_state = 'active'",
                )
                .map_err(|err| {
                    StorageError::Database(format!("rename_group members prepare: {err}"))
                })?;
            let rows = stmt
                .query_map(params![id.0], |r| Ok((r.get(0)?, r.get(1)?)))
                .map_err(|err| {
                    StorageError::Database(format!("rename_group members query: {err}"))
                })?;
            let mut list = Vec::new();
            for row in rows {
                list.push(row.map_err(|err| StorageError::Database(err.to_string()))?);
            }
            list
        };

        if !affected.is_empty() {
            let mut upd = tx
                .prepare("UPDATE clip_items SET sync_uuid = ?1, hlc_clock = ?2 WHERE id = ?3")
                .map_err(|err| {
                    StorageError::Database(format!("rename_group sync stamp prepare: {err}"))
                })?;
            for (item_id, cur_uuid) in affected {
                let sync_uuid = ensure_uuid(cur_uuid, now_ms);
                let hlc = self.next_hlc_sortable(now_ms);
                upd.execute(params![sync_uuid, hlc, item_id])
                    .map_err(|err| {
                        StorageError::Database(format!("rename_group sync stamp update: {err}"))
                    })?;
                append_sync_oplog_tx(
                    &tx,
                    &sync_uuid,
                    SyncOpKind::Metadata,
                    &hlc,
                    &payload,
                    now_ms,
                )?;
            }
        }

        let group_hlc = self.next_hlc_sortable(now_ms);
        append_group_sync_op_tx(
            &tx,
            &group_hlc,
            &SyncGroupOp::Rename {
                from_name: current_name,
                to_name: trimmed.to_owned(),
            },
            now_ms,
        )?;

        tx.commit()
            .map_err(|err| StorageError::Database(format!("rename_group commit: {err}")))?;
        Ok(trimmed.to_owned())
    }

    /// Assigns (or clears when `None`) the custom group for an active history item and appends
    /// a `Metadata` synchronization oplog entry in the same transaction.
    pub fn assign_group(
        &self,
        item_id: ClipItemId,
        group_id: Option<GroupId>,
    ) -> Result<(), StorageError> {
        if self.assign_group_batch(&[item_id], group_id)? == 0 {
            return Err(StorageError::NotFound(item_id.to_string()));
        }
        Ok(())
    }

    /// Assigns `group_id` to multiple active clip items inside a single `IMMEDIATE` transaction,
    /// deduplicating input IDs and recording `Metadata` synchronization oplog entries atomically.
    pub fn assign_group_batch(
        &self,
        ids: &[ClipItemId],
        group_id: Option<GroupId>,
    ) -> Result<usize, StorageError> {
        if ids.is_empty() {
            return Ok(0);
        }
        let now_ms = current_unix_ms();
        let raw_gid = group_id.map(|g| g.0);
        let payload = json!({ "field": "group_id", "value": raw_gid }).to_string();
        let mut seen = BTreeSet::new();
        let mut updated = 0usize;

        let mut conn = self.lock_conn()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|err| StorageError::Database(format!("assign_group_batch tx: {err}")))?;
        {
            let mut lookup_stmt = tx
                .prepare_cached(
                    "SELECT COALESCE(sync_uuid, '')
                     FROM clip_items
                     WHERE id = ?1 AND lifecycle_state = 'active'",
                )
                .map_err(|err| {
                    StorageError::Database(format!("assign_group_batch prepare lookup: {err}"))
                })?;
            let mut update_stmt = tx
                .prepare_cached(
                    "UPDATE clip_items SET group_id = ?1, sync_uuid = ?2, hlc_clock = ?3 WHERE id = ?4",
                )
                .map_err(|err| {
                    StorageError::Database(format!("assign_group_batch prepare update: {err}"))
                })?;

            for &item_id in ids {
                if !seen.insert(item_id.0) {
                    continue;
                }
                let cur_uuid: Option<String> = lookup_stmt
                    .query_row(params![item_id.0], |r| r.get(0))
                    .optional()
                    .map_err(|err| {
                        StorageError::Database(format!("assign_group_batch lookup: {err}"))
                    })?;
                let Some(cur_uuid) = cur_uuid else {
                    continue;
                };
                let sync_uuid = ensure_uuid(cur_uuid, now_ms);
                let hlc = self.next_hlc_sortable(now_ms);
                update_stmt
                    .execute(params![raw_gid, sync_uuid, hlc, item_id.0])
                    .map_err(|err| {
                        StorageError::Database(format!("assign_group_batch update: {err}"))
                    })?;
                append_sync_oplog_tx(
                    &tx,
                    &sync_uuid,
                    SyncOpKind::Metadata,
                    &hlc,
                    &payload,
                    now_ms,
                )?;
                updated += 1;
            }
        }
        tx.commit()
            .map_err(|err| StorageError::Database(format!("assign_group_batch commit: {err}")))?;
        Ok(updated)
    }

    /// Tombstones a batch of clip items inside a single atomic `IMMEDIATE` transaction, compacting
    /// remaining top-pin slots once at the end when needed and performing indexed batch blob GC
    /// outside the database lock.
    pub fn delete_items_batch(&self, ids: &[ClipItemId]) -> Result<usize, StorageError> {
        if ids.is_empty() {
            return Ok(0);
        }
        let now_ms = current_unix_ms();
        let (orphaned, deleted) = {
            let mut conn = self.lock_conn()?;
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(|err| StorageError::Database(format!("delete_items_batch tx: {err}")))?;
            let mut seen = BTreeSet::new();
            let mut blobs = BTreeSet::new();
            let mut any_top_pinned = false;
            let mut count = 0usize;

            for &item_id in ids {
                if !seen.insert(item_id.0) {
                    continue;
                }
                let existing: Option<(String, Option<i64>, String)> = {
                    let mut stmt = tx
                        .prepare_cached(
                            "SELECT COALESCE(sync_uuid, ''), pin_order, lifecycle_state
                             FROM clip_items
                             WHERE id = ?1",
                        )
                        .map_err(|err| {
                            StorageError::Database(format!("delete_items_batch prepare: {err}"))
                        })?;
                    stmt.query_row(params![item_id.0], |r| {
                        Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                    })
                    .optional()
                    .map_err(|err| {
                        StorageError::Database(format!("delete_items_batch lookup: {err}"))
                    })?
                };
                let Some((cur_uuid, pin_order, lifecycle_raw)) = existing else {
                    continue;
                };
                if ClipLifecycleState::parse(&lifecycle_raw) == ClipLifecycleState::Tombstone {
                    continue;
                }
                let sync_uuid = ensure_uuid(cur_uuid, now_ms);
                let hlc = self.next_hlc_sortable(now_ms);
                for hash in tombstone_item_tx(&tx, item_id.0, &sync_uuid, &hlc, now_ms)? {
                    blobs.insert(hash);
                }
                any_top_pinned |= pin_order.is_some();
                count += 1;
            }

            if any_top_pinned {
                compact_pin_orders(&tx)?;
            }

            tx.commit().map_err(|err| {
                StorageError::Database(format!("delete_items_batch commit: {err}"))
            })?;
            (blobs, count)
        };

        self.gc_blobs_if_unreferenced(orphaned)?;
        Ok(deleted)
    }

    /// Deletes a user group inside an atomic `IMMEDIATE` transaction (items remain in history
    /// with `group_id = NULL`) and emits `Metadata` oplog entries for affected active clips so
    /// E2EE sync propagates the ungrouping.
    pub fn delete_group(&self, id: GroupId) -> Result<(), StorageError> {
        let now_ms = current_unix_ms();
        let payload = json!({ "field": "group_id", "value": serde_json::Value::Null }).to_string();
        let mut conn = self.lock_conn()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|err| StorageError::Database(format!("delete_group tx: {err}")))?;

        let affected: Vec<(i64, String)> = {
            let mut stmt = tx
                .prepare(
                    "SELECT id, COALESCE(sync_uuid, '')
                     FROM clip_items
                     WHERE group_id = ?1 AND lifecycle_state = 'active'",
                )
                .map_err(|err| {
                    StorageError::Database(format!("delete_group members prepare: {err}"))
                })?;
            let rows = stmt
                .query_map(params![id.0], |r| Ok((r.get(0)?, r.get(1)?)))
                .map_err(|err| {
                    StorageError::Database(format!("delete_group members query: {err}"))
                })?;
            let mut list = Vec::new();
            for row in rows {
                list.push(row.map_err(|err| StorageError::Database(err.to_string()))?);
            }
            list
        };

        let deleted_name: Option<String> = tx
            .query_row(
                "SELECT name FROM groups WHERE id = ?1",
                params![id.0],
                |r| r.get(0),
            )
            .optional()
            .map_err(|err| StorageError::Database(format!("delete_group lookup: {err}")))?;

        tx.execute("DELETE FROM groups WHERE id = ?1", params![id.0])
            .map_err(|err| StorageError::Database(format!("delete_group failed: {err}")))?;

        if !affected.is_empty() {
            let mut upd = tx
                .prepare("UPDATE clip_items SET sync_uuid = ?1, hlc_clock = ?2 WHERE id = ?3")
                .map_err(|err| {
                    StorageError::Database(format!("delete_group sync stamp prepare: {err}"))
                })?;
            for (item_id, cur_uuid) in affected {
                let sync_uuid = ensure_uuid(cur_uuid, now_ms);
                let hlc = self.next_hlc_sortable(now_ms);
                upd.execute(params![sync_uuid, hlc, item_id])
                    .map_err(|err| {
                        StorageError::Database(format!("delete_group sync stamp update: {err}"))
                    })?;
                append_sync_oplog_tx(
                    &tx,
                    &sync_uuid,
                    SyncOpKind::Metadata,
                    &hlc,
                    &payload,
                    now_ms,
                )?;
            }
        }

        if let Some(name) = deleted_name {
            let group_hlc = self.next_hlc_sortable(now_ms);
            append_group_sync_op_tx(&tx, &group_hlc, &SyncGroupOp::Delete { name }, now_ms)?;
        }

        tx.commit()
            .map_err(|err| StorageError::Database(format!("delete_group commit: {err}")))?;
        Ok(())
    }

    /// Tombstones all unprotected active history items (non-favorited, non-top-pinned, ungrouped,
    /// and untagged) atomically inside a single transaction, records `Tombstone` oplog rows,
    /// garbage-collects unreferenced `.blob` files, and reclaims freed SQLite disk space.
    pub fn clear_unpinned(&self) -> Result<usize, StorageError> {
        let now_ms = current_unix_ms();
        let (orphaned, deleted) = {
            let mut conn = self.lock_conn()?;
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(|err| StorageError::Database(format!("clear_unpinned tx: {err}")))?;
            let targets: Vec<(i64, String)> = {
                let sql = format!(
                    "SELECT id, COALESCE(sync_uuid, '')
                     FROM clip_items
                     WHERE {UNPROTECTED_ACTIVE_CLAUSE}"
                );
                let mut stmt = tx.prepare(&sql).map_err(|err| {
                    StorageError::Database(format!("clear_unpinned prepare: {err}"))
                })?;
                let rows = stmt
                    .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
                    .map_err(|err| {
                        StorageError::Database(format!("clear_unpinned query: {err}"))
                    })?;
                let mut list = Vec::new();
                for row in rows {
                    list.push(row.map_err(|err| StorageError::Database(err.to_string()))?);
                }
                list
            };

            let blobs = self.tombstone_targets_tx(&tx, &targets, now_ms)?;
            let count = targets.len();
            tx.commit()
                .map_err(|err| StorageError::Database(format!("clear_unpinned commit: {err}")))?;
            (blobs, count)
        };

        self.gc_blobs_if_unreferenced(orphaned)?;
        if deleted > 0 {
            let _ = self.reclaim_disk_space();
        }
        Ok(deleted)
    }

    /// Tombstones expired OTP/verification code entries older than `cutoff_updated_ms`
    /// while preserving favorited, top-pinned, grouped, and tagged entries.
    pub fn purge_expired_otp(&self, cutoff_updated_ms: i64) -> Result<usize, StorageError> {
        let now_ms = current_unix_ms().max(cutoff_updated_ms);
        let candidates: Vec<(i64, String)> = {
            let conn = self.lock_conn()?;
            let sql = format!(
                "SELECT id, COALESCE(sync_uuid, ''), meta_json
                 FROM clip_items
                 WHERE {UNPROTECTED_ACTIVE_CLAUSE}
                   AND updated_at <= ?1
                   AND meta_json LIKE '%\"is_otp\":true%'"
            );
            let mut stmt = conn
                .prepare(&sql)
                .map_err(|err| StorageError::Database(format!("purge_otp prepare: {err}")))?;
            let rows = stmt
                .query_map(params![cutoff_updated_ms], |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                    ))
                })
                .map_err(|err| StorageError::Database(format!("purge_otp query: {err}")))?;
            let mut list = Vec::new();
            for row in rows {
                let (id, uuid, meta) =
                    row.map_err(|err| StorageError::Database(err.to_string()))?;
                let is_otp = serde_json::from_str::<serde_json::Value>(&meta)
                    .ok()
                    .and_then(|v| v["is_otp"].as_bool())
                    .unwrap_or(false);
                if is_otp {
                    list.push((id, uuid));
                }
            }
            list
        };

        if candidates.is_empty() {
            return Ok(0);
        }

        let deleted = candidates.len();
        let orphaned = {
            let mut conn = self.lock_conn()?;
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(|err| StorageError::Database(format!("purge_otp tx: {err}")))?;
            let blobs = self.tombstone_targets_tx(&tx, &candidates, now_ms)?;
            tx.commit()
                .map_err(|err| StorageError::Database(format!("purge_otp commit: {err}")))?;
            blobs
        };

        self.gc_blobs_if_unreferenced(orphaned)?;
        let _ = self.reclaim_disk_space();
        Ok(deleted)
    }

    fn tombstone_targets_tx(
        &self,
        tx: &Transaction<'_>,
        targets: &[(i64, String)],
        now_ms: i64,
    ) -> Result<BTreeSet<String>, StorageError> {
        let mut blobs = BTreeSet::new();
        for (id, cur_uuid) in targets {
            let sync_uuid = ensure_uuid(cur_uuid.clone(), now_ms);
            let hlc = self.next_hlc_sortable(now_ms);
            for h in tombstone_item_tx(tx, *id, &sync_uuid, &hlc, now_ms)? {
                blobs.insert(h);
            }
        }
        Ok(blobs)
    }

    pub(crate) fn gc_blob_if_unreferenced(&self, hash: &str) -> Result<(), StorageError> {
        self.gc_blobs_if_unreferenced([hash])
    }

    /// Scans `blobs_dir` for crash-orphaned `.blob` files whose modification timestamp is older
    /// than `min_age` (default 10 minutes in background maintenance) and that are not referenced by
    /// any active or pending-eviction row in `clip_items` or `item_formats`.
    pub fn sweep_orphan_blobs(
        &self,
        blobs_dir: &Path,
        min_age: Duration,
    ) -> Result<usize, StorageError> {
        if !blobs_dir.is_dir() {
            return Ok(0);
        }
        let now = SystemTime::now();
        let mut stale_disk_blobs = Vec::new();
        let Ok(shards) = fs::read_dir(blobs_dir) else {
            return Ok(0);
        };
        for shard in shards.flatten() {
            let shard_path = shard.path();
            if !shard_path.is_dir() {
                continue;
            }
            let Ok(entries) = fs::read_dir(&shard_path) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().and_then(|e| e.to_str()) != Some("blob") {
                    continue;
                }
                let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                    continue;
                };
                if stem.len() != 64 || !stem.bytes().all(|b| b.is_ascii_hexdigit()) {
                    continue;
                }
                let Ok(meta) = entry.metadata() else {
                    continue;
                };
                if !meta.is_file() {
                    continue;
                }
                let age = meta
                    .modified()
                    .ok()
                    .and_then(|mtime| now.duration_since(mtime).ok())
                    .unwrap_or(Duration::ZERO);
                if age < min_age {
                    continue;
                }
                stale_disk_blobs.push((stem.to_ascii_lowercase(), path));
            }
        }
        if stale_disk_blobs.is_empty() {
            return Ok(0);
        }

        let live_refs: HashSet<String> = {
            let conn = self.lock_conn()?;
            let mut refs = HashSet::new();
            for sql in [
                "SELECT blob_ref FROM clip_items WHERE blob_ref IS NOT NULL",
                "SELECT thumb_ref FROM clip_items WHERE thumb_ref IS NOT NULL",
                "SELECT blob_hash FROM item_formats WHERE blob_hash IS NOT NULL",
            ] {
                let mut stmt = conn.prepare(sql).map_err(|err| {
                    StorageError::Database(format!("sweep_orphan_blobs prepare: {err}"))
                })?;
                let rows = stmt
                    .query_map([], |r| r.get::<_, String>(0))
                    .map_err(|err| {
                        StorageError::Database(format!("sweep_orphan_blobs query: {err}"))
                    })?;
                for row in rows {
                    let hash = row.map_err(|err| StorageError::Database(err.to_string()))?;
                    refs.insert(hash.to_ascii_lowercase());
                }
            }
            refs
        };

        let mut removed = 0usize;
        for (hash, path) in stale_disk_blobs {
            if !live_refs.contains(&hash) && fs::remove_file(&path).is_ok() {
                removed += 1;
            }
        }
        Ok(removed)
    }

    /// Checks candidate CAS blob hashes against partial covering indexes inside a single connection
    /// lock, releases the SQLite mutex immediately, and removes unreferenced `.blob` files on disk.
    pub(crate) fn gc_blobs_if_unreferenced<I, S>(&self, hashes: I) -> Result<(), StorageError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let candidates: Vec<String> = hashes
            .into_iter()
            .map(|h| h.as_ref().to_owned())
            .filter(|h| !h.is_empty())
            .collect();
        if candidates.is_empty() {
            return Ok(());
        }

        let unreferenced = {
            let conn = self.lock_conn()?;
            let mut stmt = conn
                .prepare_cached(GC_BLOB_REFERENCED_EXISTS_SQL)
                .map_err(|err| StorageError::Database(format!("gc ref prepare failed: {err}")))?;
            let mut dead = Vec::with_capacity(candidates.len());
            for hash in candidates {
                let referenced: bool = stmt
                    .query_row(params![hash.as_str()], |r| r.get(0))
                    .map_err(|err| StorageError::Database(format!("gc ref check failed: {err}")))?;
                if !referenced {
                    dead.push(hash);
                }
            }
            dead
        };

        for hash in unreferenced {
            self.blobs().remove_if_exists(&hash)?;
        }
        Ok(())
    }
}

fn ensure_uuid(cur: String, now_ms: i64) -> String {
    if cur.is_empty() {
        UuidV7::generate(now_ms).to_string()
    } else {
        cur
    }
}

enum PinEdit {
    Append,
    Remove,
    Relative(PinMoveDirection),
    At(usize),
}

/// The caller writes the returned slot in the same transaction. Only intervening rows
/// change rank, so replacing the old slot with the new one preserves the permutation 1..=N.
pub(crate) fn shift_pin_neighbors(
    tx: &Transaction<'_>,
    old: Option<i64>,
    requested: Option<i64>,
) -> Result<Option<i64>, StorageError> {
    if old == requested {
        return Ok(old);
    }
    let next = if let Some(slot) = requested {
        let last: i64 = tx
            .query_row(
                "SELECT COALESCE(MAX(pin_order), 0) FROM clip_items
                 WHERE lifecycle_state = 'active' AND pin_order IS NOT NULL",
                [],
                |r| r.get(0),
            )
            .map_err(|err| StorageError::Database(format!("last pin slot: {err}")))?;
        let upper = last.saturating_add(i64::from(old.is_none())).max(1);
        let target = slot.clamp(1, upper);
        if target > last {
            return Ok(Some(target));
        }
        Some(target)
    } else {
        None
    };
    let (lo, hi, delta) = match (old, next) {
        (None, Some(to)) => (to, i64::MAX, 1),
        (Some(from), None) => (from.saturating_add(1), i64::MAX, -1),
        (Some(from), Some(to)) if from < to => (from + 1, to, -1),
        (Some(from), Some(to)) if from > to => (to, from - 1, 1),
        _ => return Ok(next),
    };
    tx.execute(
        "UPDATE clip_items SET pin_order = pin_order + ?3
         WHERE lifecycle_state = 'active' AND pin_order BETWEEN ?1 AND ?2",
        params![lo, hi, delta],
    )
    .map_err(|err| StorageError::Database(format!("shift pin slots: {err}")))?;
    Ok(next)
}

/// Repair legacy gaps and ties or close multiple deleted slots in one ordered pass.
pub(crate) fn compact_pin_orders(conn: &Connection) -> Result<(), StorageError> {
    conn.execute(
        "WITH ranks AS (
             SELECT id, ROW_NUMBER() OVER (ORDER BY pin_order, id) AS slot
             FROM clip_items
             WHERE lifecycle_state = 'active' AND pin_order IS NOT NULL
         )
         UPDATE clip_items SET pin_order = ranks.slot FROM ranks
         WHERE clip_items.id = ranks.id AND clip_items.pin_order != ranks.slot",
        [],
    )
    .map_err(|err| StorageError::Database(format!("compact pin slots: {err}")))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    use cbx_model::{BlobStorePort, ClipKind, SmartSubtype};

    use super::*;
    use crate::crypto::BlobStore;
    use crate::history_repo::NewClipRecord;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    struct TempDirGuard {
        path: PathBuf,
    }

    impl TempDirGuard {
        fn new(label: &str) -> Result<Self, std::io::Error> {
            let path = std::env::temp_dir().join(format!(
                "cbx_hist_maint_{label}_{}_{}",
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

    fn sample_rec(
        hash: &str,
        text: &str,
        ts: i64,
        blob_ref: Option<String>,
        meta_json: &str,
    ) -> NewClipRecord {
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
            meta_json: meta_json.to_owned(),
            source_app_name: Some("Editor".to_owned()),
            source_app_id: None,
            byte_size: text.len() as u64,
            timestamp_ms: ts,
            formats: Vec::new(),
        }
    }

    #[test]
    fn clear_unpinned_update_text_record_and_otp_purge_preserve_protected_items() -> TestResult {
        let dir = TempDirGuard::new("tx_atomicity")?;
        let blobs: Arc<dyn BlobStorePort> = Arc::new(BlobStore::new(dir.path().join("blobs"))?);
        let store = HistoryStore::open(&dir.path().join("history.db"), blobs)?;

        let b_unpinned = store.blobs().put_bytes(b"unpinned blob payload")?;
        let b_pinned = store.blobs().put_bytes(b"pinned blob payload")?;
        let _unpinned_id = store.upsert_item(&sample_rec(
            "h_unp",
            "unpinned",
            1_000,
            Some(b_unpinned.clone()),
            "{}",
        ))?;
        let pinned_id = store.upsert_item(&sample_rec(
            "h_pin",
            "pinned",
            2_000,
            Some(b_pinned.clone()),
            "{}",
        ))?;
        store.pin_item(pinned_id)?;

        assert_eq!(store.clear_unpinned()?, 1);
        assert!(store.blobs().get_bytes(&b_unpinned).is_err());
        assert_eq!(store.blobs().get_bytes(&b_pinned)?, b"pinned blob payload");

        // update_text_record duplicate merge commits UPDATE + tombstone in a single transaction,
        // compacts remaining pin_order, and GCs the replaced blob.
        let b_merge = store.blobs().put_bytes(b"merge source blob")?;
        let id_target =
            store.upsert_item(&sample_rec("h_dup_target", "target", 3_000, None, "{}"))?;
        let id_source = store.upsert_item(&sample_rec(
            "h_dup_src",
            "source",
            4_000,
            Some(b_merge.clone()),
            "{}",
        ))?;
        store.pin_item(id_source)?;
        let id_pin_tail = store.upsert_item(&sample_rec("h_tail", "tail", 5_000, None, "{}"))?;
        store.pin_item(id_pin_tail)?;

        let merged_id = store.update_text_record(
            id_source,
            &sample_rec("h_dup_target", "target", 9_000, None, "{}"),
        )?;
        assert_eq!(merged_id, id_target);
        assert!(store.get_item(id_source).is_err());
        assert!(store.blobs().get_bytes(&b_merge).is_err());
        let target_item = store.get_item(id_target)?;
        assert_eq!(target_item.summary.use_count, 2);
        assert_eq!(target_item.summary.updated_at_ms, 9_000);
        assert_eq!(store.list_pinned_ids()?, vec![pinned_id, id_pin_tail]);
        assert_eq!(store.get_item(id_pin_tail)?.summary.pin_order, Some(2));

        // Grouped OTP item survives purge_expired_otp while ungrouped expired OTP is removed.
        let grp = store.create_group("Ops", 10_000)?;
        let otp_grouped = store.upsert_item(&sample_rec(
            "h_otp_grp",
            "123456",
            1_000,
            None,
            "{\"is_otp\":true}",
        ))?;
        store.assign_group(otp_grouped, Some(grp))?;
        let _otp_ephemeral = store.upsert_item(&sample_rec(
            "h_otp_tmp",
            "654321",
            1_000,
            None,
            "{\"is_otp\":true}",
        ))?;
        assert_eq!(store.purge_expired_otp(2_000)?, 1);
        assert!(store.get_item(otp_grouped).is_ok());

        Ok(())
    }

    #[test]
    fn counterexample_batch_delete_624_images_uses_covering_indexes_without_table_scan()
    -> TestResult {
        let dir = TempDirGuard::new("batch_624_images")?;
        let blobs: Arc<dyn BlobStorePort> = Arc::new(BlobStore::new(dir.path().join("blobs"))?);
        let store = HistoryStore::open(&dir.path().join("history.db"), blobs)?;

        // Verify via EXPLAIN QUERY PLAN that blob reference GC hits all three covering partial
        // indexes and performs zero full-table SCAN passes over `clip_items` or `item_formats`.
        {
            let conn = store.lock_conn()?;
            let explain_sql = format!("EXPLAIN QUERY PLAN {GC_BLOB_REFERENCED_EXISTS_SQL}");
            let mut stmt = conn.prepare(&explain_sql)?;
            let details: Vec<String> = stmt
                .query_map(params!["deadbeef"], |r| r.get::<_, String>(3))?
                .collect::<Result<Vec<_>, _>>()?;
            let joined = details.join("\n");
            assert!(
                !joined.contains("SCAN clip_items") && !joined.contains("SCAN item_formats"),
                "blob GC query plan must not perform any table SCAN:\n{joined}"
            );
            assert!(joined.contains("idx_items_blob_ref"), "{joined}");
            assert!(joined.contains("idx_items_thumb_ref"), "{joined}");
            assert!(joined.contains("idx_item_formats_blob"), "{joined}");
        }

        let shared_blob = store.blobs().put_bytes(b"shared-protected-png")?;
        let protected_pin_blob = store.blobs().put_bytes(b"pinned-only-png")?;

        let fav_id = store.upsert_item(&NewClipRecord {
            kind: ClipKind::Image,
            thumb_ref: Some(shared_blob.clone()),
            ..sample_rec(
                "img_fav",
                "Screenshot 100x100",
                1_000,
                Some(shared_blob.clone()),
                "{}",
            )
        })?;
        store.toggle_pin(fav_id)?;

        let top_pin_id = store.upsert_item(&NewClipRecord {
            kind: ClipKind::Image,
            ..sample_rec(
                "img_top_pin",
                "Screenshot 200x200",
                2_000,
                Some(protected_pin_blob.clone()),
                "{}",
            )
        })?;
        store.pin_item(top_pin_id)?;

        let mut target_ids = Vec::with_capacity(624);
        let mut unique_blobs = Vec::with_capacity(624);
        for idx in 0..624usize {
            let b_hash = store
                .blobs()
                .put_bytes(format!("ephemeral-image-payload-{idx}").as_bytes())?;
            let t_hash = if idx == 0 {
                // First deleted image shares `shared_blob` with `fav_id`; GC must retain it.
                shared_blob.clone()
            } else {
                store
                    .blobs()
                    .put_bytes(format!("ephemeral-thumb-payload-{idx}").as_bytes())?
            };
            let id = store.upsert_item(&NewClipRecord {
                kind: ClipKind::Image,
                thumb_ref: Some(t_hash),
                ..sample_rec(
                    &format!("img_unprotected_{idx}"),
                    &format!("Screenshot {idx}"),
                    3_000 + idx as i64,
                    Some(b_hash.clone()),
                    "{}",
                )
            })?;
            target_ids.push(id);
            unique_blobs.push(b_hash);
        }

        let deleted = store.delete_items_batch(&target_ids)?;
        assert_eq!(deleted, 624);
        assert_eq!(store.total_count()?, 2);
        assert!(store.get_item(fav_id).is_ok());
        assert!(store.get_item(top_pin_id).is_ok());
        assert!(store.blobs().get_bytes(&shared_blob).is_ok());
        assert!(store.blobs().get_bytes(&protected_pin_blob).is_ok());
        for dead_hash in &unique_blobs {
            assert!(store.blobs().get_bytes(dead_hash).is_err());
        }

        Ok(())
    }

    #[test]
    fn property_batch_delete_and_group_assign_match_sequential_invariants() -> TestResult {
        let dir = TempDirGuard::new("prop_batch_invariants")?;
        let blobs: Arc<dyn BlobStorePort> = Arc::new(BlobStore::new(dir.path().join("blobs"))?);
        let store = HistoryStore::open(&dir.path().join("history.db"), blobs)?;
        let grp = store.create_group("BatchGroup", 500)?;

        let mut state = 0x9E37_79B9_7F4A_7C15u64;
        let mut next_u64 = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };

        let blob_pool: Vec<String> = (0..12)
            .map(|i| store.blobs().put_bytes(format!("pool-blob-{i}").as_bytes()))
            .collect::<Result<Vec<_>, _>>()?;

        let mut live_items: Vec<(ClipItemId, usize)> = Vec::new();
        for i in 0..48usize {
            let b_idx = (next_u64() as usize) % blob_pool.len();
            let id = store.upsert_item(&sample_rec(
                &format!("prop_h_{i}"),
                &format!("prop_text_{i}"),
                10_000 + i as i64,
                Some(blob_pool[b_idx].clone()),
                "{}",
            ))?;
            if next_u64() % 3 == 0 {
                store.pin_item(id)?;
            }
            if next_u64() % 4 == 0 {
                store.toggle_pin(id)?;
            }
            live_items.push((id, b_idx));
        }

        // Batch group assignment with duplicate and non-existent IDs updates only active unique rows.
        let mut assign_batch = vec![live_items[0].0, live_items[0].0, ClipItemId(999_999)];
        for &(id, _) in live_items.iter().step_by(5) {
            assign_batch.push(id);
        }
        let expected_unique_assign: BTreeSet<ClipItemId> = assign_batch
            .iter()
            .copied()
            .filter(|id| live_items.iter().any(|(lid, _)| lid == id))
            .collect();
        assert_eq!(
            store.assign_group_batch(&assign_batch, Some(grp))?,
            expected_unique_assign.len()
        );
        for &gid_item in &expected_unique_assign {
            assert_eq!(store.get_item(gid_item)?.summary.group_id, Some(grp));
        }

        // Random batch deletions maintain contiguous 1..=K `pin_order` and exact blob reference GC.
        for round in 0..4usize {
            let mut to_delete = Vec::new();
            for &(id, _) in &live_items {
                if (next_u64() as usize + round).is_multiple_of(3) {
                    to_delete.push(id);
                    if next_u64().is_multiple_of(2) {
                        to_delete.push(id);
                    }
                }
            }
            to_delete.push(ClipItemId(888_000 + round as i64));

            let del_set: BTreeSet<ClipItemId> = to_delete
                .iter()
                .copied()
                .filter(|id| live_items.iter().any(|(lid, _)| lid == id))
                .collect();
            let deleted = store.delete_items_batch(&to_delete)?;
            assert_eq!(deleted, del_set.len());
            live_items.retain(|(id, _)| !del_set.contains(id));

            // Invariant 1: surviving top-pinned items retain contiguous 1..=K `pin_order`.
            let pinned_ids = store.list_pinned_ids()?;
            for (idx, pid) in pinned_ids.iter().enumerate() {
                assert_eq!(
                    store.get_item(*pid)?.summary.pin_order,
                    Some((idx + 1) as i64)
                );
            }

            // Invariant 2: blob exists on disk iff at least one surviving live item still references it.
            for (b_idx, hash) in blob_pool.iter().enumerate() {
                let still_used = live_items.iter().any(|(_, used_idx)| *used_idx == b_idx);
                assert_eq!(store.blobs().get_bytes(hash).is_ok(), still_used);
            }
        }

        Ok(())
    }

    #[test]
    fn counterexample_noop_pin_move_writes_zero_sync_oplog_entries() -> TestResult {
        let dir = TempDirGuard::new("noop_pin_move_oplog")?;
        let blobs: Arc<dyn BlobStorePort> = Arc::new(BlobStore::new(dir.path().join("blobs"))?);
        let store = HistoryStore::open(&dir.path().join("history.db"), blobs)?;

        let id1 = store.upsert_item(&sample_rec("noop_h1", "first", 1_000, None, "{}"))?;
        let id2 = store.upsert_item(&sample_rec("noop_h2", "second", 2_000, None, "{}"))?;
        assert_eq!(store.pin_item(id1)?, 1);
        assert_eq!(store.pin_item(id2)?, 2);

        let oplog_count = || -> Result<i64, StorageError> {
            let conn = store.lock_conn()?;
            conn.query_row("SELECT COUNT(*) FROM sync_oplog", [], |r| r.get(0))
                .map_err(|err| StorageError::Database(err.to_string()))
        };
        let hlc_of = |id: ClipItemId| -> Result<String, StorageError> {
            let conn = store.lock_conn()?;
            conn.query_row(
                "SELECT hlc_clock FROM clip_items WHERE id = ?1",
                params![id.0],
                |r| r.get(0),
            )
            .map_err(|err| StorageError::Database(err.to_string()))
        };

        let baseline_ops = oplog_count()?;
        let baseline_hlc_1 = hlc_of(id1)?;
        let baseline_hlc_2 = hlc_of(id2)?;

        assert_eq!(store.move_pinned_item(id1, PinMoveDirection::Up)?, Some(1));
        assert_eq!(store.move_pinned_item(id1, PinMoveDirection::Top)?, Some(1));
        assert_eq!(store.move_pinned_to(id1, 0)?, Some(1));
        assert_eq!(
            store.move_pinned_item(id2, PinMoveDirection::Down)?,
            Some(2)
        );
        assert_eq!(store.move_pinned_to(id2, 99)?, Some(2));
        assert_eq!(store.pin_item(id1)?, 1);

        assert_eq!(store.list_pinned_ids()?, vec![id1, id2]);
        assert_eq!(oplog_count()?, baseline_ops);
        assert_eq!(hlc_of(id1)?, baseline_hlc_1);
        assert_eq!(hlc_of(id2)?, baseline_hlc_2);

        // An actual slot swap still emits exactly one metadata sync_oplog record.
        assert_eq!(store.move_pinned_item(id2, PinMoveDirection::Up)?, Some(1));
        assert_eq!(store.list_pinned_ids()?, vec![id2, id1]);
        assert_eq!(oplog_count()?, baseline_ops + 1);

        Ok(())
    }

    #[test]
    fn property_pin_and_paste_promote_queries_use_partial_indexes_without_hard_hint() -> TestResult
    {
        let dir = TempDirGuard::new("partial_indexes_resilient")?;
        let blobs: Arc<dyn BlobStorePort> = Arc::new(BlobStore::new(dir.path().join("blobs"))?);
        let store = HistoryStore::open(&dir.path().join("history.db"), blobs)?;

        let mut ids = Vec::new();
        for idx in 0..32usize {
            let id = store.upsert_item(&sample_rec(
                &format!("idx_h_{idx}"),
                &format!("idx_text_{idx}"),
                10_000 + idx as i64,
                None,
                "{}",
            ))?;
            if idx < 4 {
                store.pin_item(id)?;
            }
            ids.push(id);
        }

        {
            let conn = store.lock_conn()?;
            let explain = |sql: &str| -> Result<String, Box<dyn std::error::Error>> {
                let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))?;
                let rows: Vec<String> = stmt
                    .query_map([], |r| r.get::<_, String>(3))?
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(rows.join("\n"))
            };

            let list_plan = explain(
                "SELECT id FROM clip_items
                 WHERE lifecycle_state = 'active' AND pin_order IS NOT NULL
                 ORDER BY pin_order, id",
            )?;
            assert!(
                list_plan.contains("COVERING INDEX idx_items_pin_order")
                    && !list_plan.contains("SCAN clip_items")
                    && !list_plan.contains("TEMP B-TREE"),
                "list_pinned_ids plan should use covering idx_items_pin_order without temp sort:\n{list_plan}"
            );

            let max_plan = explain(
                "SELECT COALESCE(MAX(pin_order), 0) FROM clip_items
                 WHERE lifecycle_state = 'active' AND pin_order IS NOT NULL",
            )?;
            assert!(
                max_plan.contains("COVERING INDEX idx_items_pin_order")
                    && !max_plan.contains("SCAN clip_items"),
                "MAX(pin_order) plan should use covering idx_items_pin_order:\n{max_plan}"
            );

            let shift_plan = explain(
                "UPDATE clip_items SET pin_order = pin_order + 1
                 WHERE lifecycle_state = 'active' AND pin_order BETWEEN 1 AND 3",
            )?;
            assert!(
                shift_plan.contains("idx_items_pin_order")
                    && !shift_plan.contains("SCAN clip_items"),
                "shift_pin_neighbors plan should use idx_items_pin_order:\n{shift_plan}"
            );

            let promote_plan = explain(&format!(
                "SELECT updated_at FROM clip_items
                 WHERE lifecycle_state = 'active' AND pin_order IS NULL AND id != {}
                 ORDER BY updated_at DESC LIMIT 1",
                ids[4].0
            ))?;
            assert!(
                promote_plan.contains("idx_items_unpinned_updated")
                    && !promote_plan.contains("SCAN clip_items")
                    && !promote_plan.contains("TEMP B-TREE"),
                "record_paste_usage promote plan should use idx_items_unpinned_updated without temp sort:\n{promote_plan}"
            );

            // Dropping the partial indexes must degrade gracefully instead of failing with
            // SQLite's "no such index" error from hard INDEXED BY hints.
            conn.execute_batch(
                "DROP INDEX idx_items_pin_order; DROP INDEX idx_items_unpinned_updated;",
            )?;
        }

        assert_eq!(
            store.move_pinned_item(ids[2], PinMoveDirection::Top)?,
            Some(1)
        );
        assert_eq!(
            store.list_pinned_ids()?,
            vec![ids[2], ids[0], ids[1], ids[3]]
        );
        assert!(store.unpin_item(ids[0])?);
        assert_eq!(store.list_pinned_ids()?, vec![ids[2], ids[1], ids[3]]);

        let oldest_unpinned = ids[4];
        let promoted = store.record_paste_usage(oldest_unpinned, Some("Editor"), 50_000, true)?;
        assert!(promoted);
        let item = store.get_item(oldest_unpinned)?;
        assert_eq!(item.summary.updated_at_ms, 50_000);

        // Simulate a legacy database carrying old partial index definitions without leading
        // `lifecycle_state`; reopening HistoryStore must upgrade both indexes idempotently.
        {
            let conn = store.lock_conn()?;
            conn.execute_batch(
                "CREATE INDEX idx_items_pin_order ON clip_items(pin_order ASC) WHERE pin_order IS NOT NULL;
                 CREATE INDEX idx_items_unpinned_updated ON clip_items(updated_at DESC) WHERE lifecycle_state = 'active' AND pin_order IS NULL;",
            )?;
        }
        drop(store);

        let reopened_blobs: Arc<dyn BlobStorePort> =
            Arc::new(BlobStore::new(dir.path().join("blobs"))?);
        let reopened = HistoryStore::open(&dir.path().join("history.db"), reopened_blobs)?;
        let conn = reopened.lock_conn()?;
        let mut stmt = conn.prepare(
            "EXPLAIN QUERY PLAN
             SELECT id FROM clip_items
             WHERE lifecycle_state = 'active' AND pin_order IS NOT NULL
             ORDER BY pin_order, id",
        )?;
        let upgraded_plan: String = stmt
            .query_map([], |r| r.get::<_, String>(3))?
            .collect::<Result<Vec<_>, _>>()?
            .join("\n");
        assert!(
            upgraded_plan.contains("COVERING INDEX idx_items_pin_order")
                && !upgraded_plan.contains("TEMP B-TREE"),
            "reopening legacy DB must upgrade idx_items_pin_order:\n{upgraded_plan}"
        );

        Ok(())
    }
}
