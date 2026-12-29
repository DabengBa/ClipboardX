//! One-way type-erasing projections from a full [`HostPorts`] composition root into narrow
//! capability trait objects.
//!
//! Each projection returns a minimal trait object (`Rc<dyn NarrowPort>` or `Arc<dyn NarrowPort>`)
//! without exposing [`HostPorts`] or any upward downcast path.

use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use cbx_config::{AppPaths, DataDirSource, PlannedStorageSwitch};
use cbx_domain::{
    ActivationOutcome, ActivationPrecondition, AppConfig, AppPasteRule, AutofillAction,
    CheckedActivationKind, ClipItemId, ClipboardPayload, ClipboardXError, ForegroundWindowToken,
    HotkeyCaptureSubscription, InstalledOcrPlugin, LanDropConfig, OsKind, PlatformCapabilities,
    PlatformError, PortablePreferences, QuickPasteHotkeyPrefix, QuickPasteTargetOverride,
    SelfUpdateStrategy, StorageError, SyncRunReport, UpdateReleaseInfo, VaultEntryId,
    VaultPassphraseChangePlan, WebDavSyncStatusRecord,
};
use cbx_shell_fsm::{PasteQueueSnapshot, QueueAdvanceOutcome};

use super::{
    CapturePort, ConfigPort, DataPort, EngineLifecyclePort, HistoryCommandPort,
    HistoryMaintenancePort, HistoryQueryPort, HostPorts, HotkeyPort, HotkeySlot, LanDropSession,
    LoadedSyncCredentials, ModalDialogGuard, OcrDownloadStatus, OcrPluginInstaller, OcrPort,
    PastePort, PreviewConfigPort, PreviewCopyPort, ShellPort, StorageBreakdown, SyncPort,
    SyncRunFailure, SyncService, ToastPort, UiEvent, UpdatePort, UpdateStatus, VaultAuthService,
    VaultDataPort, VaultSessionPort, WebDavSyncUiSnapshot,
};

struct HostProjection(Rc<dyn HostPorts>);

impl PreviewConfigPort for HostProjection {
    fn snapshot_config(&self) -> Arc<AppConfig> {
        self.0.config().snapshot_config()
    }

    fn persist_hover_zoom_steps(&self, is_image: bool, steps: i32) {
        self.0.config().persist_hover_zoom_steps(is_image, steps);
    }
}

impl ConfigPort for HostProjection {
    fn update_config_with(&self, mutator: &mut dyn FnMut(&mut AppConfig)) -> AppConfig {
        self.0.config().update_config_with(mutator)
    }

    fn mutate_app_paste_rules_with(&self, mutator: &mut dyn FnMut(&mut Vec<AppPasteRule>)) {
        self.0.config().mutate_app_paste_rules_with(mutator);
    }

    fn flush_pending_config(&self) {
        self.0.config().flush_pending_config();
    }

    fn set_compact_mode(&self, compact: bool) {
        self.0.config().set_compact_mode(compact);
    }

    fn persist_window_width(&self, is_slim: bool, width: Option<f32>) {
        self.0.config().persist_window_width(is_slim, width);
    }

    fn persist_window_height(&self, height: Option<f32>) {
        self.0.config().persist_window_height(height);
    }

    fn persist_window_origin(&self, origin: (i32, i32)) {
        self.0.config().persist_window_origin(origin);
    }

    fn set_launch_at_startup(&self, enabled: bool) -> Result<(), String> {
        self.0.config().set_launch_at_startup(enabled)
    }
}

impl PreviewCopyPort for HostProjection {
    fn execute_raw_text_copy_only(&self, plain: String) -> Result<(), PlatformError> {
        self.0.paste().execute_raw_text_copy_only(plain)
    }

    fn write_clipboard_with_copy_cue(
        &self,
        payload: &ClipboardPayload,
    ) -> Result<(), PlatformError> {
        self.0.paste().write_clipboard_with_copy_cue(payload)
    }
}

impl PastePort for HostProjection {
    fn execute_checked_activation(
        &self,
        kind: CheckedActivationKind,
        precondition: ActivationPrecondition,
    ) -> ActivationOutcome {
        self.0
            .paste()
            .execute_checked_activation(kind, precondition)
    }

    fn execute_paste(
        &self,
        id: ClipItemId,
        shift_held: bool,
        copy_only: bool,
    ) -> Result<(), ClipboardXError> {
        self.0.paste().execute_paste(id, shift_held, copy_only)
    }

    fn execute_paste_with_mode(
        &self,
        id: ClipItemId,
        effective_plain: bool,
        copy_only: bool,
    ) -> Result<(), ClipboardXError> {
        self.0
            .paste()
            .execute_paste_with_mode(id, effective_plain, copy_only)
    }

    fn execute_raw_text_paste(&self, plain: String) -> Result<(), PlatformError> {
        self.0.paste().execute_raw_text_paste(plain)
    }

    fn write_vault_secret_to_clipboard(
        &self,
        id: VaultEntryId,
        field: cbx_domain::VaultCopyField,
        epochs: (cbx_domain::DatasetEpoch, cbx_domain::VaultEpoch),
    ) -> Result<bool, ClipboardXError> {
        self.0
            .paste()
            .write_vault_secret_to_clipboard(id, field, epochs)
    }

    fn execute_vault_autofill(
        &self,
        id: VaultEntryId,
        action: AutofillAction,
        epochs: (cbx_domain::DatasetEpoch, cbx_domain::VaultEpoch),
    ) {
        self.0.paste().execute_vault_autofill(id, action, epochs);
    }

    fn execute_quick_paste_slot(
        &self,
        slot: u8,
        target_override: Option<QuickPasteTargetOverride>,
    ) {
        self.0
            .paste()
            .execute_quick_paste_slot(slot, target_override);
    }

    fn pending_paste_handoff(&self) -> super::PasteHandoff {
        self.0.paste().pending_paste_handoff()
    }

    fn dispatch_pending_auto_paste(
        &self,
        handoff: super::PasteHandoff,
        target: Option<cbx_domain::ForegroundWindowToken>,
    ) {
        self.0.paste().dispatch_pending_auto_paste(handoff, target);
    }

    fn discard_pending_auto_paste(&self, handoff: super::PasteHandoff) {
        self.0.paste().discard_pending_auto_paste(handoff);
    }

    fn publish_input_session(&self, session: u64) {
        self.0.paste().publish_input_session(session);
    }

    fn restore_foreground_now(&self) {
        self.0.paste().restore_foreground_now();
    }

    fn restore_foreground_target_now(&self, target: Option<cbx_domain::ForegroundWindowToken>) {
        self.0.paste().restore_foreground_target_now(target);
    }

    fn emit_paste_sound_cue_if_enabled(&self) {
        self.0.paste().emit_paste_sound_cue_if_enabled();
    }

    fn commit_clip_usage(&self, id: ClipItemId) {
        self.0.paste().commit_clip_usage(id);
    }

    fn paste_queue_snapshot(&self) -> PasteQueueSnapshot {
        self.0.paste().paste_queue_snapshot()
    }

    fn reconcile_paste_queue(&self) {
        self.0.paste().reconcile_paste_queue();
    }

    fn advance_sequential_paste_queue(
        &self,
        expected: Option<super::QueuePasteGuard>,
    ) -> Result<QueueAdvanceOutcome, ClipboardXError> {
        self.0.paste().advance_sequential_paste_queue(expected)
    }

    fn toggle_sequential_queue_recording(&self) -> bool {
        self.0.paste().toggle_sequential_queue_recording()
    }

    fn clear_sequential_paste_queue(&self) {
        self.0.paste().clear_sequential_paste_queue();
    }

    fn enqueue_sequential_paste(&self, ordered_ids: Vec<ClipItemId>) -> usize {
        self.0.paste().enqueue_sequential_paste(ordered_ids)
    }

    fn notify_clip_deleted_for_queue(&self, id: ClipItemId) {
        self.0.paste().notify_clip_deleted_for_queue(id);
    }
}

impl ToastPort for HostProjection {
    fn push_toast(&self, message: String) {
        self.0.shell().push_toast(message);
    }
}

impl ShellPort for HostProjection {
    fn notify_ui(&self, event: UiEvent) {
        self.0.shell().notify_ui(event);
    }

    fn take_pending_toast(&self) -> Option<String> {
        self.0.shell().take_pending_toast()
    }

    fn has_active_modal_dialog(&self) -> bool {
        self.0.shell().has_active_modal_dialog()
    }

    fn enter_modal_dialog(&self) -> ModalDialogGuard {
        self.0.shell().enter_modal_dialog()
    }

    fn shutdown_gracefully(&self) {
        self.0.shell().shutdown_gracefully();
    }

    fn capabilities(&self) -> PlatformCapabilities {
        self.0.shell().capabilities()
    }

    fn open_in_external_editor(&self, id: ClipItemId) {
        self.0.shell().open_in_external_editor(id);
    }

    fn has_active_external_editor(&self) -> bool {
        self.0.shell().has_active_external_editor()
    }

    fn mark_trigger_hidden(&self) {
        self.0.shell().mark_trigger_hidden();
    }

    fn mark_trigger_shown(&self) {
        self.0.shell().mark_trigger_shown();
    }
}

impl VaultSessionPort for HostProjection {
    fn begin_vault_auth_ticket(
        &self,
        origin: cbx_domain::VaultAuthOrigin,
    ) -> cbx_domain::VaultAuthTicket {
        self.0.vault().begin_vault_auth_ticket(origin)
    }

    fn auth_service(&self) -> Arc<dyn VaultAuthService> {
        self.0.vault().auth_service()
    }

    fn supports_trusted_vault_keyring(&self) -> bool {
        self.0.vault().supports_trusted_vault_keyring()
    }

    fn lock_vault_session_with_reason(
        &self,
        reason: cbx_domain::VaultLockReason,
    ) -> Result<(), ClipboardXError> {
        self.0.vault().lock_vault_session_with_reason(reason)
    }

    fn vault_lock_reason(&self) -> cbx_domain::VaultLockReason {
        self.0.vault().vault_lock_reason()
    }

    fn reset_vault_session(&self) -> Result<(), ClipboardXError> {
        self.0.vault().reset_vault_session()
    }

    fn prepare_vault_passphrase_change(&self) -> VaultPassphraseChangePlan {
        self.0.vault().prepare_vault_passphrase_change()
    }
}

impl HotkeyPort for HostProjection {
    fn update_hotkey(&self, slot: HotkeySlot, new_spec: String) -> Result<(), String> {
        self.0.hotkeys().update_hotkey(slot, new_spec)
    }

    fn reset_default_hotkeys(&self) -> Result<(), String> {
        self.0.hotkeys().reset_default_hotkeys()
    }

    fn update_quick_paste_hotkey_prefix(
        &self,
        next_prefix: QuickPasteHotkeyPrefix,
    ) -> Result<(), String> {
        self.0
            .hotkeys()
            .update_quick_paste_hotkey_prefix(next_prefix)
    }

    fn is_hotkey_hook_active(&self) -> bool {
        self.0.hotkeys().is_hotkey_hook_active()
    }

    fn last_hotkey_issue(&self) -> Option<String> {
        self.0.hotkeys().last_hotkey_issue()
    }

    fn start_hotkey_capture(&self) -> Option<Box<dyn HotkeyCaptureSubscription>> {
        self.0.hotkeys().start_hotkey_capture()
    }

    fn is_reserved_system_hotkey(&self, spec: &str) -> bool {
        self.0.hotkeys().is_reserved_system_hotkey(spec)
    }

    fn is_valid_hotkey_spec(&self, spec: &str) -> bool {
        self.0.hotkeys().is_valid_hotkey_spec(spec)
    }
}

impl SyncPort for HostProjection {
    fn webdav_sync_ui_snapshot(&self) -> WebDavSyncUiSnapshot {
        self.0.sync().webdav_sync_ui_snapshot()
    }

    fn load_last_webdav_sync_status(&self) -> Option<WebDavSyncStatusRecord> {
        self.0.sync().load_last_webdav_sync_status()
    }

    fn load_sync_credentials(&self) -> Result<Option<LoadedSyncCredentials>, StorageError> {
        self.0.sync().load_sync_credentials()
    }

    fn trigger_manual_webdav_sync(&self, emit_toast: bool) -> bool {
        self.0.sync().trigger_manual_webdav_sync(emit_toast)
    }

    fn notify_sync_config_changed(&self) {
        self.0.sync().notify_sync_config_changed();
    }

    fn invalidate_webdav_sync_caches(&self) {
        self.0.sync().invalidate_webdav_sync_caches();
    }

    fn notify_panel_summoned_for_sync(&self) {
        self.0.sync().notify_panel_summoned_for_sync();
    }
    fn notify_sync_recovery(&self) {
        self.0.sync().notify_sync_recovery();
    }

    fn has_in_flight_sync(&self) -> bool {
        self.0.sync().has_in_flight_sync()
    }

    fn enter_sync_operation(&self) -> ModalDialogGuard {
        self.0.sync().enter_sync_operation()
    }

    fn sync_service(&self) -> Arc<dyn SyncService> {
        self.0.sync().sync_service()
    }

    fn record_manual_webdav_sync_outcome(
        &self,
        result: Result<SyncRunReport, &SyncRunFailure>,
    ) -> WebDavSyncStatusRecord {
        self.0.sync().record_manual_webdav_sync_outcome(result)
    }

    fn start_lan_drop(
        &self,
        config: LanDropConfig,
        on_received: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Box<dyn LanDropSession>, String> {
        self.0.sync().start_lan_drop(config, on_received)
    }
}

impl OcrPort for HostProjection {
    fn list_ocr_plugins(&self) -> Vec<InstalledOcrPlugin> {
        self.0.ocr().list_ocr_plugins()
    }

    fn ocr_plugin_installer(&self) -> Arc<dyn OcrPluginInstaller> {
        self.0.ocr().ocr_plugin_installer()
    }

    fn begin_ocr_plugin_change(&self) {
        self.0.ocr().begin_ocr_plugin_change();
    }

    fn finish_ocr_plugin_install(
        &self,
        install_res: Result<InstalledOcrPlugin, ClipboardXError>,
    ) -> Result<InstalledOcrPlugin, ClipboardXError> {
        self.0.ocr().finish_ocr_plugin_install(install_res)
    }

    fn uninstall_ocr_plugin(&self, plugin_id: &str) -> Result<(), ClipboardXError> {
        self.0.ocr().uninstall_ocr_plugin(plugin_id)
    }

    fn ocr_download_status(&self) -> OcrDownloadStatus {
        self.0.ocr().ocr_download_status()
    }

    fn clear_ocr_download_error(&self) {
        self.0.ocr().clear_ocr_download_error();
    }

    fn download_rapidocr_async(&self) {
        self.0.ocr().download_rapidocr_async();
    }

    fn supports_automatic_rapidocr_download(&self) -> bool {
        self.0.ocr().supports_automatic_rapidocr_download()
    }

    fn native_ocr_available(&self) -> bool {
        self.0.ocr().native_ocr_available()
    }

    fn native_ocr_short_name(&self) -> &'static str {
        self.0.ocr().native_ocr_short_name()
    }

    fn active_ocr_short_name(&self) -> String {
        self.0.ocr().active_ocr_short_name()
    }

    fn has_available_ocr_engine(&self) -> bool {
        self.0.ocr().has_available_ocr_engine()
    }

    fn is_ocr_running(&self, id: ClipItemId) -> bool {
        self.0.ocr().is_ocr_running(id)
    }

    fn has_in_flight_ocr(&self) -> bool {
        self.0.ocr().has_in_flight_ocr()
    }

    fn trigger_ocr_now(&self, id: ClipItemId) {
        self.0.ocr().trigger_ocr_now(id);
    }
}

impl UpdatePort for HostProjection {
    fn update_status(&self) -> UpdateStatus {
        self.0.updates().update_status()
    }

    fn has_ready_update(&self) -> bool {
        self.0.updates().has_ready_update()
    }

    fn is_update_banner_dismissed(&self) -> bool {
        self.0.updates().is_update_banner_dismissed()
    }

    fn self_update_strategy(&self) -> SelfUpdateStrategy {
        self.0.updates().self_update_strategy()
    }

    fn check_updates_manual(&self) {
        self.0.updates().check_updates_manual();
    }

    fn download_update_async(&self, info: UpdateReleaseInfo) {
        self.0.updates().download_update_async(info);
    }

    fn apply_staged_update_and_handoff(&self) -> Result<bool, ClipboardXError> {
        self.0.updates().apply_staged_update_and_handoff()
    }

    fn ignore_update_version(&self, version: &str) {
        self.0.updates().ignore_update_version(version);
    }

    fn open_external_release_page(&self, release_url: &str) -> bool {
        self.0.updates().open_external_release_page(release_url)
    }
}

impl DataPort for HostProjection {
    fn storage_breakdown(&self) -> StorageBreakdown {
        self.0.data().storage_breakdown()
    }

    fn data_dir(&self) -> &Path {
        self.0.data().data_dir()
    }

    fn updates_dir(&self) -> &Path {
        self.0.data().updates_dir()
    }

    fn backup_dir(&self) -> PathBuf {
        self.0.data().backup_dir()
    }

    fn data_dir_source(&self) -> DataDirSource {
        self.0.data().data_dir_source()
    }

    fn app_paths_snapshot(&self) -> AppPaths {
        self.0.data().app_paths_snapshot()
    }

    fn stage_storage_switch_and_relaunch(
        &self,
        plan: &PlannedStorageSwitch,
    ) -> Result<(), ClipboardXError> {
        self.0.data().stage_storage_switch_and_relaunch(plan)
    }

    fn apply_imported_cbx_preferences(
        &self,
        source_os: Option<OsKind>,
        restored_cfg_opt: Option<PortablePreferences>,
    ) {
        self.0
            .data()
            .apply_imported_cbx_preferences(source_os, restored_cfg_opt);
    }

    fn open_logs_directory(&self) -> Result<(), ClipboardXError> {
        self.0.data().open_logs_directory()
    }

    fn copy_diagnostic_report_to_clipboard(&self) -> Result<(), ClipboardXError> {
        self.0.data().copy_diagnostic_report_to_clipboard()
    }

    fn reclaim_storage_memory(&self) {
        self.0.data().reclaim_storage_memory();
    }

    fn default_ditto_db_path(&self) -> Option<PathBuf> {
        self.0.data().default_ditto_db_path()
    }

    fn transient_cache_pruner(&self) -> Arc<dyn Fn() -> u64 + Send + Sync> {
        self.0.data().transient_cache_pruner()
    }
}

impl CapturePort for HostProjection {
    fn toggle_pause(&self) -> bool {
        self.0.capture().toggle_pause()
    }

    fn is_paused(&self) -> bool {
        self.0.capture().is_paused()
    }

    fn ignore_next_copy(&self) {
        self.0.capture().ignore_next_copy();
    }

    fn is_ignore_next_copy_armed(&self) -> bool {
        self.0.capture().is_ignore_next_copy_armed()
    }

    fn remember_foreground_window(&self) {
        self.0.capture().remember_foreground_window();
    }

    fn current_foreground_target(&self) -> Option<ForegroundWindowToken> {
        self.0.capture().current_foreground_target()
    }

    fn last_foreground_app_name(&self) -> Option<String> {
        self.0.capture().last_foreground_app_name()
    }
}

pub fn project_capture(ports: Rc<dyn HostPorts>) -> Rc<dyn CapturePort> {
    Rc::new(HostProjection(ports))
}

pub fn project_preview_config(ports: Rc<dyn HostPorts>) -> Rc<dyn PreviewConfigPort> {
    Rc::new(HostProjection(ports))
}

pub fn project_preview_copy(ports: Rc<dyn HostPorts>) -> Rc<dyn PreviewCopyPort> {
    Rc::new(HostProjection(ports))
}

pub fn project_toast(ports: Rc<dyn HostPorts>) -> Rc<dyn ToastPort> {
    Rc::new(HostProjection(ports))
}

pub fn project_config(ports: Rc<dyn HostPorts>) -> Rc<dyn ConfigPort> {
    Rc::new(HostProjection(ports))
}

pub fn project_paste(ports: Rc<dyn HostPorts>) -> Rc<dyn PastePort> {
    Rc::new(HostProjection(ports))
}

pub fn project_vault_session(ports: Rc<dyn HostPorts>) -> Rc<dyn VaultSessionPort> {
    Rc::new(HostProjection(ports))
}

pub fn project_hotkeys(ports: Rc<dyn HostPorts>) -> Rc<dyn HotkeyPort> {
    Rc::new(HostProjection(ports))
}

pub fn project_sync(ports: Rc<dyn HostPorts>) -> Rc<dyn SyncPort> {
    Rc::new(HostProjection(ports))
}

pub fn project_ocr(ports: Rc<dyn HostPorts>) -> Rc<dyn OcrPort> {
    Rc::new(HostProjection(ports))
}

pub fn project_updates(ports: Rc<dyn HostPorts>) -> Rc<dyn UpdatePort> {
    Rc::new(HostProjection(ports))
}

pub fn project_data(ports: Rc<dyn HostPorts>) -> Rc<dyn DataPort> {
    Rc::new(HostProjection(ports))
}

pub fn project_shell(ports: Rc<dyn HostPorts>) -> Rc<dyn ShellPort> {
    Rc::new(HostProjection(ports))
}

pub fn project_history_query(ports: &dyn HostPorts) -> Arc<dyn HistoryQueryPort> {
    ports.history()
}

pub fn project_history_commands(ports: &dyn HostPorts) -> Arc<dyn HistoryCommandPort> {
    ports.history()
}

pub fn project_vault_data(ports: &dyn HostPorts) -> Arc<dyn VaultDataPort> {
    ports.history()
}

pub fn project_history_maintenance(ports: &dyn HostPorts) -> Arc<dyn HistoryMaintenancePort> {
    ports.history()
}

pub fn project_engine_lifecycle(ports: &dyn HostPorts) -> Arc<dyn EngineLifecyclePort> {
    ports.history()
}
