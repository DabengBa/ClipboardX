//! Background single-writer engine actor ([`CoreEngineActor`]) decoupling UI threads from
//! SQLite locks via a compact closure command channel ([`EngineCommand`]).

use std::collections::HashSet;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use cbx_model::{
    AppConfig, CapturedClipboardEvent, ClipItemId, ClipboardPayload, ClipboardWriteBatch,
    ClipboardXError, ColdClipDetail, FilterTab, GroupId, OsKind, PinMoveDirection, StorageError,
    VaultEntryDraft, VaultEntryId, VaultSecretDetail,
};
use crossbeam_channel::{Receiver, Sender};
use zeroize::Zeroizing;

use crate::archive::{CbxExportStats, CbxImportStats};
use crate::ditto::DittoImportStats;
pub use crate::engine::{CoreEngine, DEFAULT_SNAPSHOT_QUERY_LIMIT, EngineWakeup, ViewFilterState};
use crate::service::DeletedClipSnapshot;
use crate::snapshot::{RenderSnapshot, SnapshotReadHandle};

pub type BatchDeleteOutcome = (usize, Vec<DeletedClipSnapshot>);
pub type BatchRestoreOutcome = (usize, Option<ClipItemId>);

type BoxedEngineTask = Box<dyn FnOnce(&mut CoreEngine) + Send + 'static>;

/// Compact serialized command envelope processed sequentially by [`CoreEngineActor`].
pub enum EngineCommand {
    Task(BoxedEngineTask),
    Shutdown,
}

/// Background single-writer engine actor handle keeping UI threads completely decoupled
/// from SQLite locks while offering lock-free [`SnapshotReadHandle`] reads and typed RPC helpers.
#[derive(Clone)]
pub struct CoreEngineActor {
    tx: Sender<EngineCommand>,
    snapshot: SnapshotReadHandle,
    worker: Arc<Mutex<Option<JoinHandle<()>>>>,
}

impl CoreEngineActor {
    /// Spawns a dedicated background worker thread owning `engine`.
    pub fn spawn(engine: CoreEngine) -> Result<Self, ClipboardXError> {
        let snapshot = engine.snapshot_handle();
        let (tx, rx) = crossbeam_channel::unbounded();
        let handle = thread::Builder::new()
            .name("cbx-core-engine".to_owned())
            .spawn(move || run_actor_loop(engine, rx))
            .map_err(|err| {
                ClipboardXError::Storage(StorageError::Database(format!(
                    "spawn CoreEngineActor thread failed: {err}"
                )))
            })?;
        Ok(Self {
            tx,
            snapshot,
            worker: Arc::new(Mutex::new(Some(handle))),
        })
    }

    /// Returns a wait-free [`SnapshotReadHandle`] for UI rendering.
    pub fn snapshot_handle(&self) -> SnapshotReadHandle {
        self.snapshot.clone()
    }

    /// Loads the latest immutable [`RenderSnapshot`] without blocking on the actor thread.
    pub fn current_snapshot(&self) -> Arc<RenderSnapshot> {
        self.snapshot.load_full()
    }

    /// Returns a raw command sender for asynchronous dispatch.
    pub fn command_sender(&self) -> Sender<EngineCommand> {
        self.tx.clone()
    }

    /// Enqueues an [`EngineCommand`] asynchronously without blocking for completion.
    pub fn send(&self, cmd: EngineCommand) -> Result<(), ClipboardXError> {
        self.tx.send(cmd).map_err(|_| actor_closed_error())
    }

    /// Executes `f` synchronously on the single-writer engine thread and returns its `Result`.
    pub(crate) fn exec<T: Send + 'static>(
        &self,
        f: impl FnOnce(&mut CoreEngine) -> Result<T, ClipboardXError> + Send + 'static,
    ) -> Result<T, ClipboardXError> {
        let (reply_tx, reply_rx) = crossbeam_channel::bounded(1);
        self.send(EngineCommand::Task(Box::new(move |engine| {
            let _ = reply_tx.send(f(engine));
        })))?;
        reply_rx.recv().map_err(|_| actor_closed_error())?
    }

    /// Executes an infallible closure `f` synchronously on the engine thread and returns its value.
    fn exec_val<T: Send + 'static>(
        &self,
        f: impl FnOnce(&mut CoreEngine) -> T + Send + 'static,
    ) -> Result<T, ClipboardXError> {
        let (reply_tx, reply_rx) = crossbeam_channel::bounded(1);
        self.send(EngineCommand::Task(Box::new(move |engine| {
            let _ = reply_tx.send(f(engine));
        })))?;
        reply_rx.recv().map_err(|_| actor_closed_error())
    }

    /// Dispatches a fire-and-forget mutation onto the engine thread, logging any error with `op`.
    fn fire_logged(
        &self,
        op: &'static str,
        f: impl FnOnce(&mut CoreEngine) -> Result<(), ClipboardXError> + Send + 'static,
    ) -> Result<(), ClipboardXError> {
        self.send(EngineCommand::Task(Box::new(move |engine| {
            if let Err(err) = f(engine) {
                tracing::warn!(error = %err, "CoreEngineActor {op} failed");
            }
        })))
    }

    pub fn ingest_event(
        &self,
        event: CapturedClipboardEvent,
    ) -> Result<Option<ClipItemId>, ClipboardXError> {
        self.exec(move |e| e.ingest_event(event))
    }

    pub fn set_filter(&self, filter: ViewFilterState) -> Result<(), ClipboardXError> {
        self.fire_logged("set_filter", move |e| e.set_filter(filter))
    }

    pub fn set_active_tab(&self, tab: FilterTab) -> Result<(), ClipboardXError> {
        self.fire_logged("set_active_tab", move |e| e.set_active_tab(tab))
    }

    pub fn set_active_group(&self, group_id: Option<GroupId>) -> Result<(), ClipboardXError> {
        self.fire_logged("set_active_group", move |e| e.set_active_group(group_id))
    }

    pub fn set_search_query(&self, query: impl Into<String>) -> Result<(), ClipboardXError> {
        let query = query.into();
        self.fire_logged("set_search_query", move |e| e.set_search_query(query))
    }

    pub fn set_active_app(&self, app: Option<String>) -> Result<(), ClipboardXError> {
        self.fire_logged("set_active_app", move |e| e.set_active_app(app))
    }

    pub fn toggle_favorite(&self, id: ClipItemId) -> Result<bool, ClipboardXError> {
        self.exec(move |e| e.toggle_favorite(id))
    }

    pub fn pin_item(&self, id: ClipItemId) -> Result<i64, ClipboardXError> {
        self.exec(move |e| e.pin_item(id))
    }

    pub fn unpin_item(&self, id: ClipItemId) -> Result<bool, ClipboardXError> {
        self.exec(move |e| e.unpin_item(id))
    }

    pub fn move_pinned_item(
        &self,
        id: ClipItemId,
        direction: PinMoveDirection,
    ) -> Result<Option<i64>, ClipboardXError> {
        self.exec(move |e| e.move_pinned_item(id, direction))
    }

    pub fn move_pinned_to(
        &self,
        id: ClipItemId,
        target_index: usize,
    ) -> Result<Option<i64>, ClipboardXError> {
        self.exec(move |e| e.move_pinned_to(id, target_index))
    }

    pub fn record_paste_usage(
        &self,
        id: ClipItemId,
        target_app_name: Option<String>,
        move_to_top: bool,
    ) -> Result<bool, ClipboardXError> {
        self.exec(move |e| e.record_paste_usage(id, target_app_name.as_deref(), move_to_top))
    }

    pub fn update_alias(
        &self,
        id: ClipItemId,
        alias: impl Into<String>,
    ) -> Result<(), ClipboardXError> {
        let alias = alias.into();
        self.exec(move |e| e.update_alias(id, &alias))
    }

    pub fn update_ocr_text(
        &self,
        id: ClipItemId,
        ocr_text: impl Into<String>,
    ) -> Result<(), ClipboardXError> {
        let ocr_text = ocr_text.into();
        self.exec(move |e| e.update_ocr_text(id, &ocr_text))
    }

    pub fn create_text_item(
        &self,
        text: impl Into<String>,
        alias: impl Into<String>,
        group_id: Option<GroupId>,
    ) -> Result<ClipItemId, ClipboardXError> {
        let text = text.into();
        let alias = alias.into();
        self.exec(move |e| e.create_text_item(&text, &alias, group_id))
    }

    pub fn update_item_text(
        &self,
        id: ClipItemId,
        new_text: impl Into<String>,
    ) -> Result<ClipItemId, ClipboardXError> {
        let new_text = new_text.into();
        self.exec(move |e| e.update_item_text(id, &new_text))
    }

    pub fn create_group(&self, name: impl Into<String>) -> Result<GroupId, ClipboardXError> {
        let name = name.into();
        self.exec(move |e| e.create_group(&name))
    }

    pub fn rename_group(
        &self,
        id: GroupId,
        new_name: impl Into<String>,
    ) -> Result<String, ClipboardXError> {
        let new_name = new_name.into();
        self.exec(move |e| e.rename_group(id, &new_name))
    }

    pub fn delete_group(&self, id: GroupId) -> Result<(), ClipboardXError> {
        self.exec(move |e| e.delete_group(id))
    }

    pub fn assign_group(
        &self,
        item_id: ClipItemId,
        group_id: Option<GroupId>,
    ) -> Result<(), ClipboardXError> {
        self.exec(move |e| e.assign_group(item_id, group_id))
    }

    pub fn assign_group_batch(
        &self,
        ids: Vec<ClipItemId>,
        group_id: Option<GroupId>,
    ) -> Result<usize, ClipboardXError> {
        self.exec(move |e| e.assign_group_batch(&ids, group_id))
    }

    pub fn add_item_tag(
        &self,
        id: ClipItemId,
        tag: impl Into<String>,
    ) -> Result<Vec<String>, ClipboardXError> {
        let tag = tag.into();
        self.exec(move |e| e.add_item_tag(id, &tag))
    }

    pub fn remove_item_tag(
        &self,
        id: ClipItemId,
        tag: impl Into<String>,
    ) -> Result<Vec<String>, ClipboardXError> {
        let tag = tag.into();
        self.exec(move |e| e.remove_item_tag(id, &tag))
    }

    pub fn set_item_tags(
        &self,
        id: ClipItemId,
        tags: Vec<String>,
    ) -> Result<Vec<String>, ClipboardXError> {
        self.exec(move |e| e.set_item_tags(id, tags))
    }

    pub fn delete_item(&self, id: ClipItemId) -> Result<(), ClipboardXError> {
        self.exec(move |e| e.delete_item(id))
    }

    pub fn delete_items_batch(
        &self,
        ids: Vec<ClipItemId>,
        undo_budget: Option<crate::service::UndoCaptureBudget>,
    ) -> Result<BatchDeleteOutcome, ClipboardXError> {
        self.exec(move |e| e.delete_items_batch(&ids, undo_budget))
    }

    pub fn restore_deleted_item(
        &self,
        snapshot: DeletedClipSnapshot,
    ) -> Result<Option<ClipItemId>, ClipboardXError> {
        self.exec(move |e| e.restore_deleted_item(&snapshot))
    }

    pub fn restore_deleted_items_batch(
        &self,
        snapshots: Vec<DeletedClipSnapshot>,
    ) -> Result<BatchRestoreOutcome, ClipboardXError> {
        self.exec(move |e| e.restore_deleted_items_batch(&snapshots))
    }

    pub fn clear_unpinned(&self) -> Result<usize, ClipboardXError> {
        self.exec(CoreEngine::clear_unpinned)
    }

    pub fn update_config(&self, config: AppConfig) -> Result<(), ClipboardXError> {
        self.fire_logged("update_config", move |e| e.update_config(config))
    }

    pub fn purge_expired_otp(&self) -> Result<usize, ClipboardXError> {
        self.exec(CoreEngine::purge_expired_otp)
    }

    pub fn has_active_otp_items(&self) -> Result<bool, ClipboardXError> {
        self.exec(|e| e.has_active_otp_items())
    }

    pub fn prune_retention(&self) -> Result<usize, ClipboardXError> {
        self.exec(CoreEngine::prune_retention)
    }

    pub fn restore_all_pending_eviction(&self) -> Result<usize, ClipboardXError> {
        self.exec(CoreEngine::restore_all_pending_eviction)
    }

    pub fn purge_pending_eviction_now(&self) -> Result<usize, ClipboardXError> {
        self.exec(CoreEngine::purge_pending_eviction_now)
    }

    pub fn shrink_memory(&self) -> Result<(), ClipboardXError> {
        self.send(EngineCommand::Task(Box::new(|e| e.shrink_memory())))
    }

    pub fn expand_hot_index(&self, soft_cap: usize) -> Result<(), ClipboardXError> {
        self.fire_logged("expand_hot_index", move |e| e.expand_hot_index(soft_cap))
    }

    /// Zero-I/O FIFO round-trip barrier ensuring all previously queued fire-and-forget commands
    /// (such as `set_filter` or `lock_vault`) have been applied to the published snapshot.
    pub fn sync_barrier(&self) -> Result<(), ClipboardXError> {
        self.exec(|_| Ok(()))
    }

    /// Updates UI panel visibility so background captures skip snapshot materialization while
    /// hidden and materialize synchronously once when the panel opens.
    pub fn set_ui_visible(&self, visible: bool) {
        if visible {
            let _ = self.exec(|e| e.set_ui_visible(true));
        } else {
            let _ = self.fire_logged("set_ui_visible", |e| e.set_ui_visible(false));
        }
    }

    pub fn export_vault_dek(&self) -> Result<Option<Zeroizing<[u8; 32]>>, ClipboardXError> {
        self.exec_val(|e| e.export_vault_dek())
    }

    pub fn set_vault_session_hooks(
        &self,
        on_active_activity: Arc<dyn Fn() + Send + Sync>,
        on_timeout_expired: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<(), ClipboardXError> {
        self.exec_val(move |e| e.set_vault_session_hooks(on_active_activity, on_timeout_expired))
    }

    pub fn restore_vault_dek(
        &self,
        dek: Zeroizing<[u8; 32]>,
        remaining_ttl_ms: Option<u64>,
    ) -> Result<(), ClipboardXError> {
        self.exec(move |e| e.restore_vault_dek(dek, remaining_ttl_ms))
    }

    pub fn reload_from_storage(&self) -> Result<(), ClipboardXError> {
        self.exec(CoreEngine::reload_from_storage)
    }

    /// Reloads hot state only when `PRAGMA data_version` changed due to an external connection.
    pub fn reload_from_storage_if_changed(&self) -> Result<bool, ClipboardXError> {
        self.exec(CoreEngine::reload_if_externally_modified)
    }

    pub fn try_unlock_vault_trusted(&self) -> Result<bool, ClipboardXError> {
        self.exec(CoreEngine::try_unlock_vault_trusted)
    }

    pub fn init_vault_with_passphrase(
        &self,
        passphrase: &[u8],
        cache_trusted: bool,
    ) -> Result<(), ClipboardXError> {
        let secret = Zeroizing::new(passphrase.to_vec());
        self.exec(move |e| e.init_vault_with_passphrase(&secret, cache_trusted))
    }

    pub fn unlock_vault_with_passphrase(
        &self,
        passphrase: &[u8],
        cache_trusted: bool,
    ) -> Result<(), ClipboardXError> {
        let secret = Zeroizing::new(passphrase.to_vec());
        self.exec(move |e| e.unlock_vault_with_passphrase(&secret, cache_trusted))
    }

    pub fn lock_vault(&self) -> Result<(), ClipboardXError> {
        self.fire_logged("lock_vault", CoreEngine::lock_vault)
    }

    pub fn reset_vault(&self) -> Result<(), ClipboardXError> {
        self.exec(CoreEngine::reset_vault)
    }

    pub fn change_vault_passphrase(
        &self,
        current: &[u8],
        next: &[u8],
    ) -> Result<(), ClipboardXError> {
        let cur = Zeroizing::new(current.to_vec());
        let nxt = Zeroizing::new(next.to_vec());
        self.exec(move |e| e.change_vault_passphrase(&cur, &nxt))
    }

    pub fn attach_vault_passphrase_while_unlocked(
        &self,
        next: &[u8],
    ) -> Result<(), ClipboardXError> {
        let nxt = Zeroizing::new(next.to_vec());
        self.exec(move |e| e.attach_vault_passphrase_while_unlocked(&nxt))
    }

    pub fn enable_vault_trusted_while_unlocked(&self) -> Result<(), ClipboardXError> {
        self.exec(CoreEngine::enable_vault_trusted_while_unlocked)
    }

    pub fn clear_vault_trusted_cache(&self) -> Result<(), ClipboardXError> {
        self.exec(CoreEngine::clear_vault_trusted_cache)
    }

    pub fn create_vault_entry(
        &self,
        draft: VaultEntryDraft,
    ) -> Result<VaultEntryId, ClipboardXError> {
        self.exec(move |e| e.create_vault_entry(&draft))
    }

    pub fn update_vault_entry(
        &self,
        id: VaultEntryId,
        draft: VaultEntryDraft,
    ) -> Result<(), ClipboardXError> {
        self.exec(move |e| e.update_vault_entry(id, &draft))
    }

    pub fn toggle_vault_auto_submit(&self, id: VaultEntryId) -> Result<bool, ClipboardXError> {
        self.exec(move |e| e.toggle_vault_auto_submit(id))
    }

    pub fn delete_vault_entry(&self, id: VaultEntryId) -> Result<(), ClipboardXError> {
        self.exec(move |e| e.delete_vault_entry(id))
    }

    pub fn load_cold_clip(&self, id: ClipItemId) -> Result<ColdClipDetail, ClipboardXError> {
        self.exec(move |e| e.load_cold_clip(id))
    }

    /// Resolves the exact 0-based index of `id` in the unfiltered timeline for `tab`.
    pub fn locate_clip_timeline_index(
        &self,
        id: ClipItemId,
        tab: FilterTab,
    ) -> Result<Option<usize>, ClipboardXError> {
        self.exec(move |e| e.locate_clip_timeline_index(id, tab))
    }

    /// Checks membership independently of the current view filters and snapshot limit.
    pub fn missing_clip_ids(
        &self,
        ids: HashSet<ClipItemId>,
    ) -> Result<HashSet<ClipItemId>, ClipboardXError> {
        self.exec(move |engine| {
            let mut missing = HashSet::new();
            for id in ids {
                if engine.hot_index().contains(id) {
                    continue;
                }
                match engine.service().load_hot_candidate_by_id(id) {
                    Ok(_) => {}
                    Err(ClipboardXError::Storage(StorageError::NotFound(_))) => {
                        missing.insert(id);
                    }
                    Err(err) => return Err(err),
                }
            }
            Ok(missing)
        })
    }

    pub fn load_paste_payload(
        &self,
        id: ClipItemId,
        plain_text_only: bool,
    ) -> Result<ClipboardPayload, ClipboardXError> {
        self.exec(move |e| e.load_paste_payload(id, plain_text_only))
    }

    pub fn load_write_batch(
        &self,
        id: ClipItemId,
        force_plain: bool,
        target_os: Option<OsKind>,
    ) -> Result<ClipboardWriteBatch, ClipboardXError> {
        self.exec(move |e| e.load_write_batch(id, force_plain, target_os))
    }

    pub fn set_derived_text(
        &self,
        id: ClipItemId,
        derived_text: Option<String>,
    ) -> Result<(), ClipboardXError> {
        self.exec(move |e| e.set_derived_text(id, derived_text.as_deref()))
    }

    pub fn capture_undo_snapshot(
        &self,
        id: ClipItemId,
        max_blob_bytes: usize,
    ) -> Result<DeletedClipSnapshot, ClipboardXError> {
        self.exec(move |e| e.capture_undo_snapshot(id, max_blob_bytes))
    }

    pub fn load_vault_secret(
        &self,
        id: VaultEntryId,
    ) -> Result<VaultSecretDetail, ClipboardXError> {
        self.exec(move |e| e.load_vault_secret(id))
    }

    pub fn load_vault_secret_passive(
        &self,
        id: VaultEntryId,
    ) -> Result<VaultSecretDetail, ClipboardXError> {
        self.exec(move |e| e.load_vault_secret_passive(id))
    }

    pub fn expire_vault_if_timed_out(&self) -> Result<bool, ClipboardXError> {
        self.exec(CoreEngine::expire_vault_if_timed_out)
    }

    pub fn load_blob_png(&self, blob_ref: impl Into<String>) -> Result<Vec<u8>, ClipboardXError> {
        let blob_ref = blob_ref.into();
        self.exec(move |e| e.service().load_blob_png_bytes(&blob_ref))
    }

    pub fn load_merged_plain_text(
        &self,
        ids: Vec<ClipItemId>,
        separator: impl Into<String>,
    ) -> Result<String, ClipboardXError> {
        let separator = separator.into();
        self.exec(move |e| e.service().load_merged_plain_text(&ids, &separator))
    }

    pub fn reclaim_disk_space(&self) -> Result<(), ClipboardXError> {
        self.exec(|e| e.reclaim_disk_space())
    }

    pub fn cas_thumb_bytes(&self) -> u64 {
        self.exec_val(|e| e.cas_thumb_bytes()).unwrap_or(0)
    }

    pub fn checkpoint_wal_passive(&self) {
        let _ = self.exec_val(|e| e.checkpoint_wal_passive());
    }

    /// Requests a synchronous `WAL TRUNCATE` checkpoint on the single-writer actor thread with
    /// a bounded `1500ms` timeout so OS shutdown hooks never block indefinitely.
    pub fn checkpoint_wal_truncate(&self) {
        const SHUTDOWN_WAL_TIMEOUT: Duration = Duration::from_millis(1500);
        let (reply_tx, reply_rx) = crossbeam_channel::bounded(1);
        if self
            .tx
            .send(EngineCommand::Task(Box::new(move |e| {
                e.checkpoint_wal_truncate();
                let _ = reply_tx.send(());
            })))
            .is_ok()
        {
            let _ = reply_rx.recv_timeout(SHUTDOWN_WAL_TIMEOUT);
        }
    }

    pub fn export_cbx(
        &self,
        path: &Path,
        passphrase: Option<&[u8]>,
    ) -> Result<CbxExportStats, ClipboardXError> {
        let pass = passphrase.map(|p| Zeroizing::new(p.to_vec()));
        let target = path.to_path_buf();
        self.exec(move |e| e.export_cbx(&target, pass.as_deref().map(Vec::as_slice)))
    }

    pub fn import_cbx(
        &self,
        path: &Path,
        passphrase: Option<&[u8]>,
    ) -> Result<(CbxImportStats, Option<AppConfig>), ClipboardXError> {
        let pass = passphrase.map(|p| Zeroizing::new(p.to_vec()));
        let target = path.to_path_buf();
        self.exec(move |e| e.import_cbx(&target, pass.as_deref().map(Vec::as_slice)))
    }

    pub fn import_ditto(&self, path: &Path) -> Result<DittoImportStats, ClipboardXError> {
        let target = path.to_path_buf();
        self.exec(move |e| e.import_ditto(&target))
    }

    /// Signals the background actor thread to flush WAL checkpoints and terminate cleanly.
    pub fn shutdown(&self) {
        let _ = self.tx.send(EngineCommand::Shutdown);
        if let Ok(mut guard) = self.worker.lock()
            && let Some(handle) = guard.take()
        {
            let _ = handle.join();
        }
    }
}

fn actor_closed_error() -> ClipboardXError {
    ClipboardXError::Storage(StorageError::Database(
        "CoreEngineActor command channel is closed".to_owned(),
    ))
}

fn run_actor_loop(mut engine: CoreEngine, rx: Receiver<EngineCommand>) {
    while let Ok(cmd) = rx.recv() {
        match cmd {
            EngineCommand::Task(task) => task(&mut engine),
            EngineCommand::Shutdown => break,
        }
    }
    engine.checkpoint_wal_passive();
}
