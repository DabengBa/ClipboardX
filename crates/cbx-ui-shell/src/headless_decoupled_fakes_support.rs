//! Minimal in-memory fake-port verification covering every UI consumer and the top-level
//! [`ShellController`] with zero `AppRuntime`, zero `Host`, zero `HostPorts`, and zero SQLite.
//!
//! Consumers covered (paired with `headless_narrow_ports_tests.rs` for hover preview, pin
//! sticker, and external context menu):
//! 1. `TrayMenuView` (minimal `TrayMenuPort`)
//! 2. `ColorLoupePopupView` (minimal `ColorLoupePort`)
//! 3. `VaultUiState` (pure UI state + editor/unlock callbacks)
//! 4. `SettingsView` (minimal `SettingsViewPorts`)
//! 5. `HistoryPanel` (minimal `HistoryPanelPorts`)
//! 6. `AppWorkspaceView` (minimal `WorkspacePorts`)
//! 7. `ShellController` (minimal `ShellControllerPorts` via `ShellController::build_with_ports`)

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use cbx_client::{
    CommandCapability, LifecycleCapability, PreviewCapability, QueryCapability, SettingsCapability,
    SettingsPorts, VaultCapability,
};
use cbx_config::{AppPaths, DataDirSource, PlannedStorageSwitch};
use cbx_domain::{
    ActivationOutcome, ActivationPrecondition, AppConfig, AppPasteRule, AutofillAction,
    BatchDeleteCommand, BatchDeleteOutcome, BatchRestoreOutcome, CapturedClipboardEvent,
    CbxExportStats, CbxImportStats, CheckedActivationKind, ClipItem, ClipItemId, ClipKind,
    ClipSummary, ClipboardPayload, ClipboardXError, CommandId, CompanionBridgeInstallReport,
    CreateTextCommand, CreateVaultEntryCommand, DataRevision, DeleteItemCommand, DeleteItemSummary,
    DeleteVaultEntryCommand, DeletedClipSnapshot, DiskReclaimOutcome, DittoImportRun, FilterTab,
    FirstScreenProjection, ForegroundWindowToken, GroupId, HistoryProjection,
    HistoryQueryOutcome as QueryOutcome, HotkeyCaptureSubscription, HotkeyEventKind,
    HotkeyTriggerMode, InstalledOcrPlugin, LanDropConfig, NativeDragBadgeVisual, NativeDragData,
    NativeDragOutcome, OsKind, PinItemCommand, PinMoveDirection, PlatformCapabilities,
    PlatformError, PortablePreferences, ProjectionRevision, QueryRequest, QuickPasteHotkeyPrefix,
    QuickPasteTargetOverride, RestoreDeletedBatchCommand, ScreenPixelGrid, ScreenPoint, ScreenRect,
    SelfUpdateStrategy, SmartSubtype, SoundCue, StorageError, SyncRunReport, TrayAction,
    UndoCaptureBudget, UpdateItemTextCommand, UpdateReleaseInfo, UpdateVaultEntryCommand,
    VaultEntryDraft, VaultEntryId, VaultFailureKind, VaultPassphraseChangePlan, VaultSecretDetail,
    ViewFilterState, WebDavSyncStatusRecord, WriteOutcome,
};
use cbx_ipc::host::{
    CapturePort, ConfigPort, DataPort, DesktopPort, EngineLifecyclePort, HistoryCommandPort,
    HistoryMaintenancePort, HistoryMaintenanceStatus, HistoryQueryPort, HotkeyPort, HotkeySlot,
    HotkeyTriggerDecision, LanDropSession, LoadedSyncCredentials, ModalDialogGuard,
    OcrDownloadStatus, OcrPluginInstaller, OcrPort, PastePort, PreviewConfigPort, PreviewCopyPort,
    ShellControlPort, ShellPort, StorageBreakdown, SyncPort, SyncRunFailure, SyncService,
    ToastPort, UiEvent, UpdatePort, UpdateStatus, VaultAsyncAuthOutcome, VaultAuthService,
    VaultDataPort, VaultSessionPort, WebDavSyncRequest, WebDavSyncUiSnapshot,
};
use cbx_platform::PlatformBundle;
use cbx_shell_fsm::{PasteQueueSnapshot, QueueAdvanceOutcome};
use cbx_ui_history::HistoryPanelPorts;
use cbx_ui_settings::SettingsViewPorts;
use zeroize::Zeroizing;

use crate::host_adapters::ShellViewPorts;
use crate::shell_ports::{ShellControllerPorts, WorkspacePorts};

pub(crate) fn sample_clip_summary(id: i64, text: &str) -> ClipSummary {
    ClipSummary {
        id: ClipItemId(id),
        content_hash: format!("fake-hash-{id}"),
        kind: ClipKind::Text,
        subtype: SmartSubtype::Plain,
        detected_lang: None,
        preview_text: text.to_owned(),
        ocr_text: String::new(),
        alias: String::new(),
        thumb_ref: None,
        meta_json: "{}".to_owned(),
        source_app_name: Some("FakeTarget".to_owned()),
        is_favorite: false,
        pin_order: None,
        group_id: None,
        use_count: 1,
        byte_size: text.len() as u64,
        created_at_ms: 1_700_000_000_000,
        updated_at_ms: 1_700_000_000_000,
        sync_uuid: String::new(),
        derived_text: None,
        has_native_formats: false,
        tags: Vec::new(),
        match_snippet: None,
    }
}

fn sample_snapshot(items: Vec<ClipSummary>) -> Arc<HistoryProjection> {
    Arc::new(HistoryProjection {
        total_clip_count: items.len() as u64,
        confirmed: true,
        clips: Arc::from(items),
        ..Default::default()
    })
}

#[derive(Default)]
pub(crate) struct FakeTrace {
    config_updates: RefCell<usize>,
    compact_toggles: RefCell<Vec<bool>>,
    pub(crate) paused: Cell<bool>,
    ignore_next: Cell<bool>,
    pub(crate) foreground_restores: Cell<usize>,
    pub(crate) foreground_target: Cell<Option<ForegroundWindowToken>>,
    pub(crate) restored_paste_targets: RefCell<Vec<Option<ForegroundWindowToken>>>,
    pub(crate) paste_handoff: Cell<cbx_ipc::host::PasteHandoff>,
    pub(crate) dispatched_paste: RefCell<Vec<cbx_ipc::host::PasteHandoff>>,
    pub(crate) discarded_paste: RefCell<Vec<cbx_ipc::host::PasteHandoff>>,
    pub(crate) shutdown_calls: Cell<usize>,
    pub(crate) trigger_shown: Cell<usize>,
    pub(crate) trigger_hidden: Cell<usize>,
    pub(crate) sync_summons: Cell<usize>,
    toasts: RefCell<Vec<String>>,
    pub(crate) ui_events_posted: RefCell<Vec<UiEvent>>,
    reconcile_queue_calls: Cell<usize>,
    pub(crate) fail_queue: Cell<bool>,
    pub(crate) quick_slots: RefCell<Vec<u8>>,
    pub(crate) queue_guard: Cell<Option<cbx_ipc::host::QueuePasteGuard>>,
    pub(crate) queue: RefCell<cbx_shell_fsm::SequentialPasteQueue>,
    pub(crate) deliveries: RefCell<Vec<ClipItemId>>,
    raw_copies: RefCell<Vec<String>>,
    pub(crate) queued_ui_events: RefCell<VecDeque<UiEvent>>,
    queued_tray_actions: RefCell<VecDeque<TrayAction>>,
    pub(crate) queued_hotkey_ticks: RefCell<VecDeque<(HotkeyEventKind, HotkeyTriggerDecision)>>,
}

pub(crate) struct FakePortsImpl {
    cfg: RefCell<AppConfig>,
    pub(crate) capabilities: RefCell<PlatformCapabilities>,
    pub(crate) capability_queries: Cell<usize>,
    pub(crate) trace: Rc<FakeTrace>,
    shared_query_requests: Arc<Mutex<Vec<String>>>,
    shared_favorite_toggles: Arc<Mutex<Vec<ClipItemId>>>,
    shared_ui_visible: Arc<Mutex<Vec<bool>>>,
    shared_shutdown: Arc<std::sync::atomic::AtomicUsize>,
}

impl FakePortsImpl {
    fn new() -> Rc<Self> {
        Rc::new(Self {
            cfg: RefCell::new(AppConfig::default()),
            capabilities: RefCell::new(cbx_ui_core::platform_bridge::static_capabilities().clone()),
            capability_queries: Cell::new(0),
            trace: Rc::new(FakeTrace::default()),
            shared_query_requests: Arc::new(Mutex::new(Vec::new())),
            shared_favorite_toggles: Arc::new(Mutex::new(Vec::new())),
            shared_ui_visible: Arc::new(Mutex::new(Vec::new())),
            shared_shutdown: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        })
    }
}

impl PreviewConfigPort for FakePortsImpl {
    fn snapshot_config(&self) -> Arc<AppConfig> {
        Arc::new(self.cfg.borrow().clone())
    }
    fn persist_hover_zoom_steps(&self, _is_image: bool, _steps: i32) {}
}

impl ConfigPort for FakePortsImpl {
    fn update_config_with(&self, mutator: &mut dyn FnMut(&mut AppConfig)) -> AppConfig {
        let mut cfg = self.cfg.borrow_mut();
        mutator(&mut cfg);
        *self.trace.config_updates.borrow_mut() += 1;
        cfg.clone()
    }
    fn mutate_app_paste_rules_with(&self, mutator: &mut dyn FnMut(&mut Vec<AppPasteRule>)) {
        let mut cfg = self.cfg.borrow_mut();
        mutator(&mut cfg.portable.app_paste_rules);
    }
    fn flush_pending_config(&self) {}
    fn set_compact_mode(&self, compact: bool) {
        self.cfg.borrow_mut().window.is_compact_mode = compact;
        self.trace.compact_toggles.borrow_mut().push(compact);
    }
    fn persist_window_width(&self, _is_slim: bool, _width: Option<f32>) {}
    fn persist_window_height(&self, _height: Option<f32>) {}
    fn persist_window_origin(&self, _origin: (i32, i32)) {}
    fn set_launch_at_startup(&self, enabled: bool) -> Result<(), String> {
        self.cfg.borrow_mut().local.launch_at_startup = enabled;
        Ok(())
    }
}

impl CapturePort for FakePortsImpl {
    fn toggle_pause(&self) -> bool {
        let next = !self.trace.paused.get();
        self.trace.paused.set(next);
        next
    }
    fn is_paused(&self) -> bool {
        self.trace.paused.get()
    }
    fn ignore_next_copy(&self) {
        self.trace.ignore_next.set(true);
    }
    fn is_ignore_next_copy_armed(&self) -> bool {
        self.trace.ignore_next.get()
    }
    fn remember_foreground_window(&self) {}
    fn current_foreground_target(&self) -> Option<ForegroundWindowToken> {
        self.trace.foreground_target.get()
    }
    fn last_foreground_app_name(&self) -> Option<String> {
        Some("FakeTarget".to_owned())
    }
}

impl PreviewCopyPort for FakePortsImpl {
    fn execute_raw_text_copy_only(&self, plain: String) -> Result<(), PlatformError> {
        self.trace.raw_copies.borrow_mut().push(plain);
        Ok(())
    }
    fn write_clipboard_with_copy_cue(
        &self,
        payload: &ClipboardPayload,
    ) -> Result<(), PlatformError> {
        if let ClipboardPayload::Text { plain } = payload {
            self.trace.raw_copies.borrow_mut().push(plain.clone());
        }
        Ok(())
    }
}

impl PastePort for FakePortsImpl {
    fn execute_checked_activation(
        &self,
        _kind: CheckedActivationKind,
        _precondition: ActivationPrecondition,
    ) -> ActivationOutcome {
        ActivationOutcome::Executed {
            stage2_enqueued: true,
        }
    }
    fn execute_paste(
        &self,
        _id: ClipItemId,
        _shift_held: bool,
        _copy_only: bool,
    ) -> Result<(), ClipboardXError> {
        Ok(())
    }
    fn execute_paste_with_mode(
        &self,
        _id: ClipItemId,
        _effective_plain: bool,
        _copy_only: bool,
    ) -> Result<(), ClipboardXError> {
        Ok(())
    }
    fn execute_raw_text_paste(&self, _plain: String) -> Result<(), PlatformError> {
        Ok(())
    }
    fn write_vault_secret_to_clipboard(
        &self,
        _id: cbx_domain::VaultEntryId,
        _field: cbx_domain::VaultCopyField,
        _epochs: (cbx_domain::DatasetEpoch, cbx_domain::VaultEpoch),
    ) -> Result<bool, cbx_domain::ClipboardXError> {
        Ok(true)
    }
    fn execute_vault_autofill(
        &self,
        _id: VaultEntryId,
        _action: AutofillAction,
        _epochs: (cbx_domain::DatasetEpoch, cbx_domain::VaultEpoch),
    ) {
    }
    fn execute_quick_paste_slot(
        &self,
        slot: u8,
        _target_override: Option<QuickPasteTargetOverride>,
    ) {
        self.trace.quick_slots.borrow_mut().push(slot);
    }
    fn pending_paste_handoff(&self) -> cbx_ipc::host::PasteHandoff {
        self.trace.paste_handoff.get()
    }
    fn dispatch_pending_auto_paste(
        &self,
        handoff: cbx_ipc::host::PasteHandoff,
        _target: Option<cbx_domain::ForegroundWindowToken>,
    ) {
        self.trace.dispatched_paste.borrow_mut().push(handoff);
    }
    fn discard_pending_auto_paste(&self, handoff: cbx_ipc::host::PasteHandoff) {
        self.trace.discarded_paste.borrow_mut().push(handoff);
    }
    fn publish_input_session(&self, _session: u64) {}
    fn restore_foreground_now(&self) {
        self.trace
            .foreground_restores
            .set(self.trace.foreground_restores.get() + 1);
    }
    fn restore_foreground_target_now(&self, target: Option<ForegroundWindowToken>) {
        self.trace.restored_paste_targets.borrow_mut().push(target);
        self.restore_foreground_now();
    }
    fn emit_paste_sound_cue_if_enabled(&self) {}
    fn commit_clip_usage(&self, _id: ClipItemId) {}
    fn paste_queue_snapshot(&self) -> PasteQueueSnapshot {
        self.trace.queue.borrow().snapshot()
    }
    fn reconcile_paste_queue(&self) {
        self.trace
            .reconcile_queue_calls
            .set(self.trace.reconcile_queue_calls.get() + 1);
    }
    fn advance_sequential_paste_queue(
        &self,
        expected: Option<cbx_ipc::host::QueuePasteGuard>,
    ) -> Result<QueueAdvanceOutcome, ClipboardXError> {
        self.trace.queue_guard.set(expected);
        if self.trace.fail_queue.get() {
            self.trace
                .toasts
                .borrow_mut()
                .push("synthetic queue failure".into());
            return Err(ClipboardXError::validation("queue unavailable"));
        }
        let outcome = self.trace.queue.borrow_mut().advance();
        if let QueueAdvanceOutcome::Advanced { item_id, .. }
        | QueueAdvanceOutcome::Completed { item_id, .. } = outcome
        {
            self.trace.deliveries.borrow_mut().push(item_id);
            let mut handoff = self.trace.paste_handoff.get();
            handoff.watermark = handoff.watermark.wrapping_add(1);
            self.trace.paste_handoff.set(handoff);
        }
        Ok(outcome)
    }
    fn toggle_sequential_queue_recording(&self) -> bool {
        false
    }
    fn clear_sequential_paste_queue(&self) {}
    fn enqueue_sequential_paste(&self, ordered_ids: Vec<ClipItemId>) -> usize {
        ordered_ids.len()
    }
    fn notify_clip_deleted_for_queue(&self, _id: ClipItemId) {}
}

impl HotkeyPort for FakePortsImpl {
    fn update_hotkey(&self, _slot: HotkeySlot, _new_spec: String) -> Result<(), String> {
        Ok(())
    }
    fn reset_default_hotkeys(&self) -> Result<(), String> {
        Ok(())
    }
    fn update_quick_paste_hotkey_prefix(
        &self,
        _next_prefix: QuickPasteHotkeyPrefix,
    ) -> Result<(), String> {
        Ok(())
    }
    fn is_hotkey_hook_active(&self) -> bool {
        false
    }
    fn last_hotkey_issue(&self) -> Option<String> {
        None
    }
    fn start_hotkey_capture(&self) -> Option<Box<dyn HotkeyCaptureSubscription>> {
        None
    }
    fn is_reserved_system_hotkey(&self, _spec: &str) -> bool {
        false
    }
    fn is_valid_hotkey_spec(&self, _spec: &str) -> bool {
        true
    }
}

struct FakeSyncService;
impl SyncService for FakeSyncService {
    fn load_credentials(&self) -> Result<Option<LoadedSyncCredentials>, StorageError> {
        Ok(None)
    }
    fn save_credentials(
        &self,
        _request: cbx_ipc::host::WebDavSyncRequest,
    ) -> Result<(), StorageError> {
        Ok(())
    }
    fn clear_credentials(&self) -> Result<(), StorageError> {
        Ok(())
    }
    fn test_webdav_connection(
        &self,
        _url: String,
        _user: String,
        _pw: Zeroizing<String>,
        _dir: String,
    ) -> Result<(), ClipboardXError> {
        Ok(())
    }
    fn run_manual_webdav_sync(
        &self,
        _request: WebDavSyncRequest,
    ) -> Result<SyncRunReport, SyncRunFailure> {
        Ok(SyncRunReport::default())
    }
}

impl SyncPort for FakePortsImpl {
    fn webdav_sync_ui_snapshot(&self) -> WebDavSyncUiSnapshot {
        WebDavSyncUiSnapshot {
            enabled_and_configured: false,
            is_syncing: false,
            last_status: None,
        }
    }
    fn load_last_webdav_sync_status(&self) -> Option<WebDavSyncStatusRecord> {
        None
    }
    fn load_sync_credentials(&self) -> Result<Option<LoadedSyncCredentials>, StorageError> {
        Ok(None)
    }
    fn trigger_manual_webdav_sync(&self, _emit_toast: bool) -> bool {
        false
    }
    fn notify_sync_config_changed(&self) {}
    fn invalidate_webdav_sync_caches(&self) {}
    fn notify_panel_summoned_for_sync(&self) {
        self.trace.sync_summons.update(|count| count + 1);
    }
    fn notify_sync_recovery(&self) {}
    fn has_in_flight_sync(&self) -> bool {
        false
    }
    fn enter_sync_operation(&self) -> ModalDialogGuard {
        ModalDialogGuard::acquire(Arc::new(std::sync::atomic::AtomicUsize::new(0)))
    }
    fn sync_service(&self) -> Arc<dyn SyncService> {
        Arc::new(FakeSyncService)
    }
    fn record_manual_webdav_sync_outcome(
        &self,
        _result: Result<SyncRunReport, &SyncRunFailure>,
    ) -> WebDavSyncStatusRecord {
        WebDavSyncStatusRecord::default()
    }
    fn start_lan_drop(
        &self,
        _config: LanDropConfig,
        _on_received: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Box<dyn LanDropSession>, String> {
        Err("not started in fake".to_owned())
    }
}

struct FakeOcrInstaller;
impl OcrPluginInstaller for FakeOcrInstaller {
    fn install_from_local_zip(&self, _zip: &Path) -> Result<InstalledOcrPlugin, ClipboardXError> {
        Err(ClipboardXError::validation("unsupported in fake"))
    }
    fn verify_integrity(&self, _plugin: &InstalledOcrPlugin) -> Result<String, String> {
        Ok("0".repeat(64))
    }
}

impl OcrPort for FakePortsImpl {
    fn list_ocr_plugins(&self) -> Vec<InstalledOcrPlugin> {
        Vec::new()
    }
    fn ocr_plugin_installer(&self) -> Arc<dyn OcrPluginInstaller> {
        Arc::new(FakeOcrInstaller)
    }
    fn begin_ocr_plugin_change(&self) {}
    fn finish_ocr_plugin_install(
        &self,
        install_res: Result<InstalledOcrPlugin, ClipboardXError>,
    ) -> Result<InstalledOcrPlugin, ClipboardXError> {
        install_res
    }
    fn uninstall_ocr_plugin(&self, _plugin_id: &str) -> Result<(), ClipboardXError> {
        Ok(())
    }
    fn ocr_download_status(&self) -> OcrDownloadStatus {
        OcrDownloadStatus::Idle
    }
    fn clear_ocr_download_error(&self) {}
    fn download_rapidocr_async(&self) {}
    fn supports_automatic_rapidocr_download(&self) -> bool {
        false
    }
    fn native_ocr_available(&self) -> bool {
        false
    }
    fn native_ocr_short_name(&self) -> &'static str {
        "FakeOCR"
    }
    fn active_ocr_short_name(&self) -> String {
        "FakeOCR".to_owned()
    }
    fn has_available_ocr_engine(&self) -> bool {
        false
    }
    fn is_ocr_running(&self, _id: ClipItemId) -> bool {
        false
    }
    fn has_in_flight_ocr(&self) -> bool {
        false
    }
    fn trigger_ocr_now(&self, _id: ClipItemId) {}
}

impl UpdatePort for FakePortsImpl {
    fn update_status(&self) -> UpdateStatus {
        UpdateStatus::Idle
    }
    fn has_ready_update(&self) -> bool {
        false
    }
    fn is_update_banner_dismissed(&self) -> bool {
        false
    }
    fn self_update_strategy(&self) -> SelfUpdateStrategy {
        SelfUpdateStrategy::ExternalManual
    }
    fn check_updates_manual(&self) {}
    fn download_update_async(&self, _info: UpdateReleaseInfo) {}
    fn apply_staged_update_and_handoff(&self) -> Result<bool, ClipboardXError> {
        Ok(false)
    }
    fn ignore_update_version(&self, _version: &str) {}
    fn open_external_release_page(&self, _release_url: &str) -> bool {
        false
    }
}

impl DataPort for FakePortsImpl {
    fn storage_breakdown(&self) -> StorageBreakdown {
        StorageBreakdown::default()
    }
    fn data_dir(&self) -> &Path {
        Path::new(".")
    }
    fn updates_dir(&self) -> &Path {
        Path::new(".")
    }
    fn backup_dir(&self) -> PathBuf {
        PathBuf::from(".")
    }
    fn data_dir_source(&self) -> DataDirSource {
        DataDirSource::OsDefault
    }
    fn app_paths_snapshot(&self) -> AppPaths {
        AppPaths::from_root(PathBuf::from("."))
    }
    fn stage_storage_switch_and_relaunch(
        &self,
        _plan: &PlannedStorageSwitch,
    ) -> Result<(), ClipboardXError> {
        Ok(())
    }
    fn apply_imported_cbx_preferences(
        &self,
        _source_os: Option<OsKind>,
        _restored_cfg_opt: Option<PortablePreferences>,
    ) {
    }
    fn open_logs_directory(&self) -> Result<(), ClipboardXError> {
        Ok(())
    }
    fn copy_diagnostic_report_to_clipboard(&self) -> Result<(), ClipboardXError> {
        Ok(())
    }
    fn reclaim_storage_memory(&self) {}
    fn default_ditto_db_path(&self) -> Option<PathBuf> {
        None
    }
    fn transient_cache_pruner(&self) -> Arc<dyn Fn() -> u64 + Send + Sync> {
        Arc::new(|| 0)
    }
}

struct FakeVaultAuth;
impl VaultAuthService for FakeVaultAuth {
    fn try_unlock_vault_trusted(
        &self,
        _ticket: cbx_domain::VaultAuthTicket,
    ) -> Result<VaultAsyncAuthOutcome, VaultFailureKind> {
        Ok(VaultAsyncAuthOutcome::NotUnlocked)
    }
    fn unlock_or_init_vault_with_passphrase(
        &self,
        _ticket: cbx_domain::VaultAuthTicket,
        _passphrase: Zeroizing<Vec<u8>>,
    ) -> Result<VaultAsyncAuthOutcome, VaultFailureKind> {
        Ok(VaultAsyncAuthOutcome::NotUnlocked)
    }
    fn change_vault_policy(
        &self,
        _ticket: cbx_domain::VaultAuthTicket,
        _target: cbx_domain::VaultUnlockPolicy,
    ) -> Result<cbx_domain::VaultPolicyChangeOutcome, ClipboardXError> {
        Ok(cbx_domain::VaultPolicyChangeOutcome::CredentialUnavailable)
    }
}

impl VaultSessionPort for FakePortsImpl {
    fn supports_trusted_vault_keyring(&self) -> bool {
        false
    }

    fn begin_vault_auth_ticket(
        &self,
        origin: cbx_domain::VaultAuthOrigin,
    ) -> cbx_domain::VaultAuthTicket {
        cbx_domain::VaultAuthTicket {
            origin,
            accepted_lock_gen: 0,
            accepted_dataset_epoch: cbx_domain::DatasetEpoch(1),
            accepted_vault_epoch: cbx_domain::VaultEpoch(1),
        }
    }
    fn auth_service(&self) -> Arc<dyn VaultAuthService> {
        Arc::new(FakeVaultAuth)
    }
    fn lock_vault_session_with_reason(
        &self,
        _reason: cbx_domain::VaultLockReason,
    ) -> Result<(), ClipboardXError> {
        Ok(())
    }
    fn vault_lock_reason(&self) -> cbx_domain::VaultLockReason {
        cbx_domain::VaultLockReason::InitialEntry
    }
    fn reset_vault_session(&self) -> Result<(), ClipboardXError> {
        Ok(())
    }
    fn prepare_vault_passphrase_change(&self) -> VaultPassphraseChangePlan {
        VaultPassphraseChangePlan {
            has_passphrase: false,
            unlocked: false,
            cache_trusted: false,
        }
    }
}

impl ToastPort for FakePortsImpl {
    fn push_toast(&self, message: String) {
        self.trace.toasts.borrow_mut().push(message);
    }
}

impl ShellPort for FakePortsImpl {
    fn notify_ui(&self, event: UiEvent) {
        self.trace.ui_events_posted.borrow_mut().push(event);
    }
    fn take_pending_toast(&self) -> Option<String> {
        self.trace.toasts.borrow_mut().pop()
    }
    fn has_active_modal_dialog(&self) -> bool {
        false
    }
    fn enter_modal_dialog(&self) -> ModalDialogGuard {
        ModalDialogGuard::acquire(Arc::new(std::sync::atomic::AtomicUsize::new(0)))
    }
    fn shutdown_gracefully(&self) {
        self.trace
            .shutdown_calls
            .set(self.trace.shutdown_calls.get() + 1);
    }
    fn capabilities(&self) -> PlatformCapabilities {
        self.capability_queries
            .set(self.capability_queries.get() + 1);
        self.capabilities.borrow().clone()
    }
    fn open_in_external_editor(&self, _id: ClipItemId) {}
    fn has_active_external_editor(&self) -> bool {
        false
    }
    fn mark_trigger_hidden(&self) {
        self.trace
            .trigger_hidden
            .set(self.trace.trigger_hidden.get() + 1);
    }
    fn mark_trigger_shown(&self) {
        self.trace
            .trigger_shown
            .set(self.trace.trigger_shown.get() + 1);
    }
}

impl ShellControlPort for FakePortsImpl {
    fn drain_ui_events(&self) -> Vec<UiEvent> {
        self.trace.queued_ui_events.borrow_mut().drain(..).collect()
    }
    fn set_ui_wakeup(&self, _wakeup: Arc<dyn Fn() + Send + Sync>) {}
    fn poll_tray_action(&self) -> Option<TrayAction> {
        self.trace.queued_tray_actions.borrow_mut().pop_front()
    }
    fn has_tray(&self) -> bool {
        true
    }
    fn ensure_tray_created(&self) -> bool {
        true
    }
    fn destroy_tray(&self) {}
    fn sync_tray_labels(&self) {}
    fn has_degraded_background_supervisors(&self) -> bool {
        false
    }
    fn poll_background_supervisors(&self) -> bool {
        false
    }
    fn trigger_mark_hidden(&self) {
        self.trace
            .trigger_hidden
            .set(self.trace.trigger_hidden.get() + 1);
    }
    fn trigger_mark_shown(&self) {
        self.trace
            .trigger_shown
            .set(self.trace.trigger_shown.get() + 1);
    }
    fn trigger_mark_interacted(&self) {}
    fn trigger_hold_watch_state(&self) -> (bool, Option<u64>) {
        (false, None)
    }
    fn trigger_active_session(&self) -> Option<u64> {
        None
    }
    fn trigger_disarm_hold_session(&self) {}
    fn poll_hotkey_tick(
        &self,
        _panel_visible: bool,
    ) -> (Option<HotkeyEventKind>, HotkeyTriggerDecision) {
        match self.trace.queued_hotkey_ticks.borrow_mut().pop_front() {
            Some((ev, dec)) => (Some(ev), dec),
            None => (None, HotkeyTriggerDecision::None),
        }
    }
    fn trigger_on_hotkey_release(
        &self,
        _session: u64,
        _mode: HotkeyTriggerMode,
        _main_key_held: bool,
        _modifier_held: bool,
        _hold_threshold_ms: u64,
        _occurred_at: Instant,
    ) -> HotkeyTriggerDecision {
        HotkeyTriggerDecision::None
    }
}

struct FakeDesktopPort;
impl DesktopPort for FakeDesktopPort {
    fn cursor_screen_pos(&self) -> Option<ScreenPoint> {
        Some((120, 120))
    }
    fn monitor_work_area_at(&self, _x: i32, _y: i32) -> Option<ScreenRect> {
        Some((0, 0, 1920, 1080))
    }
    fn monitor_scale_factor_at(&self, _x: i32, _y: i32) -> Option<f32> {
        Some(1.0)
    }
    fn is_left_mouse_button_down(&self) -> bool {
        false
    }
    fn is_any_mouse_button_down(&self) -> bool {
        false
    }
    fn supports_screen_color_picker(&self) -> bool {
        false
    }
    fn sample_cursor_pixel_grid(&self, _radius: u32) -> Option<ScreenPixelGrid> {
        None
    }
    fn sample_screen_pixel_grid(&self, _x: i32, _y: i32, _radius: u32) -> Option<ScreenPixelGrid> {
        None
    }
    fn is_own_process_foreground(&self) -> bool {
        true
    }
    fn is_cursor_over_main_window(&self) -> Option<bool> {
        Some(false)
    }
    fn list_running_desktop_apps(&self) -> Vec<String> {
        vec!["FakeApp".to_owned()]
    }
    fn open_external_url(&self, _url: &str) -> Result<(), PlatformError> {
        Ok(())
    }
    fn reveal_file_in_os(&self, _raw_path: &str) -> Result<(), PlatformError> {
        Ok(())
    }
    fn open_accessibility_settings(&self) -> Result<(), PlatformError> {
        Ok(())
    }
    fn show_native_confirm_dialog(
        &self,
        _title: &str,
        _message: &str,
        _confirm_label: &str,
    ) -> std::io::Result<bool> {
        Ok(false)
    }
    fn play_sound_cue(&self, _cue: SoundCue) {}
    fn trim_allocator_caches(&self) {}
    fn install_desktop_companion_bridge(
        &self,
    ) -> Result<CompanionBridgeInstallReport, PlatformError> {
        Err(PlatformError::unsupported("fake"))
    }
    fn supports_native_win_v_takeover(&self) -> bool {
        false
    }
    fn is_native_win_v_takeover_enabled(&self) -> bool {
        false
    }
    fn set_native_win_v_takeover(&self, _enabled: bool) -> Result<(), PlatformError> {
        Ok(())
    }
    fn set_main_window_capture_protection(&self, _enabled: bool) -> bool {
        true
    }
    fn set_main_window_no_activate_click(&self, _enabled: bool) {}
    fn hand_off_typed_char(&self, _ch: char) -> bool {
        false
    }
    fn start_native_drag_with_badge(
        &self,
        _data: &NativeDragData,
        _badge: Option<&NativeDragBadgeVisual>,
    ) -> NativeDragOutcome {
        NativeDragOutcome::Cancelled
    }
    fn write_temp_drag_png(&self, _png_bytes: &[u8], _file_stem: &str) -> std::io::Result<PathBuf> {
        Ok(PathBuf::from("fake.png"))
    }
    fn is_native_drag_active(&self) -> bool {
        false
    }
}

pub(crate) struct FakeBackgroundHistory {
    snapshot: Arc<Mutex<Arc<HistoryProjection>>>,
    pub(crate) query_requests: Arc<Mutex<Vec<String>>>,
    favorite_toggles: Arc<Mutex<Vec<ClipItemId>>>,
    pub(crate) ui_visible: Arc<Mutex<Vec<bool>>>,
    shutdown_count: Arc<std::sync::atomic::AtomicUsize>,
}

impl HistoryQueryPort for FakeBackgroundHistory {
    fn render_snapshot(&self) -> Arc<HistoryProjection> {
        self.snapshot
            .lock()
            .map(|g| Arc::clone(&g))
            .unwrap_or_else(|_| Arc::new(HistoryProjection::default()))
    }
    fn first_screen_projection(&self) -> Arc<FirstScreenProjection> {
        let snap = self.render_snapshot();
        Arc::new(FirstScreenProjection {
            dataset_epoch: snap.dataset_epoch,
            vault_epoch: snap.vault_epoch,
            privacy_epoch: snap.privacy_epoch,
            clips: Arc::clone(&snap.clips),
            total_clip_count: snap.total_clip_count,
            confirmed: true,
            ..Default::default()
        })
    }
    fn execute_query(&self, request: QueryRequest) -> QueryOutcome {
        if let Ok(mut g) = self.query_requests.lock() {
            g.push(request.filter.search_query.clone());
        }
        QueryOutcome::Applied(self.render_snapshot())
    }
    fn set_filter(&self, _filter: ViewFilterState) -> Result<(), ClipboardXError> {
        Ok(())
    }
    fn load_cold_clip(&self, id: ClipItemId) -> Result<ClipItem, ClipboardXError> {
        let summary = sample_clip_summary(id.0, "fake-cold-clip");
        Ok(ClipItem {
            full_text: summary.preview_text.clone(),
            summary,
            formats: Vec::new(),
        })
    }
    fn load_preview_source(
        &self,
        _id: cbx_domain::ClipItemId,
        _hash: String,
    ) -> Result<Option<Vec<u8>>, cbx_domain::ClipboardXError> {
        Ok(None)
    }
    fn load_blob_png(&self, _blob_ref: String) -> Result<Vec<u8>, ClipboardXError> {
        Err(ClipboardXError::validation("no blob in fake"))
    }
    fn locate_clip_timeline_index(
        &self,
        _id: ClipItemId,
        _tab: FilterTab,
    ) -> Result<Option<usize>, ClipboardXError> {
        Ok(Some(0))
    }
    fn query_unprotected_ids_for_filter(
        &self,
        _filter: ViewFilterState,
    ) -> Result<Vec<ClipItemId>, ClipboardXError> {
        Ok(Vec::new())
    }
}

impl HistoryCommandPort for FakeBackgroundHistory {
    fn load_paste_payload(
        &self,
        _id: ClipItemId,
        _plain_text_only: bool,
    ) -> Result<ClipboardPayload, ClipboardXError> {
        Ok(ClipboardPayload::Text {
            plain: "fake".to_owned(),
        })
    }
    fn ingest_event(
        &self,
        _event: CapturedClipboardEvent,
    ) -> Result<Option<ClipItemId>, ClipboardXError> {
        Ok(Some(ClipItemId(1)))
    }
    fn create_text_item(
        &self,
        _text: String,
        _alias: String,
        _group_id: Option<GroupId>,
    ) -> Result<ClipItemId, ClipboardXError> {
        Ok(ClipItemId(1))
    }
    fn capture_undo_snapshot(
        &self,
        _id: ClipItemId,
        _max_blob_bytes: usize,
    ) -> Result<Option<DeletedClipSnapshot>, ClipboardXError> {
        Ok(None)
    }
    fn execute_delete_item(&self, cmd: DeleteItemCommand) -> WriteOutcome<DeleteItemSummary> {
        WriteOutcome::Committed {
            value: DeleteItemSummary {
                deleted_id: cmd.id,
                was_top_pinned: false,
            },
            command_id: CommandId(1),
            data_revision: DataRevision(1),
            projection_revision: ProjectionRevision(1),
            cleanup_warning: None,
        }
    }
    fn execute_create_text(&self, _cmd: CreateTextCommand) -> WriteOutcome<ClipItemId> {
        WriteOutcome::Committed {
            value: ClipItemId(1),
            command_id: CommandId(1),
            data_revision: DataRevision(1),
            projection_revision: ProjectionRevision(1),
            cleanup_warning: None,
        }
    }
    fn execute_update_item_text(&self, cmd: UpdateItemTextCommand) -> WriteOutcome<ClipItemId> {
        WriteOutcome::Committed {
            value: cmd.id,
            command_id: CommandId(1),
            data_revision: DataRevision(1),
            projection_revision: ProjectionRevision(1),
            cleanup_warning: None,
        }
    }
    fn execute_pin_item(&self, _cmd: PinItemCommand) -> WriteOutcome<Option<i64>> {
        WriteOutcome::Committed {
            value: Some(1),
            command_id: CommandId(1),
            data_revision: DataRevision(1),
            projection_revision: ProjectionRevision(1),
            cleanup_warning: None,
        }
    }
    fn execute_delete_items_batch(
        &self,
        _cmd: BatchDeleteCommand,
    ) -> WriteOutcome<BatchDeleteOutcome> {
        WriteOutcome::Committed {
            value: (0, Vec::new()),
            command_id: CommandId(1),
            data_revision: DataRevision(1),
            projection_revision: ProjectionRevision(1),
            cleanup_warning: None,
        }
    }
    fn execute_restore_deleted_batch(
        &self,
        _cmd: RestoreDeletedBatchCommand,
    ) -> WriteOutcome<BatchRestoreOutcome> {
        WriteOutcome::Committed {
            value: BatchRestoreOutcome::from_items(Vec::new()),
            command_id: CommandId(1),
            data_revision: DataRevision(1),
            projection_revision: ProjectionRevision(1),
            cleanup_warning: None,
        }
    }
    fn delete_items_batch(
        &self,
        _ids: Vec<ClipItemId>,
        _undo_budget: Option<UndoCaptureBudget>,
    ) -> Result<BatchDeleteOutcome, ClipboardXError> {
        Ok((0, Vec::new()))
    }
    fn restore_deleted_items_batch(
        &self,
        _snapshots: Vec<DeletedClipSnapshot>,
    ) -> Result<BatchRestoreOutcome, ClipboardXError> {
        Ok(BatchRestoreOutcome::from_items(Vec::new()))
    }
    fn pin_item(&self, _id: ClipItemId) -> Result<i64, ClipboardXError> {
        Ok(1)
    }
    fn unpin_item(&self, _id: ClipItemId) -> Result<bool, ClipboardXError> {
        Ok(true)
    }
    fn move_pinned_item(
        &self,
        _id: ClipItemId,
        _direction: PinMoveDirection,
    ) -> Result<Option<i64>, ClipboardXError> {
        Ok(None)
    }
    fn move_pinned_to(
        &self,
        _id: ClipItemId,
        _target_index: usize,
    ) -> Result<Option<i64>, ClipboardXError> {
        Ok(None)
    }
    fn toggle_favorite(&self, id: ClipItemId) -> Result<bool, ClipboardXError> {
        if let Ok(mut g) = self.favorite_toggles.lock() {
            g.push(id);
        }
        Ok(true)
    }
    fn update_alias(&self, _id: ClipItemId, _alias: String) -> Result<(), ClipboardXError> {
        Ok(())
    }
    fn set_derived_text(
        &self,
        _id: ClipItemId,
        _derived_text: Option<String>,
    ) -> Result<(), ClipboardXError> {
        Ok(())
    }
    fn add_item_tag(&self, _id: ClipItemId, _tag: String) -> Result<Vec<String>, ClipboardXError> {
        Ok(Vec::new())
    }
    fn add_item_tags(
        &self,
        _id: ClipItemId,
        tags: Vec<String>,
    ) -> Result<Vec<String>, ClipboardXError> {
        Ok(tags)
    }
    fn remove_item_tag(
        &self,
        _id: ClipItemId,
        _tag: String,
    ) -> Result<Vec<String>, ClipboardXError> {
        Ok(Vec::new())
    }
    fn create_group(&self, _name: String) -> Result<GroupId, ClipboardXError> {
        Ok(GroupId(1))
    }
    fn rename_group(&self, _id: GroupId, new_name: String) -> Result<String, ClipboardXError> {
        Ok(new_name)
    }
    fn delete_group(&self, _id: GroupId) -> Result<(), ClipboardXError> {
        Ok(())
    }
    fn assign_group(
        &self,
        _item_id: ClipItemId,
        _group_id: Option<GroupId>,
    ) -> Result<(), ClipboardXError> {
        Ok(())
    }
    fn assign_group_batch(
        &self,
        ids: Vec<ClipItemId>,
        _group_id: Option<GroupId>,
    ) -> Result<usize, ClipboardXError> {
        Ok(ids.len())
    }
}

#[path = "headless_decoupled_fakes_vault.rs"]
mod vault_data;

impl HistoryMaintenancePort for FakeBackgroundHistory {
    fn maintenance_status(&self) -> HistoryMaintenanceStatus {
        HistoryMaintenanceStatus::from_snapshot(&self.render_snapshot(), 0)
    }
    fn rebuild_projections(&self) -> Result<ProjectionRevision, ClipboardXError> {
        Ok(ProjectionRevision(1))
    }
    fn apply_vault_passphrase_change(
        &self,
        _plan: VaultPassphraseChangePlan,
        _current: &[u8],
        _next: &[u8],
    ) -> Result<(), VaultFailureKind> {
        Ok(())
    }
    fn export_cbx(
        &self,
        _path: &Path,
        _passphrase: Option<&[u8]>,
    ) -> Result<CbxExportStats, ClipboardXError> {
        Ok(CbxExportStats {
            history_exported: 0,
            groups_exported: 0,
            vault_exported: 0,
            vault_skipped_unencrypted: false,
            vault_skipped_locked: false,
            blobs_exported: 0,
            encrypted: false,
            config_exported: false,
        })
    }
    fn import_cbx(
        &self,
        _path: &Path,
        _passphrase: Option<&[u8]>,
    ) -> Result<(CbxImportStats, Option<PortablePreferences>), ClipboardXError> {
        Ok((
            CbxImportStats {
                history_imported: 0,
                history_skipped_duplicates: 0,
                groups_created: 0,
                vault_imported: 0,
                vault_skipped_duplicates: 0,
                encrypted: false,
                config_imported: false,
                source_os: None,
                dangling_blob_refs_cleared: 0,
            },
            None,
        ))
    }
    fn begin_ditto_import(&self, _path: &Path) -> Result<Box<dyn DittoImportRun>, ClipboardXError> {
        Err(ClipboardXError::validation("no ditto in fake"))
    }
    fn prune_retention(&self) -> Result<usize, ClipboardXError> {
        Ok(0)
    }
    fn reclaim_disk_space(&self) -> Result<DiskReclaimOutcome, ClipboardXError> {
        Ok(DiskReclaimOutcome::default())
    }
    fn clear_unprotected(&self) -> Result<usize, ClipboardXError> {
        Ok(0)
    }
    fn restore_all_pending_eviction(&self) -> Result<usize, ClipboardXError> {
        Ok(0)
    }
    fn purge_pending_eviction_now(&self) -> Result<usize, ClipboardXError> {
        Ok(0)
    }
}

impl EngineLifecyclePort for FakeBackgroundHistory {
    fn set_ui_visible(&self, visible: bool) {
        if let Ok(mut g) = self.ui_visible.lock() {
            g.push(visible);
        }
    }
    fn sync_barrier(&self) -> Result<(), ClipboardXError> {
        Ok(())
    }
    fn shutdown(&self) {
        self.shutdown_count
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
    }
}

pub(crate) fn build_fake_bundles(
    items: Vec<ClipSummary>,
) -> (
    Rc<FakePortsImpl>,
    Arc<FakeBackgroundHistory>,
    ShellControllerPorts,
) {
    let fake = FakePortsImpl::new();
    let bg = Arc::new(FakeBackgroundHistory {
        snapshot: Arc::new(Mutex::new(sample_snapshot(items))),
        query_requests: Arc::clone(&fake.shared_query_requests),
        favorite_toggles: Arc::clone(&fake.shared_favorite_toggles),
        ui_visible: Arc::clone(&fake.shared_ui_visible),
        shutdown_count: Arc::clone(&fake.shared_shutdown),
    });
    let desktop: Arc<dyn DesktopPort> = Arc::new(FakeDesktopPort);
    let platform = Arc::new(PlatformBundle::detect());

    let query = QueryCapability::new(Arc::clone(&bg) as Arc<dyn HistoryQueryPort>);
    let commands = CommandCapability::new(
        Rc::clone(&fake) as Rc<dyn PastePort>,
        Arc::clone(&bg) as Arc<dyn HistoryCommandPort>,
    );
    let vault = VaultCapability::new(
        Rc::clone(&fake) as Rc<dyn VaultSessionPort>,
        Arc::clone(&bg) as Arc<dyn VaultDataPort>,
    );
    let preview = PreviewCapability::new(
        Rc::clone(&fake) as Rc<dyn PreviewConfigPort>,
        Rc::clone(&fake) as Rc<dyn PreviewCopyPort>,
        Rc::clone(&fake) as Rc<dyn ToastPort>,
    );
    let settings_cap = SettingsCapability::new(SettingsPorts {
        config: Rc::clone(&fake) as Rc<dyn ConfigPort>,
        hotkeys: Rc::clone(&fake) as Rc<dyn HotkeyPort>,
        sync: Rc::clone(&fake) as Rc<dyn SyncPort>,
        ocr: Rc::clone(&fake) as Rc<dyn OcrPort>,
        updates: Rc::clone(&fake) as Rc<dyn UpdatePort>,
        data: Rc::clone(&fake) as Rc<dyn DataPort>,
        vault_session: Rc::clone(&fake) as Rc<dyn VaultSessionPort>,
        maintenance: Arc::clone(&bg) as Arc<dyn HistoryMaintenancePort>,
    });
    let lifecycle = LifecycleCapability::new(
        Rc::clone(&fake) as Rc<dyn ShellPort>,
        Arc::clone(&bg) as Arc<dyn EngineLifecyclePort>,
    );

    let bg_rebuild = Arc::clone(&bg);
    let bg_reclaim = Arc::clone(&bg);
    let bg_clear = Arc::clone(&bg);
    let history_ports = HistoryPanelPorts {
        query: query.clone(),
        commands,
        vault,
        capture: Rc::clone(&fake) as Rc<dyn CapturePort>,
        config: Rc::clone(&fake) as Rc<dyn ConfigPort>,
        sync: Rc::clone(&fake) as Rc<dyn SyncPort>,
        ocr: Rc::clone(&fake) as Rc<dyn OcrPort>,
        updates: Rc::clone(&fake) as Rc<dyn UpdatePort>,
        shell: Rc::clone(&fake) as Rc<dyn ShellPort>,
        desktop: Arc::clone(&desktop),
        backup_dir: Rc::new(|| PathBuf::from(".")),
        rebuild_projections: Arc::new(move || bg_rebuild.rebuild_projections()),
        reclaim_disk_space: Arc::new(move || bg_reclaim.reclaim_disk_space()),
        clear_unprotected: Arc::new(move || bg_clear.clear_unprotected()),
    };

    let fake_reconcile = Rc::clone(&fake);
    let settings_ports = SettingsViewPorts {
        settings: settings_cap,
        lifecycle: lifecycle.clone(),
        desktop: Arc::clone(&desktop),
        copy: Rc::clone(&fake) as Rc<dyn PreviewCopyPort>,
        reconcile_paste_queue: Rc::new(move || fake_reconcile.reconcile_paste_queue()),
    };

    let workspace = WorkspacePorts {
        config: Rc::clone(&fake) as Rc<dyn ConfigPort>,
        capture: Rc::clone(&fake) as Rc<dyn CapturePort>,
        paste: Rc::clone(&fake) as Rc<dyn PastePort>,
        sync: Rc::clone(&fake) as Rc<dyn SyncPort>,
        query: query.clone(),
        lifecycle: lifecycle.clone(),
        desktop: Arc::clone(&desktop),
        history: Rc::new(move || history_ports.clone()),
        settings: Rc::new(move || settings_ports.clone()),
    };

    let view_ports = ShellViewPorts::new(
        preview,
        Rc::clone(&fake) as Rc<dyn CapturePort>,
        Rc::clone(&fake) as Rc<dyn PastePort>,
        Rc::clone(&fake) as Rc<dyn OcrPort>,
        Arc::clone(&platform),
    );

    let shell_ports = ShellControllerPorts {
        control: Rc::clone(&fake) as Rc<dyn ShellControlPort>,
        config: Rc::clone(&fake) as Rc<dyn ConfigPort>,
        capture: Rc::clone(&fake) as Rc<dyn CapturePort>,
        paste: Rc::clone(&fake) as Rc<dyn PastePort>,
        copy: Rc::clone(&fake) as Rc<dyn PreviewCopyPort>,
        sync: Rc::clone(&fake) as Rc<dyn SyncPort>,
        data: Rc::clone(&fake) as Rc<dyn DataPort>,
        query,
        lifecycle,
        desktop,
        platform,
        workspace,
        view_ports,
    };

    (fake, bg, shell_ports)
}
