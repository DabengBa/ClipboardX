//! Adapter exposing [`AppRuntime`] through the typed host ports in [`cbx_ipc::host`], so UI
//! crates call capabilities through narrow traits instead of runtime internals.
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use super::AppRuntime;
use cbx_config::{AppPaths, DataDirSource, PlannedStorageSwitch};
use cbx_domain::{
    AppConfig, AppPasteRule, AutofillAction, BatchDeleteOutcome, BatchRestoreOutcome,
    CapturedClipboardEvent, CbxExportStats, CbxImportStats, ClipItem, ClipItemId, ClipboardPayload,
    ClipboardXError, CompanionBridgeInstallReport, DeletedClipSnapshot, DiskReclaimOutcome,
    DittoImportRun, FilterTab, ForegroundWindowToken, GroupId, HistoryProjection,
    HotkeyCaptureSubscription, InstalledOcrPlugin, LanDropConfig, LanSharedClip,
    NativeDragBadgeVisual, NativeDragData, NativeDragOutcome, OsKind, PinMoveDirection,
    PlatformCapabilities, PlatformError, PortablePreferences, QuickPasteHotkeyPrefix,
    QuickPasteTargetOverride, ScreenPixelGrid, ScreenPoint, ScreenRect, SelfUpdateStrategy,
    SoundCue, StorageError, SyncDirection, SyncRunReport, UndoCaptureBudget, UpdateReleaseInfo,
    VaultEntryDraft, VaultEntryId, VaultFailureKind, VaultPassphraseChangePlan, VaultSecretDetail,
    ViewFilterState, WebDavSyncStatusRecord,
};
use cbx_engine::{CoreEngineActor, SnapshotReadHandle, WebDavSyncOptions};
use cbx_sync::{LanDropServer, LanReceivedItem};
use zeroize::Zeroizing;

use super::SyncCredentialsStore;
use cbx_ipc::host::{
    CapturePort, ConfigPort, DataPort, DesktopPort, EngineLifecyclePort, HistoryCommandPort,
    HistoryMaintenancePort, HistoryMaintenanceStatus, HistoryQueryPort, HistoryService, HostPorts,
    HotkeyPort, HotkeySlot, LanDropSession, LoadedSyncCredentials, ModalDialogGuard,
    OcrDownloadStatus, OcrPluginInstaller, OcrPort, PastePort, PreviewConfigPort, PreviewCopyPort,
    ShellPort, StorageBreakdown, SyncPort, SyncRunFailure, SyncService, ToastPort,
    UiEvent as HostUiEvent, UpdatePort, UpdateStatus, VaultDataPort, VaultSessionPort,
    WebDavSyncRequest, WebDavSyncUiSnapshot,
};
use cbx_ocr::OcrPluginManager;
use cbx_platform::PlatformBundle;
use cbx_shell_fsm::{PasteQueueSnapshot, QueueAdvanceOutcome};

impl AppRuntime {
    /// Update port.
    pub fn updates(&self) -> &dyn UpdatePort {
        self
    }

    /// History service: blocking engine operations plus the render snapshot, safe to move into
    /// background jobs.
    pub fn history(&self) -> Arc<dyn HistoryService> {
        Arc::new(EngineHistory {
            engine: self.engine.clone(),
            snapshot: self.snapshot.clone(),
        })
    }

    /// Configuration port.
    pub fn config(&self) -> &dyn ConfigPort {
        self
    }

    /// Capture state port.
    pub fn capture(&self) -> &dyn CapturePort {
        self
    }

    /// Paste and paste-queue port.
    pub fn paste(&self) -> &dyn PastePort {
        self
    }

    /// Sync and LAN quick-drop port.
    pub fn sync(&self) -> &dyn SyncPort {
        self
    }

    /// Shortcut port.
    pub fn hotkeys(&self) -> &dyn HotkeyPort {
        self
    }

    /// Data directory and storage port.
    pub fn data(&self) -> &dyn DataPort {
        self
    }

    /// Vault session port.
    pub fn vault(&self) -> &dyn VaultSessionPort {
        self
    }

    /// Shell services port (UI events, toasts, modal state, lifecycle, capabilities).
    pub fn shell(&self) -> &dyn ShellPort {
        self
    }

    /// Desktop integration port, safe to move into background jobs.
    pub fn desktop(&self) -> Arc<dyn DesktopPort> {
        Arc::new(PlatformDesktop(Arc::clone(&self.platform)))
    }

    /// OCR port.
    pub fn ocr(&self) -> &dyn OcrPort {
        self
    }
}

impl UpdatePort for AppRuntime {
    fn update_status(&self) -> UpdateStatus {
        AppRuntime::update_status(self).to_public()
    }
    fn has_ready_update(&self) -> bool {
        AppRuntime::has_ready_update(self)
    }
    fn is_update_banner_dismissed(&self) -> bool {
        AppRuntime::is_update_banner_dismissed(self)
    }
    fn self_update_strategy(&self) -> SelfUpdateStrategy {
        AppRuntime::self_update_strategy(self)
    }
    fn check_updates_manual(&self) {
        AppRuntime::check_updates_manual(self);
    }
    fn download_update_async(&self, info: UpdateReleaseInfo) {
        AppRuntime::download_update_async(self, info);
    }
    fn apply_staged_update_and_handoff(&self) -> Result<bool, ClipboardXError> {
        AppRuntime::apply_staged_update_and_handoff(self)
    }
    fn ignore_update_version(&self, version: &str) {
        AppRuntime::ignore_update_version(self, version);
    }
    fn open_external_release_page(&self, release_url: &str) -> bool {
        AppRuntime::open_external_release_page(self, release_url)
    }
}

/// Background-safe plugin installer backed by the shared plugin manager.
struct RuntimeOcrInstaller(OcrPluginManager);

impl OcrPluginInstaller for RuntimeOcrInstaller {
    fn install_from_local_zip(
        &self,
        zip_path: &Path,
    ) -> Result<InstalledOcrPlugin, ClipboardXError> {
        self.0
            .install_from_local_zip(zip_path, None)
            .map_err(ClipboardXError::from)
    }
    fn verify_integrity(&self, plugin: &InstalledOcrPlugin) -> Result<String, String> {
        cbx_ocr::verify_installed_plugin_integrity(plugin).map_err(|err| err.to_string())
    }
}

impl OcrPort for AppRuntime {
    fn list_ocr_plugins(&self) -> Vec<InstalledOcrPlugin> {
        AppRuntime::list_ocr_plugins(self)
    }
    fn ocr_plugin_installer(&self) -> Arc<dyn OcrPluginInstaller> {
        Arc::new(RuntimeOcrInstaller(self.ocr_plugins.clone()))
    }
    fn begin_ocr_plugin_change(&self) {
        AppRuntime::begin_ocr_plugin_change(self);
    }
    fn finish_ocr_plugin_install(
        &self,
        install_res: Result<InstalledOcrPlugin, ClipboardXError>,
    ) -> Result<InstalledOcrPlugin, ClipboardXError> {
        AppRuntime::finish_ocr_plugin_install(self, install_res)
    }
    fn uninstall_ocr_plugin(&self, plugin_id: &str) -> Result<(), ClipboardXError> {
        AppRuntime::uninstall_ocr_plugin(self, plugin_id)
    }
    fn ocr_download_status(&self) -> OcrDownloadStatus {
        AppRuntime::ocr_download_status(self)
    }
    fn clear_ocr_download_error(&self) {
        AppRuntime::clear_ocr_download_error(self);
    }
    fn download_rapidocr_async(&self) {
        AppRuntime::download_rapidocr_async(self);
    }
    fn supports_automatic_rapidocr_download(&self) -> bool {
        AppRuntime::supports_automatic_rapidocr_download(self)
    }
    fn native_ocr_available(&self) -> bool {
        AppRuntime::native_ocr_available(self)
    }
    fn native_ocr_short_name(&self) -> &'static str {
        AppRuntime::native_ocr_short_name(self)
    }
    fn active_ocr_short_name(&self) -> String {
        AppRuntime::active_ocr_short_name(self)
    }
    fn has_available_ocr_engine(&self) -> bool {
        AppRuntime::has_available_ocr_engine(self)
    }
    fn is_ocr_running(&self, id: ClipItemId) -> bool {
        AppRuntime::is_ocr_running(self, id)
    }
    fn has_in_flight_ocr(&self) -> bool {
        AppRuntime::has_in_flight_ocr(self)
    }
    fn trigger_ocr_now(&self, id: ClipItemId) {
        AppRuntime::trigger_ocr_now(self, id);
    }
}

/// History service backed by the single-writer engine actor.
struct EngineHistory {
    engine: CoreEngineActor,
    snapshot: SnapshotReadHandle,
}

impl HistoryQueryPort for EngineHistory {
    fn render_snapshot(&self) -> Arc<HistoryProjection> {
        self.snapshot.load_history_projection()
    }
    fn first_screen_projection(&self) -> Arc<cbx_domain::FirstScreenProjection> {
        self.snapshot.load_first_screen()
    }
    fn sanitize_stale_snapshot(&self, stale: &Arc<HistoryProjection>) -> Arc<HistoryProjection> {
        self.snapshot.sanitize_history_projection(stale)
    }
    fn live_epochs(
        &self,
    ) -> (
        cbx_domain::DatasetEpoch,
        cbx_domain::VaultEpoch,
        cbx_domain::PrivacyEpoch,
    ) {
        self.snapshot.live_epochs()
    }
    fn authorize_clip_access(
        &self,
        id: ClipItemId,
        snap_dataset: cbx_domain::DatasetEpoch,
        snap_privacy: cbx_domain::PrivacyEpoch,
    ) -> bool {
        self.snapshot
            .authorize_clip_access(id, snap_dataset, snap_privacy)
    }
    fn authorize_vault_access(
        &self,
        id: VaultEntryId,
        snap_dataset: cbx_domain::DatasetEpoch,
        snap_vault: cbx_domain::VaultEpoch,
    ) -> bool {
        self.snapshot
            .authorize_vault_access(id, snap_dataset, snap_vault)
    }
    fn execute_query(&self, request: cbx_domain::QueryRequest) -> cbx_domain::HistoryQueryOutcome {
        self.engine.execute_query(request).into_history_projection()
    }
    fn set_filter(&self, filter: ViewFilterState) -> Result<(), ClipboardXError> {
        self.engine.set_filter(filter)
    }
    fn load_cold_clip(&self, id: ClipItemId) -> Result<ClipItem, ClipboardXError> {
        self.engine.load_cold_clip(id)
    }
    fn load_blob_png(&self, blob_ref: String) -> Result<Vec<u8>, ClipboardXError> {
        self.engine.load_blob_png(blob_ref)
    }
    fn locate_clip_timeline_index(
        &self,
        id: ClipItemId,
        tab: FilterTab,
    ) -> Result<Option<usize>, ClipboardXError> {
        self.engine.locate_clip_timeline_index(id, tab)
    }
    fn query_unprotected_ids_for_filter(
        &self,
        filter: ViewFilterState,
    ) -> Result<Vec<ClipItemId>, ClipboardXError> {
        self.engine.query_unprotected_ids_for_filter(filter)
    }
}

impl EngineLifecyclePort for EngineHistory {
    fn set_ui_visible(&self, visible: bool) {
        self.engine.set_ui_visible(visible);
    }
    fn sync_barrier(&self) -> Result<(), ClipboardXError> {
        self.engine.sync_barrier()
    }
    fn shutdown(&self) {
        self.engine.shutdown();
    }
}

impl HistoryCommandPort for EngineHistory {
    fn load_paste_payload(
        &self,
        id: ClipItemId,
        plain_text_only: bool,
    ) -> Result<ClipboardPayload, ClipboardXError> {
        self.engine.load_paste_payload(id, plain_text_only)
    }
    fn ingest_event(
        &self,
        event: CapturedClipboardEvent,
    ) -> Result<Option<ClipItemId>, ClipboardXError> {
        self.engine.ingest_event(event)
    }
    fn create_text_item(
        &self,
        text: String,
        alias: String,
        group_id: Option<GroupId>,
    ) -> Result<ClipItemId, ClipboardXError> {
        self.engine.create_text_item(text, alias, group_id)
    }
    fn capture_undo_snapshot(
        &self,
        id: ClipItemId,
        max_blob_bytes: usize,
    ) -> Result<Option<DeletedClipSnapshot>, ClipboardXError> {
        self.engine.capture_undo_snapshot(id, max_blob_bytes)
    }
    fn execute_delete_item(
        &self,
        cmd: cbx_domain::DeleteItemCommand,
    ) -> cbx_domain::WriteOutcome<cbx_domain::DeleteItemSummary> {
        self.engine.execute_delete_item(cmd)
    }
    fn execute_create_text(
        &self,
        cmd: cbx_domain::CreateTextCommand,
    ) -> cbx_domain::WriteOutcome<ClipItemId> {
        self.engine.execute_create_text(cmd)
    }
    fn execute_update_item_text(
        &self,
        cmd: cbx_domain::UpdateItemTextCommand,
    ) -> cbx_domain::WriteOutcome<ClipItemId> {
        self.engine.execute_update_item_text(cmd)
    }
    fn execute_pin_item(
        &self,
        cmd: cbx_domain::PinItemCommand,
    ) -> cbx_domain::WriteOutcome<Option<i64>> {
        self.engine.execute_pin_item(cmd)
    }
    fn execute_delete_items_batch(
        &self,
        cmd: cbx_domain::BatchDeleteCommand,
    ) -> cbx_domain::WriteOutcome<BatchDeleteOutcome> {
        self.engine.execute_delete_items_batch(cmd)
    }
    fn execute_restore_deleted_batch(
        &self,
        cmd: cbx_domain::RestoreDeletedBatchCommand,
    ) -> cbx_domain::WriteOutcome<BatchRestoreOutcome> {
        self.engine.execute_restore_deleted_batch(cmd)
    }
    fn delete_items_batch(
        &self,
        ids: Vec<ClipItemId>,
        undo_budget: Option<UndoCaptureBudget>,
    ) -> Result<BatchDeleteOutcome, ClipboardXError> {
        self.engine.delete_items_batch(ids, undo_budget)
    }
    fn restore_deleted_items_batch(
        &self,
        snapshots: Vec<DeletedClipSnapshot>,
    ) -> Result<BatchRestoreOutcome, ClipboardXError> {
        self.engine.restore_deleted_items_batch(snapshots)
    }
    fn pin_item(&self, id: ClipItemId) -> Result<i64, ClipboardXError> {
        self.engine.pin_item(id)
    }
    fn unpin_item(&self, id: ClipItemId) -> Result<bool, ClipboardXError> {
        self.engine.unpin_item(id)
    }
    fn move_pinned_item(
        &self,
        id: ClipItemId,
        direction: PinMoveDirection,
    ) -> Result<Option<i64>, ClipboardXError> {
        self.engine.move_pinned_item(id, direction)
    }
    fn move_pinned_to(
        &self,
        id: ClipItemId,
        target_index: usize,
    ) -> Result<Option<i64>, ClipboardXError> {
        self.engine.move_pinned_to(id, target_index)
    }
    fn toggle_favorite(&self, id: ClipItemId) -> Result<bool, ClipboardXError> {
        self.engine.toggle_favorite(id)
    }
    fn update_alias(&self, id: ClipItemId, alias: String) -> Result<(), ClipboardXError> {
        self.engine.update_alias(id, alias)
    }
    fn set_derived_text(
        &self,
        id: ClipItemId,
        derived_text: Option<String>,
    ) -> Result<(), ClipboardXError> {
        self.engine.set_derived_text(id, derived_text)
    }
    fn add_item_tag(&self, id: ClipItemId, tag: String) -> Result<Vec<String>, ClipboardXError> {
        self.engine.add_item_tag(id, tag)
    }
    fn add_item_tags(
        &self,
        id: ClipItemId,
        tags: Vec<String>,
    ) -> Result<Vec<String>, ClipboardXError> {
        self.engine.add_item_tags(id, tags)
    }
    fn remove_item_tag(&self, id: ClipItemId, tag: String) -> Result<Vec<String>, ClipboardXError> {
        self.engine.remove_item_tag(id, tag)
    }
    fn create_group(&self, name: String) -> Result<GroupId, ClipboardXError> {
        self.engine.create_group(name)
    }
    fn rename_group(&self, id: GroupId, new_name: String) -> Result<String, ClipboardXError> {
        self.engine.rename_group(id, new_name)
    }
    fn delete_group(&self, id: GroupId) -> Result<(), ClipboardXError> {
        self.engine.delete_group(id)
    }
    fn assign_group(
        &self,
        item_id: ClipItemId,
        group_id: Option<GroupId>,
    ) -> Result<(), ClipboardXError> {
        self.engine.assign_group(item_id, group_id)
    }
    fn assign_group_batch(
        &self,
        ids: Vec<ClipItemId>,
        group_id: Option<GroupId>,
    ) -> Result<usize, ClipboardXError> {
        self.engine.assign_group_batch(ids, group_id)
    }
}

impl VaultDataPort for EngineHistory {
    fn vault_rows_for(&self, history: &HistoryProjection) -> Arc<[cbx_domain::VaultRowMeta]> {
        let current = self.snapshot.load_full();
        if !history.confirmed
            || !history.vault_unlocked
            || !current.vault_unlocked
            || history.revision != current.revision
            || history.dataset_epoch != current.dataset_epoch
            || history.privacy_epoch != current.privacy_epoch
            || history.vault_epoch != current.vault_epoch
        {
            return Arc::from([]);
        }
        Arc::clone(&current.vault_rows)
    }

    fn load_vault_secret(&self, id: VaultEntryId) -> Result<VaultSecretDetail, ClipboardXError> {
        self.engine.load_vault_secret(id)
    }
    fn load_vault_secret_passive(
        &self,
        id: VaultEntryId,
    ) -> Result<VaultSecretDetail, ClipboardXError> {
        self.engine.load_vault_secret_passive(id)
    }
    fn init_vault_with_passphrase(
        &self,
        passphrase: &[u8],
        cache_trusted: bool,
    ) -> Result<(), ClipboardXError> {
        self.engine
            .init_vault_with_passphrase(passphrase, cache_trusted)
    }
    fn enable_vault_trusted_while_unlocked(&self) -> Result<(), ClipboardXError> {
        self.engine.enable_vault_trusted_while_unlocked()
    }
    fn execute_create_vault_entry(
        &self,
        cmd: cbx_domain::CreateVaultEntryCommand,
    ) -> cbx_domain::WriteOutcome<VaultEntryId> {
        self.engine.execute_create_vault_entry(cmd)
    }
    fn execute_update_vault_entry(
        &self,
        cmd: cbx_domain::UpdateVaultEntryCommand,
    ) -> cbx_domain::WriteOutcome<()> {
        self.engine.execute_update_vault_entry(cmd)
    }
    fn execute_delete_vault_entry(
        &self,
        cmd: cbx_domain::DeleteVaultEntryCommand,
    ) -> cbx_domain::WriteOutcome<()> {
        self.engine.execute_delete_vault_entry(cmd)
    }
    fn create_vault_entry(&self, draft: VaultEntryDraft) -> Result<VaultEntryId, ClipboardXError> {
        self.engine.create_vault_entry(draft)
    }
    fn update_vault_entry(
        &self,
        id: VaultEntryId,
        draft: VaultEntryDraft,
    ) -> Result<(), ClipboardXError> {
        self.engine.update_vault_entry(id, draft)
    }
    fn delete_vault_entry(&self, id: VaultEntryId) -> Result<(), ClipboardXError> {
        self.engine.delete_vault_entry(id)
    }
    fn toggle_vault_auto_submit(&self, id: VaultEntryId) -> Result<bool, ClipboardXError> {
        self.engine.toggle_vault_auto_submit(id)
    }
    fn lock_vault(&self) -> Result<(), ClipboardXError> {
        self.engine.lock_vault()
    }
    fn clear_vault_trusted_cache(&self) -> Result<(), ClipboardXError> {
        self.engine.clear_vault_trusted_cache()
    }
}

impl HistoryMaintenancePort for EngineHistory {
    fn maintenance_status(&self) -> HistoryMaintenanceStatus {
        let snapshot = self.snapshot.load_full();
        HistoryMaintenanceStatus::from_snapshot(&snapshot, snapshot.vault_rows.len())
    }
    fn rebuild_projections(&self) -> Result<cbx_domain::ProjectionRevision, ClipboardXError> {
        self.engine.rebuild_projections()
    }
    fn apply_vault_passphrase_change(
        &self,
        plan: VaultPassphraseChangePlan,
        current: &[u8],
        next: &[u8],
    ) -> Result<(), VaultFailureKind> {
        super::services::execute_vault_passphrase_change(&self.engine, plan, current, next)
    }
    fn export_cbx(
        &self,
        path: &Path,
        passphrase: Option<&[u8]>,
    ) -> Result<CbxExportStats, ClipboardXError> {
        self.engine.export_cbx(path, passphrase)
    }
    fn import_cbx(
        &self,
        path: &Path,
        passphrase: Option<&[u8]>,
    ) -> Result<(CbxImportStats, Option<PortablePreferences>), ClipboardXError> {
        self.engine.import_cbx(path, passphrase)
    }
    fn begin_ditto_import(&self, path: &Path) -> Result<Box<dyn DittoImportRun>, ClipboardXError> {
        Ok(Box::new(self.engine.begin_ditto_import(path)?))
    }
    fn prune_retention(&self) -> Result<usize, ClipboardXError> {
        self.engine.prune_retention()
    }
    fn reclaim_disk_space(&self) -> Result<DiskReclaimOutcome, ClipboardXError> {
        self.engine.reclaim_disk_space()
    }
    fn clear_unprotected(&self) -> Result<usize, ClipboardXError> {
        self.engine.clear_unprotected()
    }
    fn restore_all_pending_eviction(&self) -> Result<usize, ClipboardXError> {
        self.engine.restore_all_pending_eviction()
    }
    fn purge_pending_eviction_now(&self) -> Result<usize, ClipboardXError> {
        self.engine.purge_pending_eviction_now()
    }
}

impl PreviewConfigPort for AppRuntime {
    fn snapshot_config(&self) -> Arc<AppConfig> {
        AppRuntime::snapshot_config(self)
    }
    fn persist_hover_zoom_steps(&self, is_image: bool, steps: i32) {
        AppRuntime::persist_hover_zoom_steps(self, is_image, steps);
    }
}

impl ConfigPort for AppRuntime {
    fn update_config_with(&self, mutator: &mut dyn FnMut(&mut AppConfig)) -> AppConfig {
        AppRuntime::update_config(self, |cfg| mutator(cfg))
    }
    fn mutate_app_paste_rules_with(&self, mutator: &mut dyn FnMut(&mut Vec<AppPasteRule>)) {
        AppRuntime::mutate_app_paste_rules(self, |rules| mutator(rules));
    }
    fn flush_pending_config(&self) {
        AppRuntime::flush_pending_config(self);
    }
    fn set_compact_mode(&self, compact: bool) {
        AppRuntime::set_compact_mode(self, compact);
    }
    fn persist_window_width(&self, is_slim: bool, width: Option<f32>) {
        AppRuntime::persist_window_width(self, is_slim, width);
    }
    fn persist_window_height(&self, height: Option<f32>) {
        AppRuntime::persist_window_height(self, height);
    }
    fn persist_window_origin(&self, origin: (i32, i32)) {
        AppRuntime::persist_window_origin(self, origin);
    }
    fn set_launch_at_startup(&self, enabled: bool) -> Result<(), String> {
        AppRuntime::set_launch_at_startup(self, enabled)
    }
}

impl CapturePort for AppRuntime {
    fn toggle_pause(&self) -> bool {
        AppRuntime::toggle_pause(self)
    }
    fn is_paused(&self) -> bool {
        AppRuntime::is_paused(self)
    }
    fn ignore_next_copy(&self) {
        AppRuntime::ignore_next_copy(self);
    }
    fn is_ignore_next_copy_armed(&self) -> bool {
        AppRuntime::is_ignore_next_copy_armed(self)
    }
    fn remember_foreground_window(&self) {
        AppRuntime::remember_foreground_window(self);
    }
    fn current_foreground_target(&self) -> Option<ForegroundWindowToken> {
        AppRuntime::current_foreground_target(self)
    }
    fn last_foreground_app_name(&self) -> Option<String> {
        AppRuntime::last_foreground_app_name(self)
    }
}

impl PreviewCopyPort for AppRuntime {
    fn execute_raw_text_copy_only(&self, plain: String) -> Result<(), PlatformError> {
        AppRuntime::execute_raw_text_copy_only(self, plain)
    }
    fn write_clipboard_with_copy_cue(
        &self,
        payload: &ClipboardPayload,
    ) -> Result<(), PlatformError> {
        AppRuntime::write_clipboard_with_copy_cue(self, payload)
    }
}

impl PastePort for AppRuntime {
    fn execute_checked_activation(
        &self,
        kind: cbx_domain::CheckedActivationKind,
        precondition: cbx_domain::ActivationPrecondition,
    ) -> cbx_domain::ActivationOutcome {
        AppRuntime::execute_checked_activation(self, kind, precondition)
    }
    fn execute_paste(
        &self,
        id: ClipItemId,
        shift_held: bool,
        copy_only: bool,
    ) -> Result<(), ClipboardXError> {
        AppRuntime::execute_paste(self, id, shift_held, copy_only)
    }
    fn execute_paste_with_mode(
        &self,
        id: ClipItemId,
        effective_plain: bool,
        copy_only: bool,
    ) -> Result<(), ClipboardXError> {
        AppRuntime::execute_paste_with_mode(self, id, effective_plain, copy_only)
    }
    fn execute_raw_text_paste(&self, plain: String) -> Result<(), PlatformError> {
        AppRuntime::execute_raw_text_paste(self, plain)
    }
    fn write_vault_secret_to_clipboard(&self, secret: &str) -> Result<(), PlatformError> {
        AppRuntime::write_vault_secret_to_clipboard(self, secret)
    }
    fn execute_vault_autofill(&self, id: VaultEntryId, action: AutofillAction) {
        AppRuntime::execute_vault_autofill(self, id, action);
    }
    fn execute_quick_paste_slot(
        &self,
        slot: u8,
        target_override: Option<QuickPasteTargetOverride>,
    ) {
        AppRuntime::execute_quick_paste_slot(self, slot, target_override);
    }
    fn dispatch_pending_auto_paste(&self, session: u64) {
        AppRuntime::dispatch_pending_auto_paste(self, session);
    }
    fn discard_pending_auto_paste(&self) {
        AppRuntime::discard_pending_auto_paste(self);
    }
    fn publish_input_session(&self, session: u64) {
        AppRuntime::publish_input_session(self, session);
    }
    fn restore_foreground_now(&self) {
        AppRuntime::restore_foreground_now(self);
    }
    fn emit_paste_sound_cue_if_enabled(&self) {
        AppRuntime::emit_paste_sound_cue_if_enabled(self);
    }
    fn commit_clip_usage(&self, id: ClipItemId) {
        AppRuntime::commit_clip_usage(self, id);
    }
    fn paste_queue_snapshot(&self) -> PasteQueueSnapshot {
        AppRuntime::paste_queue_snapshot(self)
    }
    fn reconcile_paste_queue(&self) {
        AppRuntime::reconcile_paste_queue(self);
    }
    fn advance_sequential_paste_queue(&self) -> Result<QueueAdvanceOutcome, ClipboardXError> {
        AppRuntime::advance_sequential_paste_queue(self)
    }
    fn toggle_sequential_queue_recording(&self) -> bool {
        AppRuntime::toggle_sequential_queue_recording(self)
    }
    fn clear_sequential_paste_queue(&self) {
        AppRuntime::clear_sequential_paste_queue(self);
    }
    fn enqueue_sequential_paste(&self, ordered_ids: Vec<ClipItemId>) -> usize {
        AppRuntime::enqueue_sequential_paste(self, ordered_ids)
    }
    fn notify_clip_deleted_for_queue(&self, id: ClipItemId) {
        AppRuntime::notify_clip_deleted_for_queue(self, id);
    }
}

/// Background-safe sync runner backed by the engine actor and the OS secret store.
struct RuntimeSyncService {
    engine: CoreEngineActor,
    credentials: SyncCredentialsStore,
    data_dir: PathBuf,
}

impl SyncService for RuntimeSyncService {
    fn load_credentials(&self) -> Result<Option<LoadedSyncCredentials>, StorageError> {
        self.credentials.load()
    }
    fn save_credentials(&self, request: WebDavSyncRequest) -> Result<(), StorageError> {
        let scope = cbx_sync::WebDavTransport::identity_for(
            &request.endpoint_url,
            &request.username,
            &request.remote_dir,
        )
        .map_err(|error| StorageError::keyring(error.to_string()))?;
        let Some(_lease) = cbx_sync::WebDavSyncProcessLock::acquire_with_timeout(
            &self.data_dir,
            std::time::Duration::from_secs(2),
        )
        .map_err(|error| StorageError::keyring(error.to_string()))?
        else {
            return Err(StorageError::keyring("synchronization is busy".to_owned()));
        };
        self.credentials
            .save(&scope, &request.password, &request.e2ee_passphrase)
    }
    fn clear_credentials(&self) -> Result<(), StorageError> {
        let Some(_lease) = cbx_sync::WebDavSyncProcessLock::acquire_with_timeout(
            &self.data_dir,
            std::time::Duration::from_secs(2),
        )
        .map_err(|error| StorageError::keyring(error.to_string()))?
        else {
            return Err(StorageError::keyring("synchronization is busy".to_owned()));
        };
        self.credentials.load()?;
        self.credentials.clear()
    }
    fn test_webdav_connection(
        &self,
        endpoint_url: String,
        username: String,
        mut password: Zeroizing<String>,
        remote_dir: String,
    ) -> Result<(), ClipboardXError> {
        if password.is_empty() {
            let scope =
                cbx_sync::WebDavTransport::identity_for(&endpoint_url, &username, &remote_dir)?;
            if let Some((saved, _, _)) = self.credentials.load_with_cache(&scope)? {
                password = saved;
            }
        }
        self.engine
            .test_webdav_connection(endpoint_url, username, password, remote_dir)
    }
    fn run_manual_webdav_sync(
        &self,
        mut request: WebDavSyncRequest,
    ) -> Result<SyncRunReport, SyncRunFailure> {
        let map_failure = |err: cbx_sync::SyncError| SyncRunFailure {
            message: err.to_string(),
            rate_limit_secs: cbx_sync::extract_rate_limit_secs(&err),
            completion_status: err.completion_status(),
        };
        let mut seeded_derived_key = None;
        if request.password.is_empty() || request.e2ee_passphrase.is_empty() {
            let scope = cbx_sync::WebDavTransport::identity_for(
                &request.endpoint_url,
                &request.username,
                &request.remote_dir,
            )
            .map_err(map_failure)?;
            let saved = self
                .credentials
                .load_with_cache(&scope)
                .map_err(|_| map_failure(cbx_sync::SyncError::CredentialsUnreadable))?;
            if let Some((saved_password, saved_passphrase, cached_key)) = saved {
                if request.password.is_empty() {
                    request.password = saved_password;
                }
                if request.e2ee_passphrase.is_empty() {
                    request.e2ee_passphrase = saved_passphrase;
                    seeded_derived_key = cached_key;
                }
            }
        }
        if request.e2ee_passphrase.is_empty() {
            return Err(map_failure(cbx_sync::SyncError::CredentialsAbsent));
        }
        let exec = self
            .engine
            .sync_webdav_with_options(WebDavSyncOptions {
                endpoint_url: request.endpoint_url,
                username: request.username,
                password: request.password,
                remote_dir: request.remote_dir,
                e2ee_passphrase: request.e2ee_passphrase,
                direction: cbx_engine::WebDavSyncDirection::Explicit(SyncDirection::Bidirectional),
                data_dir: &self.data_dir,
                seeded_derived_key,
            })
            .map_err(map_failure)?;
        Ok(exec.report)
    }
}

/// LAN quick-drop session backed by the on-demand server.
struct RuntimeLanDropSession(LanDropServer);

impl LanDropSession for RuntimeLanDropSession {
    fn stop(&mut self) {
        self.0.stop();
    }
    fn is_running(&self) -> bool {
        self.0.is_running()
    }
    fn expires_at(&self) -> Instant {
        self.0.expires_at()
    }
    fn set_shared_clip(&self, clip: Option<LanSharedClip>) {
        self.0.set_shared_clip(clip);
    }
    fn qr_png_bytes(&self) -> &[u8] {
        self.0.qr_png_bytes()
    }
    fn pairing_url(&self) -> &str {
        self.0.pairing_url()
    }
    fn port(&self) -> u16 {
        self.0.port()
    }
    fn token(&self) -> &str {
        self.0.token()
    }
}

impl SyncPort for AppRuntime {
    fn webdav_sync_ui_snapshot(&self) -> WebDavSyncUiSnapshot {
        AppRuntime::webdav_sync_ui_snapshot(self)
    }
    fn load_last_webdav_sync_status(&self) -> Option<WebDavSyncStatusRecord> {
        AppRuntime::load_last_webdav_sync_status(self)
    }
    fn load_sync_credentials(&self) -> Result<Option<LoadedSyncCredentials>, StorageError> {
        AppRuntime::load_sync_credentials(self)
    }
    fn trigger_manual_webdav_sync(&self, emit_toast: bool) -> bool {
        AppRuntime::trigger_manual_webdav_sync(self, emit_toast)
    }
    fn notify_sync_config_changed(&self) {
        AppRuntime::notify_sync_config_changed(self);
    }
    fn invalidate_webdav_sync_caches(&self) {
        AppRuntime::invalidate_webdav_sync_caches(self);
    }
    fn notify_panel_summoned_for_sync(&self) {
        AppRuntime::notify_panel_summoned_for_sync(self);
    }
    fn notify_sync_recovery(&self) {
        AppRuntime::notify_sync_recovery(self);
    }

    fn has_in_flight_sync(&self) -> bool {
        AppRuntime::has_in_flight_sync(self)
    }
    fn enter_sync_operation(&self) -> ModalDialogGuard {
        AppRuntime::enter_sync_operation(self)
    }
    fn sync_service(&self) -> Arc<dyn SyncService> {
        Arc::new(RuntimeSyncService {
            engine: self.engine.clone(),
            credentials: AppRuntime::sync_credentials_store(self),
            data_dir: AppRuntime::data_dir(self).to_path_buf(),
        })
    }
    fn record_manual_webdav_sync_outcome(
        &self,
        result: Result<SyncRunReport, &SyncRunFailure>,
    ) -> WebDavSyncStatusRecord {
        AppRuntime::record_manual_webdav_sync_outcome(self, result)
    }
    fn start_lan_drop(
        &self,
        config: LanDropConfig,
        on_received: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Box<dyn LanDropSession>, String> {
        let engine = self.engine.clone();
        let sink = self.event_sink();
        let server = LanDropServer::start(config, move |item| {
            let is_image = matches!(&item, LanReceivedItem::Image { .. });
            match engine.ingest_lan_drop_item(item) {
                Ok(_) => {
                    let toast = if is_image {
                        cbx_config::t!("lan_drop.received_image_toast")
                    } else {
                        cbx_config::t!("lan_drop.received_text_toast")
                    };
                    sink.push_toast(toast.into_owned());
                    sink.notify_ui(HostUiEvent::HistoryUpdated);
                    on_received();
                    Ok(())
                }
                Err(err) => {
                    tracing::warn!(error = %err, "rejected or failed LAN quick-drop item");
                    Err(err)
                }
            }
        })
        .map_err(|err| err.to_string())?;
        Ok(Box::new(RuntimeLanDropSession(server)))
    }
}

impl HotkeyPort for AppRuntime {
    fn update_hotkey(&self, slot: HotkeySlot, new_spec: String) -> Result<(), String> {
        AppRuntime::update_hotkey(self, slot, new_spec)
    }
    fn reset_default_hotkeys(&self) -> Result<(), String> {
        AppRuntime::reset_default_hotkeys(self)
    }
    fn update_quick_paste_hotkey_prefix(
        &self,
        next_prefix: QuickPasteHotkeyPrefix,
    ) -> Result<(), String> {
        AppRuntime::update_quick_paste_hotkey_prefix(self, next_prefix)
    }
    fn is_hotkey_hook_active(&self) -> bool {
        AppRuntime::is_hotkey_hook_active(self)
    }
    fn last_hotkey_issue(&self) -> Option<String> {
        AppRuntime::last_hotkey_issue(self)
    }
    fn start_hotkey_capture(&self) -> Option<Box<dyn HotkeyCaptureSubscription>> {
        AppRuntime::start_hotkey_capture(self)
    }
    fn is_reserved_system_hotkey(&self, spec: &str) -> bool {
        cbx_platform_shared::is_reserved_system_hotkey_for_os(self.capabilities().os_kind(), spec)
    }
    fn is_valid_hotkey_spec(&self, spec: &str) -> bool {
        cbx_platform_shared::parse_hotkey(spec).is_ok()
    }
}

impl DataPort for AppRuntime {
    fn storage_breakdown(&self) -> StorageBreakdown {
        AppRuntime::storage_breakdown(self)
    }
    fn data_dir(&self) -> &Path {
        AppRuntime::data_dir(self)
    }
    fn updates_dir(&self) -> &Path {
        AppRuntime::updates_dir(self)
    }
    fn backup_dir(&self) -> PathBuf {
        AppRuntime::backup_dir(self)
    }
    fn data_dir_source(&self) -> DataDirSource {
        AppRuntime::data_dir_source(self)
    }
    fn app_paths_snapshot(&self) -> AppPaths {
        AppRuntime::app_paths_snapshot(self)
    }
    fn stage_storage_switch_and_relaunch(
        &self,
        plan: &PlannedStorageSwitch,
    ) -> Result<(), ClipboardXError> {
        AppRuntime::stage_storage_switch_and_relaunch(self, plan)
    }
    fn apply_imported_cbx_preferences(
        &self,
        source_os: Option<OsKind>,
        restored_cfg_opt: Option<PortablePreferences>,
    ) {
        AppRuntime::apply_imported_cbx_preferences(self, source_os, restored_cfg_opt);
    }
    fn open_logs_directory(&self) -> Result<(), ClipboardXError> {
        AppRuntime::open_logs_directory(self)
    }
    fn copy_diagnostic_report_to_clipboard(&self) -> Result<(), ClipboardXError> {
        AppRuntime::copy_diagnostic_report_to_clipboard(self)
    }
    fn reclaim_storage_memory(&self) {
        AppRuntime::reclaim_storage_memory(self);
    }
    fn default_ditto_db_path(&self) -> Option<PathBuf> {
        cbx_storage::detect_default_ditto_db_path()
    }
    fn transient_cache_pruner(&self) -> Arc<dyn Fn() -> u64 + Send + Sync> {
        let data_dir = AppRuntime::data_dir(self).to_path_buf();
        let updates_dir = AppRuntime::updates_dir(self).to_path_buf();
        Arc::new(move || super::prune_transient_disk_caches(&data_dir, &updates_dir))
    }
}

impl ToastPort for AppRuntime {
    fn push_toast(&self, message: String) {
        AppRuntime::push_toast(self, message);
    }
}

impl ShellPort for AppRuntime {
    fn notify_ui(&self, event: HostUiEvent) {
        AppRuntime::notify_ui(self, event);
    }
    fn take_pending_toast(&self) -> Option<String> {
        AppRuntime::take_pending_toast(self)
    }
    fn has_active_modal_dialog(&self) -> bool {
        AppRuntime::has_active_modal_dialog(self)
    }
    fn enter_modal_dialog(&self) -> ModalDialogGuard {
        AppRuntime::enter_modal_dialog(self)
    }
    fn shutdown_gracefully(&self) {
        AppRuntime::shutdown_gracefully(self);
    }
    fn capabilities(&self) -> PlatformCapabilities {
        AppRuntime::capabilities(self)
    }
    fn open_in_external_editor(&self, id: ClipItemId) {
        AppRuntime::open_in_external_editor(self, id);
    }
    fn has_active_external_editor(&self) -> bool {
        AppRuntime::has_active_external_editor(self)
    }
    fn mark_trigger_hidden(&self) {
        if let Ok(mut sm) = self.trigger_sm.lock() {
            sm.mark_hidden();
        }
    }
    fn mark_trigger_shown(&self) {
        if let Ok(mut sm) = self.trigger_sm.lock() {
            sm.mark_shown();
        }
    }
}

/// Desktop port backed by the platform bundle.
struct PlatformDesktop(Arc<PlatformBundle>);

impl DesktopPort for PlatformDesktop {
    fn cursor_screen_pos(&self) -> Option<ScreenPoint> {
        self.0.display.cursor_screen_pos()
    }
    fn monitor_work_area_at(&self, x: i32, y: i32) -> Option<ScreenRect> {
        self.0.display.monitor_work_area_at(x, y)
    }
    fn monitor_scale_factor_at(&self, x: i32, y: i32) -> Option<f32> {
        self.0.display.monitor_scale_factor_at(x, y)
    }
    fn is_left_mouse_button_down(&self) -> bool {
        self.0.input.is_left_mouse_button_down()
    }
    fn is_any_mouse_button_down(&self) -> bool {
        self.0.input.is_any_mouse_button_down()
    }
    fn supports_screen_color_picker(&self) -> bool {
        self.0.supports_screen_color_picker()
    }
    fn sample_cursor_pixel_grid(&self, radius: u32) -> Option<ScreenPixelGrid> {
        self.0.sample_cursor_pixel_grid(radius)
    }
    fn sample_screen_pixel_grid(&self, x: i32, y: i32, radius: u32) -> Option<ScreenPixelGrid> {
        self.0.sample_screen_pixel_grid(x, y, radius)
    }
    fn is_own_process_foreground(&self) -> bool {
        self.0.window_focus.is_own_process_foreground()
    }
    fn is_cursor_over_main_window(&self) -> Option<bool> {
        self.0.window_focus.is_cursor_over_main_window()
    }
    fn list_running_desktop_apps(&self) -> Vec<String> {
        self.0.window_focus.list_running_desktop_apps()
    }
    fn open_external_url(&self, url: &str) -> Result<(), PlatformError> {
        self.0.system.open_external_url(url)
    }
    fn reveal_file_in_os(&self, raw_path: &str) -> Result<(), PlatformError> {
        self.0.system.reveal_file_in_os(raw_path)
    }
    fn open_accessibility_settings(&self) -> Result<(), PlatformError> {
        self.0.system.open_accessibility_settings()
    }
    fn show_native_confirm_dialog(
        &self,
        title: &str,
        message: &str,
        confirm_label: &str,
    ) -> std::io::Result<bool> {
        self.0
            .system
            .show_native_confirm_dialog(title, message, confirm_label)
    }
    fn play_sound_cue(&self, cue: SoundCue) {
        self.0.system.play_sound_cue(cue);
    }
    fn trim_allocator_caches(&self) {
        self.0.system.trim_allocator_caches();
    }
    fn install_desktop_companion_bridge(
        &self,
    ) -> Result<CompanionBridgeInstallReport, PlatformError> {
        self.0.system.install_desktop_companion_bridge()
    }
    fn supports_native_win_v_takeover(&self) -> bool {
        self.0.supports_native_win_v_takeover()
    }
    fn is_native_win_v_takeover_enabled(&self) -> bool {
        self.0.is_native_win_v_takeover_enabled()
    }
    fn set_native_win_v_takeover(&self, enabled: bool) -> Result<(), PlatformError> {
        self.0.set_native_win_v_takeover(enabled)
    }
    fn set_main_window_capture_protection(&self, enabled: bool) -> bool {
        self.0
            .window_frame
            .set_main_window_capture_protection(enabled)
    }
    fn set_main_window_no_activate_click(&self, enabled: bool) {
        self.0
            .window_frame
            .set_main_window_no_activate_click(enabled);
    }
    fn hand_off_typed_char(&self, ch: char) -> bool {
        self.0.input.hand_off_typed_char(ch)
    }
    fn start_native_drag_with_badge(
        &self,
        data: &NativeDragData,
        badge: Option<&NativeDragBadgeVisual>,
    ) -> NativeDragOutcome {
        self.0.drag.start_native_drag_with_badge(data, badge)
    }
    fn write_temp_drag_png(&self, png_bytes: &[u8], file_stem: &str) -> std::io::Result<PathBuf> {
        cbx_platform::write_temp_drag_png(png_bytes, file_stem)
    }
    fn is_native_drag_active(&self) -> bool {
        cbx_platform::is_native_drag_active()
    }
}

impl HostPorts for AppRuntime {
    fn updates(&self) -> &dyn UpdatePort {
        AppRuntime::updates(self)
    }
    fn ocr(&self) -> &dyn OcrPort {
        AppRuntime::ocr(self)
    }
    fn config(&self) -> &dyn ConfigPort {
        AppRuntime::config(self)
    }
    fn capture(&self) -> &dyn CapturePort {
        AppRuntime::capture(self)
    }
    fn paste(&self) -> &dyn PastePort {
        AppRuntime::paste(self)
    }
    fn sync(&self) -> &dyn SyncPort {
        AppRuntime::sync(self)
    }
    fn hotkeys(&self) -> &dyn HotkeyPort {
        AppRuntime::hotkeys(self)
    }
    fn data(&self) -> &dyn DataPort {
        AppRuntime::data(self)
    }
    fn vault(&self) -> &dyn VaultSessionPort {
        AppRuntime::vault(self)
    }
    fn shell(&self) -> &dyn ShellPort {
        AppRuntime::shell(self)
    }
    fn history(&self) -> Arc<dyn HistoryService> {
        AppRuntime::history(self)
    }
    fn desktop(&self) -> Arc<dyn DesktopPort> {
        AppRuntime::desktop(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cbx_domain::{HistoryQueryOutcome, QueryGeneration, QueryRequest, ViewInstanceId};

    #[test]
    fn ordinary_host_projections_exclude_vault_canaries_and_old_publications_revoke()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = crate::test_support::IsolatedTestDir::new("history_projection_permissions");
        let runtime = AppRuntime::new_for_headless_ui_test(dir.path())?;
        let history = runtime.history();
        let passphrase = b"synthetic projection passphrase";
        let canaries = [
            "marker-user",
            "marker-note",
            "marker-url.invalid",
            "marker-title",
        ];
        history.init_vault_with_passphrase(passphrase, false)?;
        let mut draft = VaultEntryDraft::basic(
            canaries[3],
            canaries[0],
            "synthetic test password",
            canaries[1],
            false,
        );
        draft.login_url = format!("https://{}", canaries[2]);
        draft.totp_secret = ["JBSW", "Y3DP", "EHPK", "3PXP"].concat();
        let id = history.create_vault_entry(draft)?;
        history.create_text_item("visible history entry".to_owned(), String::new(), None)?;
        history.set_ui_visible(true);
        runtime.engine.sync_barrier()?;

        let current = history.render_snapshot();
        let first_screen = history.first_screen_projection();
        let maintenance = history.maintenance_status();
        assert!(current.vault_unlocked);
        assert_eq!(maintenance.vault_entry_count, 1);
        assert_eq!(current.dataset_epoch, first_screen.dataset_epoch);
        assert_eq!(current.data_revision, first_screen.data_revision);
        assert_eq!(current.dataset_epoch, maintenance.dataset_epoch);
        assert!(
            current
                .clips
                .iter()
                .any(|row| row.preview_text == "visible history entry")
        );
        let rows = history.vault_rows_for(&current);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, id);
        assert!(rows[0].has_totp);
        for canary in canaries {
            assert!(format!("{rows:?}").contains(canary));
            assert!(!format!("{current:?} {first_screen:?} {maintenance:?}").contains(canary));
        }

        let result = history.execute_query(QueryRequest {
            view_id: ViewInstanceId(1),
            query_gen: QueryGeneration(1),
            filter: ViewFilterState {
                search_query: canaries[0].to_owned(),
                ..ViewFilterState::default()
            },
            expected_dataset_epoch: Some(current.dataset_epoch),
            expected_privacy_epoch: Some(current.privacy_epoch),
        });
        let HistoryQueryOutcome::Applied(searched) = result else {
            panic!("ordinary search must complete: {result:?}");
        };
        assert!(searched.clips.is_empty());
        assert!(
            canaries[1..]
                .iter()
                .all(|marker| !format!("{searched:?}").contains(marker))
        );

        history.lock_vault()?;
        assert!(history.vault_rows_for(&searched).is_empty());
        assert!(!history.sanitize_stale_snapshot(&searched).vault_unlocked);
        runtime
            .engine
            .unlock_vault_with_passphrase(passphrase, false)?;
        runtime.engine.sync_barrier()?;
        assert!(history.vault_rows_for(&searched).is_empty());
        let fresh = history.render_snapshot();
        assert_eq!(history.vault_rows_for(&fresh)[0].id, id);

        runtime.engine.revocation_gate().bump_dataset_epoch();
        assert!(history.vault_rows_for(&fresh).is_empty());
        let stale = history.sanitize_stale_snapshot(&fresh);
        assert!(!stale.confirmed && stale.clips.is_empty());
        Ok(())
    }
}
