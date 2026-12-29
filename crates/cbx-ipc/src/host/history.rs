//! Orthogonal history, command, vault-data, maintenance, and engine-lifecycle ports.
//!
//! Each narrow trait is `Send + Sync` so views and background jobs receive only the minimal
//! privilege required by their role:
//! - [`HistoryQueryPort`]: read-only snapshots, queries, cold loads, and revocation checks.
//! - [`HistoryCommandPort`]: clip, group, tag, pin, undo, and paste-payload mutations.
//! - [`VaultDataPort`]: decrypted vault reads and credential CRUD without plain-history deletion.
//! - [`HistoryMaintenancePort`]: archives, Ditto import, retention, disk reclaim, passphrase
//!   rotation, and non-secret storage/vault summary counters without vault secret access.
//! - [`EngineLifecyclePort`]: UI visibility hints, write barrier, and shutdown without history
//!   reads or writes.
//!
//! [`HistoryService`] composes all five ports for the single-writer host composition root only.
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use cbx_domain::{
    BatchDeleteCommand, BatchDeleteOutcome, BatchRestoreOutcome, CapturedClipboardEvent,
    CbxExportStats, CbxImportStats, ClipItem, ClipItemId, ClipboardPayload, ClipboardXError,
    CreateTextCommand, CreateVaultEntryCommand, DatasetEpoch, DeleteItemCommand, DeleteItemSummary,
    DeleteVaultEntryCommand, DeletedClipSnapshot, DiskReclaimOutcome, DittoImportRun, FilterTab,
    FirstScreenProjection, GroupId, HistoryProjection, HistoryQueryOutcome, PendingEvictionStats,
    PinItemCommand, PinMoveDirection, PortablePreferences, PrivacyEpoch, ProjectionRevision,
    QueryGeneration, QueryOutcome, QueryRequest, RestoreDeletedBatchCommand, UndoCaptureBudget,
    UpdateItemTextCommand, UpdateVaultEntryCommand, VaultEntryDraft, VaultEntryId, VaultEpoch,
    VaultFailureKind, VaultPassphraseChangePlan, VaultRowMeta, VaultSecretDetail, ViewFilterState,
    WriteOutcome,
};

/// Non-secret storage and vault state summary exposed to settings surfaces without revealing
/// clip bodies or vault secrets.
#[derive(Debug, Clone, Default)]
pub struct HistoryMaintenanceStatus {
    pub dataset_epoch: DatasetEpoch,
    pub total_clip_count: u64,
    pub pending_eviction: PendingEvictionStats,
    pub vault_exists: bool,
    pub vault_has_passphrase: bool,
    pub vault_unlocked: bool,
    pub vault_entry_count: usize,
}

impl HistoryMaintenanceStatus {
    /// Projects non-secret counts and vault flags from a [`HistoryProjection`].
    pub fn from_snapshot(snap: &HistoryProjection, vault_entry_count: usize) -> Self {
        Self {
            dataset_epoch: snap.dataset_epoch,
            total_clip_count: snap.total_clip_count,
            pending_eviction: snap.pending_eviction,
            vault_exists: snap.vault_exists,
            vault_has_passphrase: snap.vault_has_passphrase,
            vault_unlocked: snap.vault_unlocked,
            vault_entry_count,
        }
    }
}

/// Read-only history query, cold-read, and revocation-check port.
///
/// Excludes engine shutdown, history mutations, and all vault secret or credential operations.
pub trait HistoryQueryPort: Send + Sync {
    /// Latest published render snapshot (never blocks).
    fn render_snapshot(&self) -> Arc<HistoryProjection>;
    /// Bounded first-screen safe projection (`<= 40` rows, `<= 128 KiB`, never blocks).
    fn first_screen_projection(&self) -> Arc<FirstScreenProjection> {
        Arc::new(FirstScreenProjection::default())
    }
    /// Re-checks a retained snapshot reference against live dataset/vault/privacy epochs and
    /// suppression sets without blocking.
    fn sanitize_stale_snapshot(&self, stale: &Arc<HistoryProjection>) -> Arc<HistoryProjection> {
        Arc::clone(stale)
    }
    /// Returns live `(dataset_epoch, vault_epoch, privacy_epoch)` without blocking.
    fn live_epochs(&self) -> (DatasetEpoch, VaultEpoch, PrivacyEpoch) {
        let snap = self.render_snapshot();
        (snap.dataset_epoch, snap.vault_epoch, snap.privacy_epoch)
    }
    /// Checks whether a clip item read/paste action stamped with `(dataset, privacy)` is still
    /// authorized by the live revocation gate.
    fn authorize_clip_access(
        &self,
        _id: ClipItemId,
        snap_dataset: DatasetEpoch,
        snap_privacy: PrivacyEpoch,
    ) -> bool {
        let (dataset, _, privacy) = self.live_epochs();
        snap_dataset == dataset && snap_privacy == privacy
    }
    /// Checks whether a vault entry read/autofill action stamped with `(dataset, vault)` is still
    /// authorized by the live revocation gate.
    fn authorize_vault_access(
        &self,
        _id: VaultEntryId,
        snap_dataset: DatasetEpoch,
        snap_vault: VaultEpoch,
    ) -> bool {
        let (dataset, vault, _) = self.live_epochs();
        snap_dataset == dataset && snap_vault == vault
    }
    /// Executes an explicit query request and returns a terminal [`HistoryQueryOutcome`].
    fn execute_query(&self, request: QueryRequest) -> HistoryQueryOutcome;
    /// Executes a history query tied to its view's most recently submitted generation.
    fn execute_query_while_current(
        &self,
        request: QueryRequest,
        latest: Arc<AtomicU64>,
    ) -> HistoryQueryOutcome {
        let generation = request.query_gen.0;
        let superseded = || {
            let current = latest.load(Ordering::Acquire);
            (current > generation).then_some(QueryOutcome::Stale {
                superseded_by: QueryGeneration(current),
            })
        };
        if let Some(outcome) = superseded() {
            return outcome;
        }
        let outcome = self.execute_query(request);
        if matches!(outcome, QueryOutcome::Applied(_))
            && let Some(stale) = superseded()
        {
            return stale;
        }
        outcome
    }
    /// Updates the filter that drives the published snapshot.
    fn set_filter(&self, filter: ViewFilterState) -> Result<(), ClipboardXError>;
    /// Full item with its cold fields.
    fn load_cold_clip(&self, id: ClipItemId) -> Result<ClipItem, ClipboardXError>;
    /// PNG bytes of a stored image blob.
    fn load_blob_png(&self, blob_ref: String) -> Result<Vec<u8>, ClipboardXError>;
    /// Read the current image in its stored encoding, without a PNG transcode.
    fn load_preview_source(
        &self,
        id: ClipItemId,
        content_hash: String,
    ) -> Result<Option<Vec<u8>>, ClipboardXError>;
    /// Position of `id` in the full timeline of `tab`, for jump-to-item.
    fn locate_clip_timeline_index(
        &self,
        id: ClipItemId,
        tab: FilterTab,
    ) -> Result<Option<usize>, ClipboardXError>;
    /// Ids matching `filter` that are neither pinned nor favorited.
    fn query_unprotected_ids_for_filter(
        &self,
        filter: ViewFilterState,
    ) -> Result<Vec<ClipItemId>, ClipboardXError>;
}

/// Plain-history write, grouping, tagging, undo, and paste-payload command port.
///
/// Excludes engine shutdown and all vault unlock, secret-read, or vault-entry operations.
pub trait HistoryCommandPort: Send + Sync {
    /// Payload to write to the clipboard for `id`.
    fn load_paste_payload(
        &self,
        id: ClipItemId,
        plain_text_only: bool,
    ) -> Result<ClipboardPayload, ClipboardXError>;
    /// Stores a captured clipboard event; returns the new or merged item id.
    fn ingest_event(
        &self,
        event: CapturedClipboardEvent,
    ) -> Result<Option<ClipItemId>, ClipboardXError>;
    /// Creates a text item.
    fn create_text_item(
        &self,
        text: String,
        alias: String,
        group_id: Option<GroupId>,
    ) -> Result<ClipItemId, ClipboardXError>;
    /// Undo snapshot for `id`, skipping blobs larger than `max_blob_bytes`.
    fn capture_undo_snapshot(
        &self,
        id: ClipItemId,
        max_blob_bytes: usize,
    ) -> Result<Option<DeletedClipSnapshot>, ClipboardXError>;
    /// Deletes one item under the explicit five-state [`WriteOutcome`] receipt contract.
    fn execute_delete_item(&self, cmd: DeleteItemCommand) -> WriteOutcome<DeleteItemSummary>;
    /// Creates a manual text clip under the five-state [`WriteOutcome`] receipt contract.
    fn execute_create_text(&self, cmd: CreateTextCommand) -> WriteOutcome<ClipItemId>;
    /// Updates a clip's text under the five-state [`WriteOutcome`] receipt contract.
    fn execute_update_item_text(&self, cmd: UpdateItemTextCommand) -> WriteOutcome<ClipItemId>;
    /// Pins or unpins a clip under the five-state [`WriteOutcome`] receipt contract.
    fn execute_pin_item(&self, cmd: PinItemCommand) -> WriteOutcome<Option<i64>>;
    /// Atomically deletes a batch of clips under the five-state [`WriteOutcome`] receipt contract.
    fn execute_delete_items_batch(
        &self,
        cmd: BatchDeleteCommand,
    ) -> WriteOutcome<BatchDeleteOutcome>;
    /// Restores a deleted batch under [`WriteOutcome`], rejecting stale/conflicting undo.
    fn execute_restore_deleted_batch(
        &self,
        cmd: RestoreDeletedBatchCommand,
    ) -> WriteOutcome<BatchRestoreOutcome>;
    /// Deletes items, capturing undo snapshots within `undo_budget`.
    fn delete_items_batch(
        &self,
        ids: Vec<ClipItemId>,
        undo_budget: Option<UndoCaptureBudget>,
    ) -> Result<BatchDeleteOutcome, ClipboardXError>;
    /// Restores items deleted by [`HistoryCommandPort::delete_items_batch`].
    fn restore_deleted_items_batch(
        &self,
        snapshots: Vec<DeletedClipSnapshot>,
    ) -> Result<BatchRestoreOutcome, ClipboardXError>;
    /// Pins `id`; returns its pin rank.
    fn pin_item(&self, id: ClipItemId) -> Result<i64, ClipboardXError>;
    /// Unpins `id`; returns whether it was pinned.
    fn unpin_item(&self, id: ClipItemId) -> Result<bool, ClipboardXError>;
    /// Reorders a pinned item; returns its new rank when it moved.
    fn move_pinned_item(
        &self,
        id: ClipItemId,
        direction: PinMoveDirection,
    ) -> Result<Option<i64>, ClipboardXError>;
    /// Moves a pinned item to `target_index`; returns its new rank when it moved.
    fn move_pinned_to(
        &self,
        id: ClipItemId,
        target_index: usize,
    ) -> Result<Option<i64>, ClipboardXError>;
    /// Toggles the favorite flag; returns the new state.
    fn toggle_favorite(&self, id: ClipItemId) -> Result<bool, ClipboardXError>;
    /// Sets the display alias.
    fn update_alias(&self, id: ClipItemId, alias: String) -> Result<(), ClipboardXError>;
    /// Sets or clears derived text (OCR result or user edit).
    fn set_derived_text(
        &self,
        id: ClipItemId,
        derived_text: Option<String>,
    ) -> Result<(), ClipboardXError>;
    /// Adds one tag; returns the item's tags.
    fn add_item_tag(&self, id: ClipItemId, tag: String) -> Result<Vec<String>, ClipboardXError>;
    /// Adds tags; returns the item's tags.
    fn add_item_tags(
        &self,
        id: ClipItemId,
        tags: Vec<String>,
    ) -> Result<Vec<String>, ClipboardXError>;
    /// Removes one tag; returns the item's tags.
    fn remove_item_tag(&self, id: ClipItemId, tag: String) -> Result<Vec<String>, ClipboardXError>;
    /// Creates a group.
    fn create_group(&self, name: String) -> Result<GroupId, ClipboardXError>;
    /// Renames a group; returns the stored name.
    fn rename_group(&self, id: GroupId, new_name: String) -> Result<String, ClipboardXError>;
    /// Deletes a group.
    fn delete_group(&self, id: GroupId) -> Result<(), ClipboardXError>;
    /// Moves one item into a group, or out of all groups.
    fn assign_group(
        &self,
        item_id: ClipItemId,
        group_id: Option<GroupId>,
    ) -> Result<(), ClipboardXError>;
    /// Moves items into a group; returns how many moved.
    fn assign_group_batch(
        &self,
        ids: Vec<ClipItemId>,
        group_id: Option<GroupId>,
    ) -> Result<usize, ClipboardXError>;
}

/// Vault-scoped credential read and mutation port.
///
/// Excludes plain clipboard history deletion and engine shutdown.
pub trait VaultDataPort: Send + Sync {
    /// Returns rows only for the exact still-authorized history publication.
    fn vault_rows_for(&self, _history: &HistoryProjection) -> Arc<[VaultRowMeta]> {
        Arc::from([])
    }

    /// Decrypted vault entry for display, editing, copy or autofill.
    fn load_vault_secret(
        &self,
        id: VaultEntryId,
        epochs: (cbx_domain::DatasetEpoch, cbx_domain::VaultEpoch),
    ) -> Result<VaultSecretDetail, ClipboardXError>;
    /// Decrypted vault entry for a passive preview that must not extend the unlock session.
    fn load_vault_secret_passive(
        &self,
        id: VaultEntryId,
        epochs: (cbx_domain::DatasetEpoch, cbx_domain::VaultEpoch),
    ) -> Result<VaultSecretDetail, ClipboardXError>;
    /// Initializes the vault with a passphrase, optionally trusting this device.
    fn init_vault_with_passphrase(
        &self,
        passphrase: &[u8],
        cache_trusted: bool,
    ) -> Result<(), ClipboardXError>;
    /// Trusts this device for keyring unlock while the vault is unlocked.
    fn enable_vault_trusted_while_unlocked(&self) -> Result<(), ClipboardXError>;
    /// Creates a vault entry under [`WriteOutcome`] with dataset & vault epoch checks.
    fn execute_create_vault_entry(
        &self,
        cmd: CreateVaultEntryCommand,
    ) -> WriteOutcome<VaultEntryId>;
    /// Updates a vault entry under [`WriteOutcome`] with dataset & vault epoch checks.
    fn execute_update_vault_entry(&self, cmd: UpdateVaultEntryCommand) -> WriteOutcome<()>;
    /// Deletes a vault entry under [`WriteOutcome`] with dataset & vault epoch checks.
    fn execute_delete_vault_entry(&self, cmd: DeleteVaultEntryCommand) -> WriteOutcome<()>;
    /// Creates a vault entry.
    fn create_vault_entry(&self, draft: VaultEntryDraft) -> Result<VaultEntryId, ClipboardXError>;
    /// Replaces a vault entry.
    fn update_vault_entry(
        &self,
        id: VaultEntryId,
        draft: VaultEntryDraft,
    ) -> Result<(), ClipboardXError>;
    /// Deletes a vault entry.
    fn delete_vault_entry(&self, id: VaultEntryId) -> Result<(), ClipboardXError>;
    /// Toggles auto-submit after autofill; returns the new state.
    fn toggle_vault_auto_submit(
        &self,
        id: VaultEntryId,
        epochs: (cbx_domain::DatasetEpoch, cbx_domain::VaultEpoch),
    ) -> Result<bool, ClipboardXError>;
    /// Forgets the OS-keyring-trusted unlock for this session.
    fn clear_vault_trusted_cache(&self) -> Result<(), ClipboardXError>;
}

/// Settings-oriented archive, Ditto migration, retention, disk-reclaim, passphrase-rotation, and
/// non-secret status port.
///
/// Excludes vault secret decryption (`load_vault_secret*`) and engine shutdown.
pub trait HistoryMaintenancePort: Send + Sync {
    /// Non-secret storage and vault state summary for settings displays.
    fn maintenance_status(&self) -> HistoryMaintenanceStatus;
    /// Rebuilds derived read projections from authoritative SQLite state without replaying writes.
    fn rebuild_projections(&self) -> Result<ProjectionRevision, ClipboardXError>;
    /// Rotates, attaches or initializes the vault passphrase according to `plan`.
    fn apply_vault_passphrase_change(
        &self,
        plan: VaultPassphraseChangePlan,
        current: &[u8],
        next: &[u8],
    ) -> Result<(), VaultFailureKind>;
    /// Writes an encrypted `.cbx` archive.
    fn export_cbx(
        &self,
        path: &Path,
        passphrase: Option<&[u8]>,
    ) -> Result<CbxExportStats, ClipboardXError>;
    /// Imports a `.cbx` archive; also returns portable preferences found in it.
    fn import_cbx(
        &self,
        path: &Path,
        passphrase: Option<&[u8]>,
    ) -> Result<(CbxImportStats, Option<PortablePreferences>), ClipboardXError>;
    /// Opens a Ditto database for an incremental import driven step by step by the caller.
    fn begin_ditto_import(&self, path: &Path) -> Result<Box<dyn DittoImportRun>, ClipboardXError>;
    /// Applies the retention policy; returns how many items it removed.
    fn prune_retention(&self) -> Result<usize, ClipboardXError>;
    /// Checkpoints the WAL and returns freed space.
    fn reclaim_disk_space(&self) -> Result<DiskReclaimOutcome, ClipboardXError>;
    /// Deletes all unpinned, unfavorited items; returns how many.
    fn clear_unprotected(&self) -> Result<usize, ClipboardXError>;
    /// Restores every item waiting in the eviction pool; returns how many.
    fn restore_all_pending_eviction(&self) -> Result<usize, ClipboardXError>;
    /// Permanently deletes the eviction pool now; returns how many.
    fn purge_pending_eviction_now(&self) -> Result<usize, ClipboardXError>;
}

/// Engine lifecycle control port for shell visibility hints, write barriers, and shutdown.
///
/// Excludes all history reads, mutations, and vault access.
pub trait EngineLifecyclePort: Send + Sync {
    /// Non-blocking, generation-coalesced visibility notification for the engine.
    fn set_ui_visible(&self, visible: bool);
    /// Waits until every previously queued mutation is applied.
    fn sync_barrier(&self) -> Result<(), ClipboardXError>;
    /// Stops the writer; used right before the process exits or relaunches.
    fn shutdown(&self);
}

/// Composite host-side history service combining all five orthogonal ports for composition roots.
pub trait HistoryService:
    HistoryQueryPort + HistoryCommandPort + VaultDataPort + HistoryMaintenancePort + EngineLifecyclePort
{
}

impl<T> HistoryService for T where
    T: HistoryQueryPort
        + HistoryCommandPort
        + VaultDataPort
        + HistoryMaintenancePort
        + EngineLifecyclePort
{
}
