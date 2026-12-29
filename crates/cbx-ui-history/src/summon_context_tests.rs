//! Headless GPUI tests verifying full-context (`tab`, `group`, `search_query`, `active_app`,
//! `limit`) alignment between instant first-screen projections and confirmed cold queries.

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use cbx_domain::{
        ClipItemId, FilterTab, ForegroundWindowToken, HistoryQueryOutcome as QueryOutcome,
        QueryRequest, ViewFilterState,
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

    use crate::{HistoryPanel, RowEntry};

    struct ControllableCapturePort {
        active_app: Arc<Mutex<Option<String>>>,
        target: Arc<Mutex<Option<ForegroundWindowToken>>>,
    }

    impl CapturePort for ControllableCapturePort {
        fn toggle_pause(&self) -> bool {
            false
        }
        fn is_paused(&self) -> bool {
            false
        }
        fn ignore_next_copy(&self) {}
        fn is_ignore_next_copy_armed(&self) -> bool {
            false
        }
        fn remember_foreground_window(&self) {}
        fn current_foreground_target(&self) -> Option<ForegroundWindowToken> {
            self.target.lock().ok().and_then(|g| *g)
        }
        fn last_foreground_app_name(&self) -> Option<String> {
            self.active_app.lock().ok().and_then(|g| g.clone())
        }
    }

    struct CountingHistoryService {
        inner: Arc<dyn HistoryService>,
        query_count: Arc<AtomicUsize>,
    }

    impl cbx_ipc::host::HistoryQueryPort for CountingHistoryService {
        fn render_snapshot(&self) -> Arc<cbx_domain::HistoryProjection> {
            self.inner.render_snapshot()
        }
        fn first_screen_projection(&self) -> Arc<cbx_domain::FirstScreenProjection> {
            self.inner.first_screen_projection()
        }
        fn sanitize_stale_snapshot(
            &self,
            stale: &Arc<cbx_domain::HistoryProjection>,
        ) -> Arc<cbx_domain::HistoryProjection> {
            self.inner.sanitize_stale_snapshot(stale)
        }
        fn live_epochs(
            &self,
        ) -> (
            cbx_domain::DatasetEpoch,
            cbx_domain::VaultEpoch,
            cbx_domain::PrivacyEpoch,
        ) {
            self.inner.live_epochs()
        }
        fn authorize_clip_access(
            &self,
            id: ClipItemId,
            snap_dataset: cbx_domain::DatasetEpoch,
            snap_privacy: cbx_domain::PrivacyEpoch,
        ) -> bool {
            self.inner
                .authorize_clip_access(id, snap_dataset, snap_privacy)
        }
        fn authorize_vault_access(
            &self,
            id: cbx_domain::VaultEntryId,
            snap_dataset: cbx_domain::DatasetEpoch,
            snap_vault: cbx_domain::VaultEpoch,
        ) -> bool {
            self.inner
                .authorize_vault_access(id, snap_dataset, snap_vault)
        }
        fn execute_query(&self, request: QueryRequest) -> QueryOutcome {
            self.query_count.fetch_add(1, Ordering::AcqRel);
            self.inner.execute_query(request)
        }
        fn set_filter(&self, filter: ViewFilterState) -> Result<(), cbx_domain::ClipboardXError> {
            self.inner.set_filter(filter)
        }
        fn load_cold_clip(
            &self,
            id: ClipItemId,
        ) -> Result<cbx_domain::ClipItem, cbx_domain::ClipboardXError> {
            self.inner.load_cold_clip(id)
        }
        fn load_preview_source(
            &self,
            id: cbx_domain::ClipItemId,
            hash: String,
        ) -> Result<Option<Vec<u8>>, cbx_domain::ClipboardXError> {
            self.inner.load_preview_source(id, hash)
        }
        fn load_blob_png(&self, blob_ref: String) -> Result<Vec<u8>, cbx_domain::ClipboardXError> {
            self.inner.load_blob_png(blob_ref)
        }
        fn locate_clip_timeline_index(
            &self,
            id: ClipItemId,
            tab: FilterTab,
        ) -> Result<Option<usize>, cbx_domain::ClipboardXError> {
            self.inner.locate_clip_timeline_index(id, tab)
        }
        fn query_unprotected_ids_for_filter(
            &self,
            filter: ViewFilterState,
        ) -> Result<Vec<ClipItemId>, cbx_domain::ClipboardXError> {
            self.inner.query_unprotected_ids_for_filter(filter)
        }
    }

    impl cbx_ipc::host::EngineLifecyclePort for CountingHistoryService {
        fn set_ui_visible(&self, visible: bool) {
            self.inner.set_ui_visible(visible)
        }
        fn sync_barrier(&self) -> Result<(), cbx_domain::ClipboardXError> {
            self.inner.sync_barrier()
        }
        fn shutdown(&self) {
            self.inner.shutdown()
        }
    }

    impl cbx_ipc::host::HistoryCommandPort for CountingHistoryService {
        fn load_paste_payload(
            &self,
            id: ClipItemId,
            plain_text_only: bool,
        ) -> Result<cbx_domain::ClipboardPayload, cbx_domain::ClipboardXError> {
            self.inner.load_paste_payload(id, plain_text_only)
        }
        fn ingest_event(
            &self,
            event: cbx_domain::CapturedClipboardEvent,
        ) -> Result<Option<ClipItemId>, cbx_domain::ClipboardXError> {
            self.inner.ingest_event(event)
        }
        fn create_text_item(
            &self,
            text: String,
            alias: String,
            group_id: Option<cbx_domain::GroupId>,
        ) -> Result<ClipItemId, cbx_domain::ClipboardXError> {
            self.inner.create_text_item(text, alias, group_id)
        }
        fn capture_undo_snapshot(
            &self,
            id: ClipItemId,
            max_blob_bytes: usize,
        ) -> Result<Option<cbx_domain::DeletedClipSnapshot>, cbx_domain::ClipboardXError> {
            self.inner.capture_undo_snapshot(id, max_blob_bytes)
        }
        fn execute_delete_item(
            &self,
            cmd: cbx_domain::DeleteItemCommand,
        ) -> cbx_domain::WriteOutcome<cbx_domain::DeleteItemSummary> {
            self.inner.execute_delete_item(cmd)
        }
        fn execute_create_text(
            &self,
            cmd: cbx_domain::CreateTextCommand,
        ) -> cbx_domain::WriteOutcome<ClipItemId> {
            self.inner.execute_create_text(cmd)
        }
        fn execute_update_item_text(
            &self,
            cmd: cbx_domain::UpdateItemTextCommand,
        ) -> cbx_domain::WriteOutcome<ClipItemId> {
            self.inner.execute_update_item_text(cmd)
        }
        fn execute_pin_item(
            &self,
            cmd: cbx_domain::PinItemCommand,
        ) -> cbx_domain::WriteOutcome<Option<i64>> {
            self.inner.execute_pin_item(cmd)
        }
        fn execute_delete_items_batch(
            &self,
            cmd: cbx_domain::BatchDeleteCommand,
        ) -> cbx_domain::WriteOutcome<cbx_domain::BatchDeleteOutcome> {
            self.inner.execute_delete_items_batch(cmd)
        }
        fn execute_restore_deleted_batch(
            &self,
            cmd: cbx_domain::RestoreDeletedBatchCommand,
        ) -> cbx_domain::WriteOutcome<cbx_domain::BatchRestoreOutcome> {
            self.inner.execute_restore_deleted_batch(cmd)
        }
        fn delete_items_batch(
            &self,
            ids: Vec<ClipItemId>,
            undo_budget: Option<cbx_domain::UndoCaptureBudget>,
        ) -> Result<cbx_domain::BatchDeleteOutcome, cbx_domain::ClipboardXError> {
            self.inner.delete_items_batch(ids, undo_budget)
        }
        fn restore_deleted_items_batch(
            &self,
            snapshots: Vec<cbx_domain::DeletedClipSnapshot>,
        ) -> Result<cbx_domain::BatchRestoreOutcome, cbx_domain::ClipboardXError> {
            self.inner.restore_deleted_items_batch(snapshots)
        }
        fn pin_item(&self, id: ClipItemId) -> Result<i64, cbx_domain::ClipboardXError> {
            self.inner.pin_item(id)
        }
        fn unpin_item(&self, id: ClipItemId) -> Result<bool, cbx_domain::ClipboardXError> {
            self.inner.unpin_item(id)
        }
        fn move_pinned_item(
            &self,
            id: ClipItemId,
            direction: cbx_domain::PinMoveDirection,
        ) -> Result<Option<i64>, cbx_domain::ClipboardXError> {
            self.inner.move_pinned_item(id, direction)
        }
        fn move_pinned_to(
            &self,
            id: ClipItemId,
            target_index: usize,
        ) -> Result<Option<i64>, cbx_domain::ClipboardXError> {
            self.inner.move_pinned_to(id, target_index)
        }
        fn toggle_favorite(&self, id: ClipItemId) -> Result<bool, cbx_domain::ClipboardXError> {
            self.inner.toggle_favorite(id)
        }
        fn update_alias(
            &self,
            id: ClipItemId,
            alias: String,
        ) -> Result<(), cbx_domain::ClipboardXError> {
            self.inner.update_alias(id, alias)
        }
        fn set_derived_text(
            &self,
            id: ClipItemId,
            derived_text: Option<String>,
        ) -> Result<(), cbx_domain::ClipboardXError> {
            self.inner.set_derived_text(id, derived_text)
        }
        fn add_item_tag(
            &self,
            id: ClipItemId,
            tag: String,
        ) -> Result<Vec<String>, cbx_domain::ClipboardXError> {
            self.inner.add_item_tag(id, tag)
        }
        fn add_item_tags(
            &self,
            id: ClipItemId,
            tags: Vec<String>,
        ) -> Result<Vec<String>, cbx_domain::ClipboardXError> {
            self.inner.add_item_tags(id, tags)
        }
        fn remove_item_tag(
            &self,
            id: ClipItemId,
            tag: String,
        ) -> Result<Vec<String>, cbx_domain::ClipboardXError> {
            self.inner.remove_item_tag(id, tag)
        }
        fn create_group(
            &self,
            name: String,
        ) -> Result<cbx_domain::GroupId, cbx_domain::ClipboardXError> {
            self.inner.create_group(name)
        }
        fn rename_group(
            &self,
            id: cbx_domain::GroupId,
            new_name: String,
        ) -> Result<String, cbx_domain::ClipboardXError> {
            self.inner.rename_group(id, new_name)
        }
        fn delete_group(&self, id: cbx_domain::GroupId) -> Result<(), cbx_domain::ClipboardXError> {
            self.inner.delete_group(id)
        }
        fn assign_group(
            &self,
            item_id: ClipItemId,
            group_id: Option<cbx_domain::GroupId>,
        ) -> Result<(), cbx_domain::ClipboardXError> {
            self.inner.assign_group(item_id, group_id)
        }
        fn assign_group_batch(
            &self,
            ids: Vec<ClipItemId>,
            group_id: Option<cbx_domain::GroupId>,
        ) -> Result<usize, cbx_domain::ClipboardXError> {
            self.inner.assign_group_batch(ids, group_id)
        }
    }

    impl cbx_ipc::host::VaultDataPort for CountingHistoryService {
        fn load_vault_secret(
            &self,
            id: cbx_domain::VaultEntryId,
            epochs: (cbx_domain::DatasetEpoch, cbx_domain::VaultEpoch),
        ) -> Result<cbx_domain::VaultSecretDetail, cbx_domain::ClipboardXError> {
            self.inner.load_vault_secret(id, epochs)
        }
        fn load_vault_secret_passive(
            &self,
            id: cbx_domain::VaultEntryId,
            epochs: (cbx_domain::DatasetEpoch, cbx_domain::VaultEpoch),
        ) -> Result<cbx_domain::VaultSecretDetail, cbx_domain::ClipboardXError> {
            self.inner.load_vault_secret_passive(id, epochs)
        }
        fn init_vault_with_passphrase(
            &self,
            passphrase: &[u8],
            cache_trusted: bool,
        ) -> Result<(), cbx_domain::ClipboardXError> {
            self.inner
                .init_vault_with_passphrase(passphrase, cache_trusted)
        }
        fn enable_vault_trusted_while_unlocked(&self) -> Result<(), cbx_domain::ClipboardXError> {
            self.inner.enable_vault_trusted_while_unlocked()
        }
        fn execute_create_vault_entry(
            &self,
            cmd: cbx_domain::CreateVaultEntryCommand,
        ) -> cbx_domain::WriteOutcome<cbx_domain::VaultEntryId> {
            self.inner.execute_create_vault_entry(cmd)
        }
        fn execute_update_vault_entry(
            &self,
            cmd: cbx_domain::UpdateVaultEntryCommand,
        ) -> cbx_domain::WriteOutcome<()> {
            self.inner.execute_update_vault_entry(cmd)
        }
        fn execute_delete_vault_entry(
            &self,
            cmd: cbx_domain::DeleteVaultEntryCommand,
        ) -> cbx_domain::WriteOutcome<()> {
            self.inner.execute_delete_vault_entry(cmd)
        }
        fn create_vault_entry(
            &self,
            draft: cbx_domain::VaultEntryDraft,
        ) -> Result<cbx_domain::VaultEntryId, cbx_domain::ClipboardXError> {
            self.inner.create_vault_entry(draft)
        }
        fn update_vault_entry(
            &self,
            id: cbx_domain::VaultEntryId,
            draft: cbx_domain::VaultEntryDraft,
        ) -> Result<(), cbx_domain::ClipboardXError> {
            self.inner.update_vault_entry(id, draft)
        }
        fn delete_vault_entry(
            &self,
            id: cbx_domain::VaultEntryId,
        ) -> Result<(), cbx_domain::ClipboardXError> {
            self.inner.delete_vault_entry(id)
        }
        fn toggle_vault_auto_submit(
            &self,
            id: cbx_domain::VaultEntryId,
            epochs: (cbx_domain::DatasetEpoch, cbx_domain::VaultEpoch),
        ) -> Result<bool, cbx_domain::ClipboardXError> {
            self.inner.toggle_vault_auto_submit(id, epochs)
        }
        fn clear_vault_trusted_cache(&self) -> Result<(), cbx_domain::ClipboardXError> {
            self.inner.clear_vault_trusted_cache()
        }
    }

    impl cbx_ipc::host::HistoryMaintenancePort for CountingHistoryService {
        fn maintenance_status(&self) -> cbx_ipc::host::HistoryMaintenanceStatus {
            self.inner.maintenance_status()
        }
        fn rebuild_projections(
            &self,
        ) -> Result<cbx_domain::ProjectionRevision, cbx_domain::ClipboardXError> {
            self.inner.rebuild_projections()
        }
        fn apply_vault_passphrase_change(
            &self,
            plan: cbx_domain::VaultPassphraseChangePlan,
            current: &[u8],
            next: &[u8],
        ) -> Result<(), cbx_domain::VaultFailureKind> {
            self.inner
                .apply_vault_passphrase_change(plan, current, next)
        }
        fn export_cbx(
            &self,
            path: &std::path::Path,
            passphrase: Option<&[u8]>,
        ) -> Result<cbx_domain::CbxExportStats, cbx_domain::ClipboardXError> {
            self.inner.export_cbx(path, passphrase)
        }
        fn import_cbx(
            &self,
            path: &std::path::Path,
            passphrase: Option<&[u8]>,
        ) -> Result<
            (
                cbx_domain::CbxImportStats,
                Option<cbx_domain::PortablePreferences>,
            ),
            cbx_domain::ClipboardXError,
        > {
            self.inner.import_cbx(path, passphrase)
        }
        fn begin_ditto_import(
            &self,
            path: &std::path::Path,
        ) -> Result<Box<dyn cbx_domain::DittoImportRun>, cbx_domain::ClipboardXError> {
            self.inner.begin_ditto_import(path)
        }
        fn prune_retention(&self) -> Result<usize, cbx_domain::ClipboardXError> {
            self.inner.prune_retention()
        }
        fn reclaim_disk_space(
            &self,
        ) -> Result<cbx_domain::DiskReclaimOutcome, cbx_domain::ClipboardXError> {
            self.inner.reclaim_disk_space()
        }
        fn clear_unprotected(&self) -> Result<usize, cbx_domain::ClipboardXError> {
            self.inner.clear_unprotected()
        }
        fn restore_all_pending_eviction(&self) -> Result<usize, cbx_domain::ClipboardXError> {
            self.inner.restore_all_pending_eviction()
        }
        fn purge_pending_eviction_now(&self) -> Result<usize, cbx_domain::ClipboardXError> {
            self.inner.purge_pending_eviction_now()
        }
    }

    struct ContextHostPorts {
        runtime: Rc<AppRuntime>,
        capture: ControllableCapturePort,
        history: Arc<dyn HistoryService>,
    }

    impl HostPorts for ContextHostPorts {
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
            &self.capture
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

    fn clip_ids_in_panel(panel: &HistoryPanel) -> Vec<ClipItemId> {
        panel
            .rows
            .iter()
            .filter_map(|r| match r {
                RowEntry::Clip(s) => Some(s.id),
                RowEntry::Vault(_) => None,
            })
            .collect()
    }

    fn open_context_panel(
        cx: &mut gpui_kit::TestAppContext,
        runtime: &Rc<AppRuntime>,
        active_app: &Arc<Mutex<Option<String>>>,
        query_count: &Arc<AtomicUsize>,
    ) -> (VisualTestContext, Entity<HistoryPanel>) {
        let history: Arc<dyn HistoryService> = Arc::new(CountingHistoryService {
            inner: runtime.history(),
            query_count: Arc::clone(query_count),
        });
        let ports: Rc<dyn HostPorts> = Rc::new(ContextHostPorts {
            runtime: runtime.clone(),
            capture: ControllableCapturePort {
                active_app: Arc::clone(active_app),
                target: Arc::new(Mutex::new(None)),
            },
            history: Arc::clone(&history),
        });
        let slot: Rc<RefCell<Option<Entity<HistoryPanel>>>> = Rc::new(RefCell::new(None));
        let capture = Rc::clone(&slot);
        let handle = cx.open_window(size(px(860.0), px(560.0)), move |window, cx| {
            let panel = cx.new(|cx| {
                let host = cbx_client::Host::new(Rc::clone(&ports));
                HistoryPanel::new(
                    crate::ports::test_ports_from_host(&host),
                    Rc::new(ImageRegistry::new(
                        Arc::clone(&history) as Arc<dyn cbx_ipc::host::HistoryQueryPort>,
                        ports.desktop(),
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

    fn cold_query_ids_and_total(
        runtime: &AppRuntime,
        filter: ViewFilterState,
    ) -> (Vec<ClipItemId>, u64) {
        match runtime.history().execute_query(QueryRequest {
            view_id: cbx_domain::ViewInstanceId(999),
            query_gen: cbx_domain::QueryGeneration(1),
            filter,
            expected_dataset_epoch: None,
            expected_privacy_epoch: None,
            expected_vault_epoch: None,
        }) {
            QueryOutcome::Applied(snap) => (
                snap.clips.iter().map(|c| c.id).collect(),
                snap.total_clip_count,
            ),
            other => panic!("unexpected cold query outcome: {other:?}"),
        }
    }

    #[gpui_kit::test]
    fn rev05_a_source_app_change_requires_full_context_recheck_and_converges_to_app_b_ranking(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        let _lock = acquire_headless_ui_test_lock();
        cx.update(gpui_kit::init);
        let dir = IsolatedTestDir::new("rev05_a_source_app");
        let root = dir.path();
        let paths = cbx_config::AppPaths::from_root_with_meta(
            root.clone(),
            root,
            cbx_config::DataDirSource::Portable,
        );
        let Ok(runtime) = AppRuntime::new_for_headless_ui_test_with_paths(paths) else {
            panic!("failed to construct headless runtime");
        };
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(1_700_000_000_000);
        ingest_text(&runtime, "deploy script beta", "AppBeta", now_ms - 10_000);
        ingest_text(&runtime, "deploy script alpha", "AppAlpha", now_ms - 10_000);

        let active_app = Arc::new(Mutex::new(Some("AppAlpha".to_owned())));
        let query_count = Arc::new(AtomicUsize::new(0));
        let (mut vcx, panel) = open_context_panel(cx, &runtime, &active_app, &query_count);
        vcx.run_until_parked();

        // Search "deploy" under AppAlpha -> AppAlpha clip ranks first.
        vcx.update(|_, cx| {
            panel.update(cx, |p, cx| {
                p.test_set_search_query("deploy", cx);
            });
        });
        vcx.run_until_parked();
        let ids_alpha = vcx.read(|cx| clip_ids_in_panel(panel.read(cx)));
        assert_eq!(ids_alpha.len(), 2);

        let (expected_beta_ids, expected_beta_total) = cold_query_ids_and_total(
            &runtime,
            ViewFilterState {
                active_tab: FilterTab::All,
                active_group_id: None,
                search_query: "deploy".to_owned(),
                active_app: Some("AppBeta".to_owned()),
                limit: 120,
            },
        );
        assert_ne!(
            ids_alpha, expected_beta_ids,
            "corpus must rank differently under AppAlpha vs AppBeta"
        );

        // Restore engine snapshot to AppAlpha (full page filled), then switch foreground app to
        // AppBeta and summon again with unchanged tab/group/query.
        let _ = cold_query_ids_and_total(
            &runtime,
            ViewFilterState {
                active_tab: FilterTab::All,
                active_group_id: None,
                search_query: "deploy".to_owned(),
                active_app: Some("AppAlpha".to_owned()),
                limit: 120,
            },
        );
        if let Ok(mut app) = active_app.lock() {
            *app = Some("AppBeta".to_owned());
        }
        query_count.store(0, Ordering::Release);

        vcx.update(|_, cx| {
            panel.update(cx, |p, cx| {
                p.apply_nonblocking_summon_projection(cx, true);
                assert!(
                    !p.is_query_settled_for_activation(),
                    "AppAlpha snapshot must NOT be settled/activatable as confirmed AppBeta result"
                );
            });
        });
        vcx.run_until_parked();

        vcx.read(|cx| {
            let p = panel.read(cx);
            assert!(p.is_query_settled_for_activation());
            assert_eq!(clip_ids_in_panel(p), expected_beta_ids);
            assert_eq!(p.total_count, expected_beta_total);
        });
        assert!(
            query_count.load(Ordering::Acquire) >= 1,
            "source app change must dispatch a full-context cold query"
        );
        runtime.history().shutdown();
    }

    #[gpui_kit::test]
    fn rev05_b_limit_expansion_and_shrinking_cover_full_page_underfilled_and_empty_store(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        let _lock = acquire_headless_ui_test_lock();
        cx.update(gpui_kit::init);

        // Part 1: Non-empty corpus with 80 items (well above the 15-row infinite-scroll prefetch
        // threshold); test limit=40 (old page exactly full) -> limit=100 (total < new limit) ->
        // limit=35 (shrink below previous page) -> limit=80 (exact total).
        let dir = IsolatedTestDir::new("rev05_b_limit_nonempty");
        let root = dir.path();
        let paths = cbx_config::AppPaths::from_root_with_meta(
            root.clone(),
            root,
            cbx_config::DataDirSource::Portable,
        );
        let Ok(runtime) = AppRuntime::new_for_headless_ui_test_with_paths(paths) else {
            panic!("failed to construct headless runtime");
        };
        for i in 1..=80_i64 {
            ingest_text(
                &runtime,
                &format!("limit-item-{i}"),
                "Editor",
                1_700_000_000_000 + i * 1_000,
            );
        }

        let active_app = Arc::new(Mutex::new(Some("Editor".to_owned())));
        let query_count = Arc::new(AtomicUsize::new(0));
        let (mut vcx, panel) = open_context_panel(cx, &runtime, &active_app, &query_count);
        vcx.run_until_parked();

        for target_limit in [40_usize, 100_usize, 35_usize, 80_usize] {
            query_count.store(0, Ordering::Release);
            vcx.update(|_, cx| {
                panel.update(cx, |p, cx| {
                    p.fetch_limit = target_limit;
                    p.apply_nonblocking_summon_projection(cx, false);
                });
            });
            vcx.run_until_parked();

            let (expected_ids, expected_total) = cold_query_ids_and_total(
                &runtime,
                ViewFilterState {
                    active_tab: FilterTab::All,
                    active_group_id: None,
                    search_query: String::new(),
                    active_app: Some("Editor".to_owned()),
                    limit: target_limit,
                },
            );
            vcx.read(|cx| {
                let p = panel.read(cx);
                assert!(p.is_query_settled_for_activation());
                assert_eq!(clip_ids_in_panel(p), expected_ids);
                assert_eq!(p.total_count, expected_total);
                assert_eq!(p.rows.len(), expected_ids.len());
            });
            assert!(
                query_count.load(Ordering::Acquire) >= 1,
                "changing limit to {target_limit} must verify against full-context cold query"
            );
        }
        runtime.history().shutdown();

        // Part 2: Empty store with limit shrinking and expanding must also re-verify cleanly.
        let empty_dir = IsolatedTestDir::new("rev05_b_limit_empty");
        let empty_root = empty_dir.path();
        let empty_paths = cbx_config::AppPaths::from_root_with_meta(
            empty_root.clone(),
            empty_root,
            cbx_config::DataDirSource::Portable,
        );
        let Ok(empty_rt) = AppRuntime::new_for_headless_ui_test_with_paths(empty_paths) else {
            panic!("failed to construct empty headless runtime");
        };
        let empty_app = Arc::new(Mutex::new(Some("Editor".to_owned())));
        let empty_queries = Arc::new(AtomicUsize::new(0));
        let (mut empty_vcx, empty_panel) =
            open_context_panel(cx, &empty_rt, &empty_app, &empty_queries);
        empty_vcx.run_until_parked();

        for target_limit in [10_usize, 50_usize, 5_usize] {
            empty_queries.store(0, Ordering::Release);
            empty_vcx.update(|_, cx| {
                empty_panel.update(cx, |p, cx| {
                    p.fetch_limit = target_limit;
                    p.apply_nonblocking_summon_projection(cx, true);
                });
            });
            empty_vcx.run_until_parked();
            empty_vcx.read(|cx| {
                let p = empty_panel.read(cx);
                assert!(p.is_query_settled_for_activation());
                assert!(p.rows.is_empty());
                assert_eq!(p.total_count, 0);
            });
            assert!(
                empty_queries.load(Ordering::Acquire) >= 1,
                "empty store limit change to {target_limit} must not skip full-context check"
            );
        }
        empty_rt.history().shutdown();
    }

    #[gpui_kit::test]
    fn rev05_c_out_of_order_source_app_delivery_rejected_and_exact_match_avoids_query_storm(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        let _lock = acquire_headless_ui_test_lock();
        cx.update(gpui_kit::init);
        let dir = IsolatedTestDir::new("rev05_c_reopen_and_exact_match");
        let root = dir.path();
        let paths = cbx_config::AppPaths::from_root_with_meta(
            root.clone(),
            root,
            cbx_config::DataDirSource::Portable,
        );
        let Ok(runtime) = AppRuntime::new_for_headless_ui_test_with_paths(paths) else {
            panic!("failed to construct headless runtime");
        };
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(1_700_000_000_000);
        ingest_text(
            &runtime,
            "release checklist beta",
            "AppBeta",
            now_ms - 10_000,
        );
        ingest_text(
            &runtime,
            "release checklist alpha",
            "AppAlpha",
            now_ms - 10_000,
        );

        let active_app = Arc::new(Mutex::new(Some("AppAlpha".to_owned())));
        let query_count = Arc::new(AtomicUsize::new(0));
        let (mut vcx, panel) = open_context_panel(cx, &runtime, &active_app, &query_count);
        vcx.run_until_parked();

        // Precompute snapshots for AppAlpha and AppBeta.
        let alpha_outcome = runtime.history().execute_query(QueryRequest {
            view_id: cbx_domain::ViewInstanceId(501),
            query_gen: cbx_domain::QueryGeneration(1),
            filter: ViewFilterState {
                active_tab: FilterTab::All,
                active_group_id: None,
                search_query: "release".to_owned(),
                active_app: Some("AppAlpha".to_owned()),
                limit: 120,
            },
            expected_dataset_epoch: None,
            expected_privacy_epoch: None,
            expected_vault_epoch: None,
        });
        let beta_outcome = runtime.history().execute_query(QueryRequest {
            view_id: cbx_domain::ViewInstanceId(502),
            query_gen: cbx_domain::QueryGeneration(2),
            filter: ViewFilterState {
                active_tab: FilterTab::All,
                active_group_id: None,
                search_query: "release".to_owned(),
                active_app: Some("AppBeta".to_owned()),
                limit: 120,
            },
            expected_dataset_epoch: None,
            expected_privacy_epoch: None,
            expected_vault_epoch: None,
        });
        let QueryOutcome::Applied(beta_snap) = beta_outcome else {
            panic!("expected beta snapshot");
        };
        let expected_beta_ids: Vec<ClipItemId> = beta_snap.clips.iter().map(|c| c.id).collect();

        // 1. Start query under AppAlpha, then re-summon under AppBeta before AppAlpha completes,
        //    and deliver AppAlpha's stale outcome out of order; panel must converge to AppBeta.
        vcx.update(|_, cx| {
            panel.update(cx, |p, cx| {
                p.search_query = "release".to_owned();
                p.fetch_limit = 120;
                p.schedule_single_flight_query(cx, true, None, false);
            });
        });
        if let Ok(mut app) = active_app.lock() {
            *app = Some("AppBeta".to_owned());
        }
        vcx.update(|_, cx| {
            panel.update(cx, |p, cx| {
                p.apply_nonblocking_summon_projection(cx, true);
                // Deliver stale AppAlpha response out-of-order with an older generation.
                p.finish_query_dispatch(
                    cbx_domain::QueryGeneration(1),
                    alpha_outcome,
                    true,
                    None,
                    false,
                    cx,
                );
            });
        });
        vcx.run_until_parked();

        vcx.read(|cx| {
            let p = panel.read(cx);
            assert!(p.is_query_settled_for_activation());
            assert_eq!(clip_ids_in_panel(p), expected_beta_ids);
        });

        // 2. Exact full-context match: re-summoning under identical tab/group/query/active_app/limit
        //    must render immediately as settled with ZERO duplicate engine queries.
        query_count.store(0, Ordering::Release);
        vcx.update(|_, cx| {
            panel.update(cx, |p, cx| {
                p.apply_nonblocking_summon_projection(cx, true);
                assert!(p.is_query_settled_for_activation());
                assert_eq!(clip_ids_in_panel(p), expected_beta_ids);
            });
        });
        vcx.run_until_parked();
        assert_eq!(
            query_count.load(Ordering::Acquire),
            0,
            "exact full-context snapshot match must not trigger duplicate query storm"
        );

        runtime.history().shutdown();
    }
}
