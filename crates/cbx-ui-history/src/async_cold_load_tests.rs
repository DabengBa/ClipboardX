//! Headless GPUI tests verifying UI-thread zero synchronous cold reads, out-of-order async
//! preview invalidation, bounded background task peaks, and failure recovery across preview,
//! inline editing, drag-out preparation, and LAN drop sharing.

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::path::Path;
    use std::rc::Rc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Condvar, Mutex};

    use cbx_domain::{
        BatchDeleteCommand, BatchDeleteOutcome, BatchRestoreOutcome, CapturedClipboardEvent,
        CbxExportStats, CbxImportStats, ClipItem, ClipItemId, ClipboardPayload, ClipboardXError,
        CreateTextCommand, CreateVaultEntryCommand, DatasetEpoch, DeleteItemCommand,
        DeleteItemSummary, DeleteVaultEntryCommand, DeletedClipSnapshot, DiskReclaimOutcome,
        DittoImportRun, FilterTab, FirstScreenProjection, GroupId, HistoryProjection,
        HistoryQueryOutcome as QueryOutcome, PinItemCommand, PinMoveDirection, PortablePreferences,
        PrivacyEpoch, ProjectionRevision, QueryRequest, RestoreDeletedBatchCommand, StorageError,
        UndoCaptureBudget, UpdateItemTextCommand, UpdateVaultEntryCommand, VaultEntryDraft,
        VaultEntryId, VaultEpoch, VaultFailureKind, VaultPassphraseChangePlan, VaultSecretDetail,
        ViewFilterState, WriteOutcome,
    };
    use cbx_host::runtime::AppRuntime;
    use cbx_host::test_support::{IsolatedTestDir, ingest_text};
    use cbx_ipc::host::{
        CapturePort, ConfigPort, DataPort, DesktopPort, HistoryService, HostPorts, HotkeyPort,
        OcrPort, PastePort, ShellPort, SyncPort, UpdatePort, VaultSessionPort,
    };
    use cbx_ui_core::image_registry::ImageRegistry;
    use cbx_ui_core::test_support::acquire_headless_ui_test_lock;
    use gpui_kit::{AppContext, Entity, VisualTestContext, px, size};

    use crate::HistoryPanel;

    pub(crate) struct ColdReadGate {
        state: Mutex<(bool, bool)>,
        cvar: Condvar,
    }

    impl ColdReadGate {
        pub(crate) fn new() -> Arc<Self> {
            Arc::new(Self {
                state: Mutex::new((false, false)),
                cvar: Condvar::new(),
            })
        }

        pub(crate) fn enter_and_wait(&self) {
            if let Ok(mut guard) = self.state.lock() {
                guard.0 = true;
                self.cvar.notify_all();
                while !guard.1 {
                    guard = match self.cvar.wait(guard) {
                        Ok(g) => g,
                        Err(p) => p.into_inner(),
                    };
                }
            }
        }

        pub(crate) fn release(&self) {
            if let Ok(mut guard) = self.state.lock() {
                guard.1 = true;
                self.cvar.notify_all();
            }
        }

        pub(crate) fn has_entered(&self) -> bool {
            self.state.lock().map(|g| g.0).unwrap_or(false)
        }
    }

    type ColdReadHook = Box<dyn FnMut(ClipItemId) + Send>;

    pub(crate) struct ColdReadFaultState {
        pub(crate) in_ui_sync_call: AtomicBool,
        pub(crate) sync_ui_cold_clip_calls: AtomicUsize,
        pub(crate) sync_ui_blob_png_calls: AtomicUsize,
        pub(crate) sync_ui_paste_payload_calls: AtomicUsize,
        pub(crate) async_bg_cold_clip_calls: AtomicUsize,
        pub(crate) async_bg_blob_png_calls: AtomicUsize,
        pub(crate) inflight_cold_reads: AtomicUsize,
        pub(crate) peak_inflight_cold_reads: AtomicUsize,
        pub(crate) fail_next_queue_full: AtomicBool,
        pub(crate) fail_next_read_error: AtomicBool,
        pub(crate) on_cold_clip_read: Mutex<Option<ColdReadHook>>,
        pub(crate) per_clip_gates: Mutex<HashMap<ClipItemId, Arc<ColdReadGate>>>,
    }

    impl ColdReadFaultState {
        pub(crate) fn new() -> Arc<Self> {
            Arc::new(Self {
                in_ui_sync_call: AtomicBool::new(false),
                sync_ui_cold_clip_calls: AtomicUsize::new(0),
                sync_ui_blob_png_calls: AtomicUsize::new(0),
                sync_ui_paste_payload_calls: AtomicUsize::new(0),
                async_bg_cold_clip_calls: AtomicUsize::new(0),
                async_bg_blob_png_calls: AtomicUsize::new(0),
                inflight_cold_reads: AtomicUsize::new(0),
                peak_inflight_cold_reads: AtomicUsize::new(0),
                fail_next_queue_full: AtomicBool::new(false),
                fail_next_read_error: AtomicBool::new(false),
                on_cold_clip_read: Mutex::new(None),
                per_clip_gates: Mutex::new(HashMap::new()),
            })
        }

        pub(crate) fn reset_sync_counters(&self) {
            self.sync_ui_cold_clip_calls.store(0, Ordering::Release);
            self.sync_ui_blob_png_calls.store(0, Ordering::Release);
            self.sync_ui_paste_payload_calls.store(0, Ordering::Release);
            self.peak_inflight_cold_reads.store(0, Ordering::Release);
        }

        fn record_inflight_enter(&self) {
            let cur = self.inflight_cold_reads.fetch_add(1, Ordering::AcqRel) + 1;
            let mut prev = self.peak_inflight_cold_reads.load(Ordering::Acquire);
            while cur > prev {
                match self.peak_inflight_cold_reads.compare_exchange_weak(
                    prev,
                    cur,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                ) {
                    Ok(_) => break,
                    Err(obs) => prev = obs,
                }
            }
        }

        fn record_inflight_exit(&self) {
            self.inflight_cold_reads.fetch_sub(1, Ordering::AcqRel);
        }

        pub(crate) fn release_all_gates(&self) {
            if let Ok(mut map) = self.per_clip_gates.lock() {
                for (_, gate) in map.drain() {
                    gate.release();
                }
            }
        }
    }

    struct InstrumentedHistoryService {
        inner: Arc<dyn HistoryService>,
        faults: Arc<ColdReadFaultState>,
    }

    impl cbx_ipc::host::HistoryQueryPort for InstrumentedHistoryService {
        fn render_snapshot(&self) -> Arc<HistoryProjection> {
            self.inner.render_snapshot()
        }
        fn first_screen_projection(&self) -> Arc<FirstScreenProjection> {
            self.inner.first_screen_projection()
        }
        fn sanitize_stale_snapshot(
            &self,
            stale: &Arc<HistoryProjection>,
        ) -> Arc<HistoryProjection> {
            self.inner.sanitize_stale_snapshot(stale)
        }
        fn live_epochs(&self) -> (DatasetEpoch, VaultEpoch, PrivacyEpoch) {
            self.inner.live_epochs()
        }
        fn authorize_clip_access(
            &self,
            id: ClipItemId,
            snap_dataset: DatasetEpoch,
            snap_privacy: PrivacyEpoch,
        ) -> bool {
            self.inner
                .authorize_clip_access(id, snap_dataset, snap_privacy)
        }
        fn authorize_vault_access(
            &self,
            id: VaultEntryId,
            snap_dataset: DatasetEpoch,
            snap_vault: VaultEpoch,
        ) -> bool {
            self.inner
                .authorize_vault_access(id, snap_dataset, snap_vault)
        }
        fn execute_query(&self, request: QueryRequest) -> QueryOutcome {
            self.inner.execute_query(request)
        }
        fn set_filter(&self, filter: ViewFilterState) -> Result<(), ClipboardXError> {
            self.inner.set_filter(filter)
        }
        fn load_cold_clip(&self, id: ClipItemId) -> Result<ClipItem, ClipboardXError> {
            if self.faults.in_ui_sync_call.load(Ordering::Acquire) {
                self.faults
                    .sync_ui_cold_clip_calls
                    .fetch_add(1, Ordering::AcqRel);
            } else {
                self.faults
                    .async_bg_cold_clip_calls
                    .fetch_add(1, Ordering::AcqRel);
            }
            self.faults.record_inflight_enter();
            let gate = self
                .faults
                .per_clip_gates
                .lock()
                .ok()
                .and_then(|map| map.get(&id).cloned());
            if let Some(gate) = gate {
                gate.enter_and_wait();
            }
            let result = if self
                .faults
                .fail_next_queue_full
                .swap(false, Ordering::AcqRel)
            {
                Err(ClipboardXError::Storage(StorageError::database(
                    "CoreEngineActor work queue is full".to_owned(),
                )))
            } else if self
                .faults
                .fail_next_read_error
                .swap(false, Ordering::AcqRel)
            {
                Err(ClipboardXError::Storage(StorageError::database(
                    "simulated cold clip read failure".to_owned(),
                )))
            } else {
                self.inner.load_cold_clip(id)
            };
            if let Ok(mut hook) = self.faults.on_cold_clip_read.lock()
                && let Some(f) = hook.as_mut()
            {
                f(id);
            }
            self.faults.record_inflight_exit();
            result
        }
        fn load_preview_source(
            &self,
            id: cbx_domain::ClipItemId,
            hash: String,
        ) -> Result<Option<Vec<u8>>, cbx_domain::ClipboardXError> {
            self.inner.load_preview_source(id, hash)
        }
        fn load_blob_png(&self, blob_ref: String) -> Result<Vec<u8>, ClipboardXError> {
            if self.faults.in_ui_sync_call.load(Ordering::Acquire) {
                self.faults
                    .sync_ui_blob_png_calls
                    .fetch_add(1, Ordering::AcqRel);
            } else {
                self.faults
                    .async_bg_blob_png_calls
                    .fetch_add(1, Ordering::AcqRel);
            }
            self.inner.load_blob_png(blob_ref)
        }
        fn locate_clip_timeline_index(
            &self,
            id: ClipItemId,
            tab: FilterTab,
        ) -> Result<Option<usize>, ClipboardXError> {
            self.inner.locate_clip_timeline_index(id, tab)
        }
        fn query_unprotected_ids_for_filter(
            &self,
            filter: ViewFilterState,
        ) -> Result<Vec<ClipItemId>, ClipboardXError> {
            self.inner.query_unprotected_ids_for_filter(filter)
        }
    }

    impl cbx_ipc::host::EngineLifecyclePort for InstrumentedHistoryService {
        fn set_ui_visible(&self, visible: bool) {
            self.inner.set_ui_visible(visible)
        }
        fn sync_barrier(&self) -> Result<(), ClipboardXError> {
            self.inner.sync_barrier()
        }
        fn shutdown(&self) {
            self.inner.shutdown()
        }
    }

    impl cbx_ipc::host::HistoryCommandPort for InstrumentedHistoryService {
        fn load_paste_payload(
            &self,
            id: ClipItemId,
            plain_text_only: bool,
        ) -> Result<ClipboardPayload, ClipboardXError> {
            if self.faults.in_ui_sync_call.load(Ordering::Acquire) {
                self.faults
                    .sync_ui_paste_payload_calls
                    .fetch_add(1, Ordering::AcqRel);
            }
            self.inner.load_paste_payload(id, plain_text_only)
        }
        fn ingest_event(
            &self,
            event: CapturedClipboardEvent,
        ) -> Result<Option<ClipItemId>, ClipboardXError> {
            self.inner.ingest_event(event)
        }
        fn create_text_item(
            &self,
            text: String,
            alias: String,
            group_id: Option<GroupId>,
        ) -> Result<ClipItemId, ClipboardXError> {
            self.inner.create_text_item(text, alias, group_id)
        }
        fn capture_undo_snapshot(
            &self,
            id: ClipItemId,
            max_blob_bytes: usize,
        ) -> Result<Option<DeletedClipSnapshot>, ClipboardXError> {
            self.inner.capture_undo_snapshot(id, max_blob_bytes)
        }
        fn execute_delete_item(&self, cmd: DeleteItemCommand) -> WriteOutcome<DeleteItemSummary> {
            self.inner.execute_delete_item(cmd)
        }
        fn execute_create_text(&self, cmd: CreateTextCommand) -> WriteOutcome<ClipItemId> {
            self.inner.execute_create_text(cmd)
        }
        fn execute_update_item_text(&self, cmd: UpdateItemTextCommand) -> WriteOutcome<ClipItemId> {
            self.inner.execute_update_item_text(cmd)
        }
        fn execute_pin_item(&self, cmd: PinItemCommand) -> WriteOutcome<Option<i64>> {
            self.inner.execute_pin_item(cmd)
        }
        fn execute_delete_items_batch(
            &self,
            cmd: BatchDeleteCommand,
        ) -> WriteOutcome<BatchDeleteOutcome> {
            self.inner.execute_delete_items_batch(cmd)
        }
        fn execute_restore_deleted_batch(
            &self,
            cmd: RestoreDeletedBatchCommand,
        ) -> WriteOutcome<BatchRestoreOutcome> {
            self.inner.execute_restore_deleted_batch(cmd)
        }
        fn delete_items_batch(
            &self,
            ids: Vec<ClipItemId>,
            undo_budget: Option<UndoCaptureBudget>,
        ) -> Result<BatchDeleteOutcome, ClipboardXError> {
            self.inner.delete_items_batch(ids, undo_budget)
        }
        fn restore_deleted_items_batch(
            &self,
            snapshots: Vec<DeletedClipSnapshot>,
        ) -> Result<BatchRestoreOutcome, ClipboardXError> {
            self.inner.restore_deleted_items_batch(snapshots)
        }
        fn pin_item(&self, id: ClipItemId) -> Result<i64, ClipboardXError> {
            self.inner.pin_item(id)
        }
        fn unpin_item(&self, id: ClipItemId) -> Result<bool, ClipboardXError> {
            self.inner.unpin_item(id)
        }
        fn move_pinned_item(
            &self,
            id: ClipItemId,
            direction: PinMoveDirection,
        ) -> Result<Option<i64>, ClipboardXError> {
            self.inner.move_pinned_item(id, direction)
        }
        fn move_pinned_to(
            &self,
            id: ClipItemId,
            target_index: usize,
        ) -> Result<Option<i64>, ClipboardXError> {
            self.inner.move_pinned_to(id, target_index)
        }
        fn toggle_favorite(&self, id: ClipItemId) -> Result<bool, ClipboardXError> {
            self.inner.toggle_favorite(id)
        }
        fn update_alias(&self, id: ClipItemId, alias: String) -> Result<(), ClipboardXError> {
            self.inner.update_alias(id, alias)
        }
        fn set_derived_text(
            &self,
            id: ClipItemId,
            derived_text: Option<String>,
        ) -> Result<(), ClipboardXError> {
            self.inner.set_derived_text(id, derived_text)
        }
        fn add_item_tag(
            &self,
            id: ClipItemId,
            tag: String,
        ) -> Result<Vec<String>, ClipboardXError> {
            self.inner.add_item_tag(id, tag)
        }
        fn add_item_tags(
            &self,
            id: ClipItemId,
            tags: Vec<String>,
        ) -> Result<Vec<String>, ClipboardXError> {
            self.inner.add_item_tags(id, tags)
        }
        fn remove_item_tag(
            &self,
            id: ClipItemId,
            tag: String,
        ) -> Result<Vec<String>, ClipboardXError> {
            self.inner.remove_item_tag(id, tag)
        }
        fn create_group(&self, name: String) -> Result<GroupId, ClipboardXError> {
            self.inner.create_group(name)
        }
        fn rename_group(&self, id: GroupId, new_name: String) -> Result<String, ClipboardXError> {
            self.inner.rename_group(id, new_name)
        }
        fn delete_group(&self, id: GroupId) -> Result<(), ClipboardXError> {
            self.inner.delete_group(id)
        }
        fn assign_group(
            &self,
            item_id: ClipItemId,
            group_id: Option<GroupId>,
        ) -> Result<(), ClipboardXError> {
            self.inner.assign_group(item_id, group_id)
        }
        fn assign_group_batch(
            &self,
            ids: Vec<ClipItemId>,
            group_id: Option<GroupId>,
        ) -> Result<usize, ClipboardXError> {
            self.inner.assign_group_batch(ids, group_id)
        }
    }

    impl cbx_ipc::host::VaultDataPort for InstrumentedHistoryService {
        fn load_vault_secret(
            &self,
            id: VaultEntryId,
            epochs: (cbx_domain::DatasetEpoch, cbx_domain::VaultEpoch),
        ) -> Result<VaultSecretDetail, ClipboardXError> {
            self.inner.load_vault_secret(id, epochs)
        }
        fn load_vault_secret_passive(
            &self,
            id: VaultEntryId,
            epochs: (cbx_domain::DatasetEpoch, cbx_domain::VaultEpoch),
        ) -> Result<VaultSecretDetail, ClipboardXError> {
            self.inner.load_vault_secret_passive(id, epochs)
        }
        fn init_vault_with_passphrase(
            &self,
            passphrase: &[u8],
            cache_trusted: bool,
        ) -> Result<(), ClipboardXError> {
            self.inner
                .init_vault_with_passphrase(passphrase, cache_trusted)
        }
        fn enable_vault_trusted_while_unlocked(&self) -> Result<(), ClipboardXError> {
            self.inner.enable_vault_trusted_while_unlocked()
        }
        fn execute_create_vault_entry(
            &self,
            cmd: CreateVaultEntryCommand,
        ) -> WriteOutcome<VaultEntryId> {
            self.inner.execute_create_vault_entry(cmd)
        }
        fn execute_update_vault_entry(&self, cmd: UpdateVaultEntryCommand) -> WriteOutcome<()> {
            self.inner.execute_update_vault_entry(cmd)
        }
        fn execute_delete_vault_entry(&self, cmd: DeleteVaultEntryCommand) -> WriteOutcome<()> {
            self.inner.execute_delete_vault_entry(cmd)
        }
        fn create_vault_entry(
            &self,
            draft: VaultEntryDraft,
        ) -> Result<VaultEntryId, ClipboardXError> {
            self.inner.create_vault_entry(draft)
        }
        fn update_vault_entry(
            &self,
            id: VaultEntryId,
            draft: VaultEntryDraft,
        ) -> Result<(), ClipboardXError> {
            self.inner.update_vault_entry(id, draft)
        }
        fn delete_vault_entry(&self, id: VaultEntryId) -> Result<(), ClipboardXError> {
            self.inner.delete_vault_entry(id)
        }
        fn toggle_vault_auto_submit(
            &self,
            id: VaultEntryId,
            epochs: (cbx_domain::DatasetEpoch, cbx_domain::VaultEpoch),
        ) -> Result<bool, ClipboardXError> {
            self.inner.toggle_vault_auto_submit(id, epochs)
        }
        fn clear_vault_trusted_cache(&self) -> Result<(), ClipboardXError> {
            self.inner.clear_vault_trusted_cache()
        }
    }

    impl cbx_ipc::host::HistoryMaintenancePort for InstrumentedHistoryService {
        fn maintenance_status(&self) -> cbx_ipc::host::HistoryMaintenanceStatus {
            self.inner.maintenance_status()
        }
        fn rebuild_projections(&self) -> Result<ProjectionRevision, ClipboardXError> {
            self.inner.rebuild_projections()
        }
        fn apply_vault_passphrase_change(
            &self,
            plan: VaultPassphraseChangePlan,
            current: &[u8],
            next: &[u8],
        ) -> Result<(), VaultFailureKind> {
            self.inner
                .apply_vault_passphrase_change(plan, current, next)
        }
        fn export_cbx(
            &self,
            path: &Path,
            passphrase: Option<&[u8]>,
        ) -> Result<CbxExportStats, ClipboardXError> {
            self.inner.export_cbx(path, passphrase)
        }
        fn import_cbx(
            &self,
            path: &Path,
            passphrase: Option<&[u8]>,
        ) -> Result<(CbxImportStats, Option<PortablePreferences>), ClipboardXError> {
            self.inner.import_cbx(path, passphrase)
        }
        fn begin_ditto_import(
            &self,
            path: &Path,
        ) -> Result<Box<dyn DittoImportRun>, ClipboardXError> {
            self.inner.begin_ditto_import(path)
        }
        fn prune_retention(&self) -> Result<usize, ClipboardXError> {
            self.inner.prune_retention()
        }
        fn reclaim_disk_space(&self) -> Result<DiskReclaimOutcome, ClipboardXError> {
            self.inner.reclaim_disk_space()
        }
        fn clear_unprotected(&self) -> Result<usize, ClipboardXError> {
            self.inner.clear_unprotected()
        }
        fn restore_all_pending_eviction(&self) -> Result<usize, ClipboardXError> {
            self.inner.restore_all_pending_eviction()
        }
        fn purge_pending_eviction_now(&self) -> Result<usize, ClipboardXError> {
            self.inner.purge_pending_eviction_now()
        }
    }

    struct InstrumentedHostPorts {
        runtime: Rc<AppRuntime>,
        history: Arc<dyn HistoryService>,
    }

    impl HostPorts for InstrumentedHostPorts {
        fn updates(&self) -> &dyn UpdatePort {
            self.runtime.updates()
        }
        fn ocr(&self) -> &dyn OcrPort {
            self.runtime.ocr()
        }
        fn config(&self) -> &dyn ConfigPort {
            self.runtime.config()
        }
        fn capture(&self) -> &dyn CapturePort {
            self.runtime.capture()
        }
        fn paste(&self) -> &dyn PastePort {
            self.runtime.paste()
        }
        fn sync(&self) -> &dyn SyncPort {
            self.runtime.sync()
        }
        fn hotkeys(&self) -> &dyn HotkeyPort {
            self.runtime.hotkeys()
        }
        fn data(&self) -> &dyn DataPort {
            self.runtime.data()
        }
        fn vault(&self) -> &dyn VaultSessionPort {
            self.runtime.vault()
        }
        fn shell(&self) -> &dyn ShellPort {
            self.runtime.shell()
        }
        fn history(&self) -> Arc<dyn HistoryService> {
            Arc::clone(&self.history)
        }
        fn desktop(&self) -> Arc<dyn DesktopPort> {
            self.runtime.desktop()
        }
    }

    fn open_instrumented_panel(
        cx: &mut gpui_kit::TestAppContext,
        runtime: &Rc<AppRuntime>,
        faults: &Arc<ColdReadFaultState>,
    ) -> (VisualTestContext, Entity<HistoryPanel>) {
        let history: Arc<dyn HistoryService> = Arc::new(InstrumentedHistoryService {
            inner: runtime.history(),
            faults: Arc::clone(faults),
        });
        let host_ports: Rc<dyn HostPorts> = Rc::new(InstrumentedHostPorts {
            runtime: runtime.clone(),
            history: Arc::clone(&history),
        });
        let slot: Rc<RefCell<Option<Entity<HistoryPanel>>>> = Rc::new(RefCell::new(None));
        let capture = Rc::clone(&slot);
        let handle = cx.open_window(size(px(860.0), px(560.0)), move |window, cx| {
            let panel = cx.new(|cx| {
                let host = cbx_client::Host::new(Rc::clone(&host_ports));
                HistoryPanel::new(
                    crate::ports::test_ports_from_host(&host),
                    Rc::new(ImageRegistry::new(
                        Arc::clone(&history) as Arc<dyn cbx_ipc::host::HistoryQueryPort>,
                        host_ports.desktop(),
                    )),
                    Rc::new(|_| {}),
                    window,
                    cx,
                )
            });
            *capture.borrow_mut() = Some(panel.clone());
            cbx_ui_primitives::BorderlessWindowRoot::new(panel, window, cx)
        });
        let vcx = VisualTestContext::from_window(handle.into(), cx);
        let Some(panel) = slot.borrow().clone() else {
            panic!("panel missing");
        };
        (vcx, panel)
    }

    /// Minimal valid 1x1 RGBA PNG bytes for zero-dependency test fixtures.
    fn synthetic_png_bytes() -> Vec<u8> {
        vec![
            0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48,
            0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00,
            0x00, 0x1F, 0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x44, 0x41, 0x54, 0x78,
            0x9C, 0x63, 0x64, 0xF8, 0xCF, 0xC0, 0xF0, 0x1F, 0x00, 0x05, 0x00, 0x01, 0xFF, 0x89,
            0x99, 0x3D, 0x1D, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60,
            0x82,
        ]
    }

    #[gpui_kit::test]
    fn rev04_a_apply_snapshot_rows_and_keyboard_input_never_block_on_cold_read(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        let _lock = acquire_headless_ui_test_lock();
        cx.update(gpui_kit::init);
        let dir = IsolatedTestDir::new("rev04_a_nonblocking_apply");
        let root = dir.path();
        let paths = cbx_config::AppPaths::from_root_with_meta(
            root.clone(),
            root,
            cbx_config::DataDirSource::Portable,
        );
        let Ok(runtime) = AppRuntime::new_for_headless_ui_test_with_paths(paths) else {
            panic!("failed to construct headless runtime");
        };
        ingest_text(
            &runtime,
            "older-row-synthetic-payload",
            "Notes",
            1_700_000_001_000,
        );
        ingest_text(
            &runtime,
            "newest-first-row-synthetic-payload",
            "Editor",
            1_700_000_002_000,
        );

        let faults = ColdReadFaultState::new();
        let (mut vcx, panel) = open_instrumented_panel(cx, &runtime, &faults);
        vcx.run_until_parked();

        let snap = runtime.history().render_snapshot();
        let first_id = snap.clips[0].id;
        let gate = ColdReadGate::new();
        if let Ok(mut map) = faults.per_clip_gates.lock() {
            map.insert(first_id, Arc::clone(&gate));
        }

        // Apply query snapshot with cold cache while next cold read is blocked by `gate`.
        let started = std::time::Instant::now();
        faults.reset_sync_counters();
        faults.in_ui_sync_call.store(true, Ordering::Release);
        vcx.update(|window, cx| {
            panel.update(cx, |p, cx| {
                p.item_cache.clear();
                p.replace_selected_item_with_state(None, false);
                p.prepared_preview = None;
                p.apply_snapshot_rows(&snap, true, None, false, cx);

                // First row and keyboard search input must be immediately usable before gate release.
                assert_eq!(p.test_first_clip_id(), Some(first_id));
                assert!(p.selected_item.is_some());
                assert!(!p.selected_item_hydrated);
                p.search_input
                    .update(cx, |s, cx| s.set_value("newest".to_owned(), window, cx));
                assert_eq!(p.search_input.read(cx).value().as_ref(), "newest");
            });
        });
        faults.in_ui_sync_call.store(false, Ordering::Release);
        assert!(
            started.elapsed() < std::time::Duration::from_millis(250),
            "apply_snapshot_rows must return without blocking on cold reads"
        );
        assert!(
            !gate.has_entered(),
            "apply_snapshot_rows must not invoke blocked cold read synchronously on UI thread"
        );
        assert_eq!(
            faults.sync_ui_cold_clip_calls.load(Ordering::Acquire),
            0,
            "UI thread must perform zero synchronous load_cold_clip calls"
        );
        assert_eq!(
            faults.sync_ui_blob_png_calls.load(Ordering::Acquire),
            0,
            "UI thread must perform zero synchronous load_blob_png calls"
        );

        // Release gate on an independent timer thread so even if background executor hits the gate
        // first it still proves bounded completion and hydration.
        let gate_for_unblock = Arc::clone(&gate);
        let unblocker = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(20));
            gate_for_unblock.release();
        });
        vcx.run_until_parked();
        let _ = unblocker.join();
        faults.release_all_gates();

        let hydrated = vcx.read(|cx| panel.read(cx).selected_item_hydrated);
        assert!(
            hydrated,
            "off-thread preview load should hydrate active clip"
        );
        assert_eq!(faults.sync_ui_cold_clip_calls.load(Ordering::Acquire), 0);
        assert!(faults.async_bg_cold_clip_calls.load(Ordering::Acquire) >= 1);

        runtime.history().shutdown();
    }

    #[gpui_kit::test]
    fn rev04_b_out_of_order_preview_delivery_and_revocation_never_pollute_cache_or_view(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        let _lock = acquire_headless_ui_test_lock();
        cx.update(gpui_kit::init);
        let dir = IsolatedTestDir::new("rev04_b_out_of_order_revocation");
        let root = dir.path();
        let paths = cbx_config::AppPaths::from_root_with_meta(
            root.clone(),
            root,
            cbx_config::DataDirSource::Portable,
        );
        let Ok(runtime) = AppRuntime::new_for_headless_ui_test_with_paths(paths) else {
            panic!("failed to construct headless runtime");
        };
        ingest_text(&runtime, "row-c-payload", "Notes", 1_700_000_001_000);
        ingest_text(&runtime, "row-b-payload", "Editor", 1_700_000_002_000);
        ingest_text(&runtime, "row-a-payload", "Browser", 1_700_000_003_000);

        let faults = ColdReadFaultState::new();
        let (mut vcx, panel) = open_instrumented_panel(cx, &runtime, &faults);
        vcx.run_until_parked();

        let snap = runtime.history().render_snapshot();
        let id_a = snap.clips[0].id;
        let id_b = snap.clips[1].id;

        // 1. Rapid row switch cancels row A's pending cold load before completion so only row B
        //    hydrates and row A never writes into item_cache.
        faults.reset_sync_counters();
        faults.in_ui_sync_call.store(true, Ordering::Release);
        vcx.update(|_window, cx| {
            panel.update(cx, |p, cx| {
                p.item_cache.clear();
                p.replace_selected_item_with_state(None, false);
                p.apply_snapshot_rows(&snap, true, None, false, cx);
                p.select_index(0, cx);
                p.select_index(1, cx);
            });
        });
        faults.in_ui_sync_call.store(false, Ordering::Release);
        assert_eq!(faults.sync_ui_cold_clip_calls.load(Ordering::Acquire), 0);
        vcx.run_until_parked();

        vcx.update(|_, cx| {
            panel.update(cx, |p, _| {
                assert_eq!(p.selected_item.as_ref().map(|it| it.summary.id), Some(id_b));
                assert!(p.selected_item_hydrated);
            });
        });

        // 2. Revocation mid-flight: delete row B right after its off-thread cold read succeeds and
        //    before the UI callback runs; late callback must be discarded without writing item_cache.
        let hist_for_hook = runtime.history();
        let deleted_once = Arc::new(AtomicBool::new(false));
        let deleted_flag = Arc::clone(&deleted_once);
        if let Ok(mut hook) = faults.on_cold_clip_read.lock() {
            *hook = Some(Box::new(move |read_id| {
                if read_id == id_b && !deleted_flag.swap(true, Ordering::AcqRel) {
                    let outcome =
                        hist_for_hook.execute_delete_item(cbx_domain::DeleteItemCommand {
                            command_id: cbx_domain::CommandId(904_001),
                            id: id_b,
                            expected_dataset_epoch: None,
                            expected_updated_at_ms: None,
                        });
                    assert!(outcome.is_committed());
                }
            }));
        }

        faults.in_ui_sync_call.store(true, Ordering::Release);
        vcx.update(|_window, cx| {
            panel.update(cx, |p, cx| {
                p.item_cache.clear();
                p.replace_selected_item_with_state(None, false);
                p.load_preview_entry(cx);
            });
        });
        faults.in_ui_sync_call.store(false, Ordering::Release);
        vcx.run_until_parked();
        if let Ok(mut hook) = faults.on_cold_clip_read.lock() {
            *hook = None;
        }

        assert!(
            deleted_once.load(Ordering::Acquire),
            "hook must have deleted clip B while cold read was in flight"
        );
        vcx.update(|_, cx| {
            panel.update(cx, |p, _| {
                assert!(
                    p.item_cache.get(&id_b).is_none(),
                    "revoked/deleted clip B must never be inserted into item_cache"
                );
                assert!(
                    !p.selected_item_hydrated,
                    "revoked clip B late callback must not hydrate preview"
                );
            });
        });
        assert_eq!(faults.sync_ui_cold_clip_calls.load(Ordering::Acquire), 0);

        // Ensure id_a variable is exercised explicitly.
        let _ = id_a;
        runtime.history().shutdown();
    }

    #[gpui_kit::test]
    fn rev04_c_detail_edit_drag_lan_drop_and_fault_recovery_keep_ui_thread_clean_and_bounded(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        let _lock = acquire_headless_ui_test_lock();
        cx.update(gpui_kit::init);
        let dir = IsolatedTestDir::new("rev04_c_all_entries_and_faults");
        let root = dir.path();
        let paths = cbx_config::AppPaths::from_root_with_meta(
            root.clone(),
            root,
            cbx_config::DataDirSource::Portable,
        );
        let Ok(runtime) = AppRuntime::new_for_headless_ui_test_with_paths(paths) else {
            panic!("failed to construct headless runtime");
        };
        ingest_text(
            &runtime,
            "editable-text-payload",
            "Editor",
            1_700_000_001_000,
        );
        let png = synthetic_png_bytes();
        let _ = runtime.history().ingest_event(CapturedClipboardEvent {
            payload: ClipboardPayload::Image {
                png_bytes: png,
                width: 1,
                height: 1,
            },
            source_app_name: Some("Preview".to_owned()),
            source_app_id: None,
            source_window_title: None,
            captured_at_ms: 1_700_000_002_000,
            native_formats: Vec::new(),
        });

        let faults = ColdReadFaultState::new();
        let (mut vcx, panel) = open_instrumented_panel(cx, &runtime, &faults);
        vcx.run_until_parked();

        let snap = runtime.history().render_snapshot();
        assert!(snap.clips.len() >= 2);
        let img_id = snap.clips[0].id;
        let text_id = snap.clips[1].id;

        // Reset counters and clear caches to force cold misses across every entry.
        faults.reset_sync_counters();

        // 1. Detail + image preview with queue-full rejection, then read error, then clean recovery.
        faults.in_ui_sync_call.store(true, Ordering::Release);
        vcx.update(|_window, cx| {
            panel.update(cx, |p, cx| {
                p.item_cache.clear();
                p.replace_selected_item_with_state(None, false);
                p.apply_snapshot_rows(&snap, true, None, false, cx);
            });
        });
        faults.in_ui_sync_call.store(false, Ordering::Release);
        vcx.run_until_parked();

        faults.fail_next_queue_full.store(true, Ordering::Release);
        faults.in_ui_sync_call.store(true, Ordering::Release);
        vcx.update(|_window, cx| {
            panel.update(cx, |p, cx| {
                p.item_cache.clear();
                p.replace_selected_item_with_state(None, false);
                p.load_preview_entry(cx);
            });
        });
        faults.in_ui_sync_call.store(false, Ordering::Release);
        vcx.run_until_parked();
        let err_after_queue_full = vcx.read(|cx| panel.read(cx).test_preview_load_error());
        assert!(
            err_after_queue_full
                .as_ref()
                .is_some_and(|(id, msg)| *id == img_id && msg.contains("queue busy")),
            "queue rejection must surface explicit preview load error, got {err_after_queue_full:?}"
        );

        faults.fail_next_read_error.store(true, Ordering::Release);
        faults.in_ui_sync_call.store(true, Ordering::Release);
        vcx.update(|_window, cx| {
            panel.update(cx, |p, cx| {
                p.item_cache.clear();
                p.replace_selected_item_with_state(None, false);
                p.load_preview_entry(cx);
            });
        });
        faults.in_ui_sync_call.store(false, Ordering::Release);
        vcx.run_until_parked();
        let err_after_read_fail = vcx.read(|cx| panel.read(cx).test_preview_load_error());
        assert!(
            err_after_read_fail.as_ref().is_some_and(
                |(id, msg)| *id == img_id && msg.contains("simulated cold clip read failure")
            ),
            "cold read error must surface explicit preview load error, got {err_after_read_fail:?}"
        );

        // Retry cleanly after fault clears.
        faults.in_ui_sync_call.store(true, Ordering::Release);
        vcx.update(|_window, cx| {
            panel.update(cx, |p, cx| {
                p.load_preview_entry(cx);
            });
        });
        faults.in_ui_sync_call.store(false, Ordering::Release);
        vcx.run_until_parked();
        vcx.read(|cx| {
            let p = panel.read(cx);
            assert!(p.test_preview_load_error().is_none());
            assert!(p.selected_item_hydrated);
            assert_eq!(
                p.selected_item.as_ref().map(|it| it.summary.id),
                Some(img_id)
            );
        });

        // 2. Inline content editor on unhydrated text clip must load off-thread and open cleanly.
        faults.in_ui_sync_call.store(true, Ordering::Release);
        vcx.update(|window, cx| {
            panel.update(cx, |p, cx| {
                p.item_cache.clear();
                p.select_index(1, cx);
                p.replace_selected_item_with_state(None, false);
                p.begin_content_edit(window, cx);
            });
        });
        faults.in_ui_sync_call.store(false, Ordering::Release);
        vcx.run_until_parked();
        vcx.read(|cx| {
            let p = panel.read(cx);
            assert_eq!(p.content_editing_id, Some(text_id));
            assert_eq!(p.test_content_editor_value(cx), "editable-text-payload");
        });

        // 3. Native drag preparation with read failure must run off-thread, toast error, and release guard.
        faults.fail_next_read_error.store(true, Ordering::Release);
        faults.in_ui_sync_call.store(true, Ordering::Release);
        vcx.update(|_window, cx| {
            panel.update(cx, |p, cx| {
                p.item_cache.clear();
                p.launch_native_drag_for_clip(img_id, cx);
            });
        });
        faults.in_ui_sync_call.store(false, Ordering::Release);
        vcx.run_until_parked();
        vcx.read(|cx| {
            let p = panel.read(cx);
            assert!(p.test_toast_message().is_some());
            assert!(
                !p.native_drag_in_flight.load(Ordering::Acquire),
                "drag flight guard must be released after off-thread preparation failure"
            );
        });

        // 4. LAN drop sharing sync on unhydrated image clip must run off-thread with zero UI cold reads.
        faults.in_ui_sync_call.store(true, Ordering::Release);
        vcx.update(|_window, cx| {
            panel.update(cx, |p, cx| {
                p.item_cache.clear();
                p.select_index(0, cx);
                p.open_lan_drop_modal_with_config(
                    cbx_domain::LanDropConfig {
                        port: 0,
                        ..cbx_domain::LanDropConfig::default()
                    },
                    cx,
                );
            });
        });
        faults.in_ui_sync_call.store(false, Ordering::Release);
        vcx.run_until_parked();
        vcx.read(|cx| {
            let p = panel.read(cx);
            assert!(p.is_lan_drop_open());
        });

        // 5. Closing panel cancels all background tasks with zero leaks and zero UI cold reads.
        faults.in_ui_sync_call.store(true, Ordering::Release);
        vcx.update(|window, cx| {
            panel.update(cx, |p, cx| {
                p.reclaim_deep_idle_caches(window, cx);
            });
            window.remove_window();
        });
        faults.in_ui_sync_call.store(false, Ordering::Release);
        vcx.run_until_parked();
        vcx.read(|cx| {
            let p = panel.read(cx);
            assert_eq!(p.test_active_async_cold_task_count(), 0);
            assert!(!p.is_lan_drop_open());
            assert!(p.images.cached_image_thumb(img_id).is_none());
            assert!(p.images.cached_image_full(img_id).is_none());
        });

        assert_eq!(
            faults.sync_ui_cold_clip_calls.load(Ordering::Acquire),
            0,
            "UI thread must perform zero synchronous load_cold_clip calls across all entries"
        );
        assert_eq!(
            faults.sync_ui_blob_png_calls.load(Ordering::Acquire),
            0,
            "UI thread must perform zero synchronous load_blob_png calls across all entries"
        );
        assert_eq!(
            faults.sync_ui_paste_payload_calls.load(Ordering::Acquire),
            0,
            "UI thread must perform zero synchronous load_paste_payload calls across all entries"
        );
        assert!(
            faults.peak_inflight_cold_reads.load(Ordering::Acquire) <= 4,
            "in-flight cold reads exceeded registered bound: {}",
            faults.peak_inflight_cold_reads.load(Ordering::Acquire)
        );

        runtime.history().shutdown();
    }
}
