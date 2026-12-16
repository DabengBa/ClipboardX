//! Runtime facade methods for `.cbx` archives, Ditto migration, OCR plugin management,
//! and background/manual self-update orchestration.

use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use cbx_engine::{
    AppPaths, CbxExportStats, CbxImportStats, DEFAULT_HOT_INDEX_SOFT_CAP, DataDirSource,
    DittoImportStats, MigrationNoticeKind, PlannedStorageSwitch, merge_imported_config_for_os,
    stage_pending_storage_switch, take_last_migration_notice,
};
use cbx_model::{
    ClipItemId, ClipboardPayload, ClipboardWriteBatch, ClipboardXError, PlatformCapabilities,
    PlatformError, SelfUpdateStrategy, StorageError, UpdateReleaseInfo,
};
use cbx_ocr::{
    ChildCommandConfigurator, InstalledOcrPlugin, resolve_active_provider_with_configurator,
    supports_automatic_rapidocr_download,
};
use cbx_updater::{UpdateApplyOutcome, detect_self_update_strategy};
use zeroize::Zeroizing;

use super::storage_worker::SyncCredentialsStore;
use super::updater_worker::{
    RapidOcrDownloadDeps, spawn_manual_update_check, spawn_rapidocr_download, spawn_update_download,
};
use super::{
    AppRuntime, OcrDownloadStatus, PendingToastSlot, StorageBreakdown, UiEvent, UiWakeupSlot,
    UpdateStatus, dir_size, file_len, request_relaunch_on_exit, trigger_ui_wakeup,
};

/// Decrypted `(webdav_password, e2ee_master_passphrase)` pair loaded from the active secret store.
pub type LoadedSyncCredentials = (Zeroizing<String>, Zeroizing<Vec<u8>>);

impl SyncCredentialsStore {
    /// Persists the WebDAV application password and E2EE master passphrase into the active secret store.
    pub fn save(&self, webdav_password: &str, e2ee_passphrase: &[u8]) -> Result<(), StorageError> {
        self.0
            .save_sync_credentials(webdav_password, e2ee_passphrase)
    }

    /// Loads previously saved `(webdav_password, e2ee_passphrase)` from the active secret store.
    pub fn load(&self) -> Result<Option<LoadedSyncCredentials>, StorageError> {
        self.0.load_sync_credentials()
    }

    /// Clears stored WebDAV and E2EE sync credentials from the active secret store.
    pub fn clear(&self) -> Result<(), StorageError> {
        self.0.clear_sync_credentials()
    }
}

/// `Send + Sync` event sink allowing background HTTP or sync workers to enqueue Toast banners
/// and `UiEvent` wakeups without holding the UI-thread `Rc<AppRuntime>`.
#[derive(Clone)]
pub struct RuntimeEventSink {
    pending_toast: PendingToastSlot,
    ui_tx: Arc<Mutex<Sender<UiEvent>>>,
    ui_wakeup: UiWakeupSlot,
}

impl RuntimeEventSink {
    /// Enqueues a localized Toast message and wakes the GPUI shell pump.
    pub fn push_toast(&self, message: impl Into<String>) {
        if let Ok(mut guard) = self.pending_toast.lock() {
            *guard = Some((message.into(), Instant::now()));
        }
        self.notify_ui(UiEvent::ToastUpdated);
    }

    /// Sends `ev` to the UI channel and invokes any registered wakeup callback.
    pub fn notify_ui(&self, ev: UiEvent) {
        if let Ok(tx) = self.ui_tx.lock() {
            let _ = tx.send(ev);
        }
        trigger_ui_wakeup(&self.ui_wakeup);
    }
}

fn sqlite_bundle_bytes(db_path: &Path) -> u64 {
    let mut wal = db_path.as_os_str().to_os_string();
    wal.push("-wal");
    let mut shm = db_path.as_os_str().to_os_string();
    shm.push("-shm");
    file_len(db_path)
        .saturating_add(file_len(Path::new(&wal)))
        .saturating_add(file_len(Path::new(&shm)))
}

impl AppRuntime {
    /// Default directory under user data directory for `.cbx` offline backup dialogs.
    pub fn backup_dir(&self) -> PathBuf {
        let dir = self.data_dir.join("backups");
        let _ = std::fs::create_dir_all(&dir);
        dir
    }

    /// Computes real local disk usage across databases (including active WAL/SHM sidecars),
    /// CAS blobs, and thumbnails.
    pub fn storage_breakdown(&self) -> StorageBreakdown {
        let db_bytes = sqlite_bundle_bytes(&self.history_db_path)
            .saturating_add(sqlite_bundle_bytes(&self.vault_db_path));
        let all_blobs = dir_size(&self.blobs_dir);
        let legacy_thumbs = dir_size(&self.thumbs_dir);
        let cas_thumbs = self.engine.cas_thumb_bytes();
        let thumbs_bytes = legacy_thumbs.saturating_add(cas_thumbs.min(all_blobs));
        let blobs_bytes = all_blobs.saturating_sub(cas_thumbs);
        StorageBreakdown {
            db_bytes,
            blobs_bytes,
            thumbs_bytes,
        }
    }

    pub fn export_cbx(
        &self,
        path: &Path,
        passphrase: Option<&[u8]>,
    ) -> Result<CbxExportStats, ClipboardXError> {
        self.engine.export_cbx(path, passphrase)
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    pub fn updates_dir(&self) -> &Path {
        &self.updates_dir
    }

    pub fn bootstrap_dir(&self) -> &Path {
        &self.bootstrap_dir
    }

    pub fn data_dir_source(&self) -> DataDirSource {
        self.data_dir_source
    }

    /// Reconstructs an [`AppPaths`] snapshot reflecting the active runtime paths and provenance.
    pub fn app_paths_snapshot(&self) -> AppPaths {
        AppPaths::from_root_with_meta(
            self.data_dir.clone(),
            self.bootstrap_dir.clone(),
            self.data_dir_source,
        )
    }

    /// Directory holding rolling daily and crash diagnostic logs under the active data root.
    pub fn logs_dir(&self) -> PathBuf {
        self.data_dir.join("logs")
    }

    /// Builds a privacy-redacted Markdown JSON diagnostic report including live hotkey issues.
    pub fn generate_diagnostic_markdown(&self) -> String {
        let paths = self.app_paths_snapshot();
        let hk_issue = self.last_hotkey_issue();
        let report = crate::diagnose::collect_diagnostic_report_with_runtime_context(
            &self.platform,
            Some(&paths),
            hk_issue.as_deref(),
        );
        crate::diagnose::format_diagnostic_markdown(&report)
    }

    /// Copies the privacy-redacted diagnostic report to the OS clipboard with self-write
    /// suppression active so the report never pollutes clipboard history.
    pub fn copy_diagnostic_report_to_clipboard(&self) -> Result<(), ClipboardXError> {
        let plain = self.generate_diagnostic_markdown();
        self.write_clipboard_with_copy_cue(&cbx_model::ClipboardPayload::Text { plain })
            .map_err(ClipboardXError::Platform)
    }

    /// Ensures the rolling logs directory exists on disk and opens it in the OS file manager.
    pub fn open_logs_directory(&self) -> Result<(), ClipboardXError> {
        let dir = self.logs_dir();
        let _ = std::fs::create_dir_all(&dir);
        self.platform
            .system
            .reveal_file_in_os(&dir.to_string_lossy())
            .map_err(ClipboardXError::Platform)
    }

    /// Stages a validated storage directory switch in `storage-location.toml`, arms an automatic
    /// post-unlock relaunch, and asks `ShellController` to shut down cleanly.
    pub fn stage_storage_switch_and_relaunch(
        &self,
        plan: &PlannedStorageSwitch,
    ) -> Result<(), ClipboardXError> {
        stage_pending_storage_switch(&self.bootstrap_dir, plan)?;
        if let Some(ipc) = self.worker_ipc.as_ref() {
            ipc.relaunch_daemon();
        } else {
            request_relaunch_on_exit();
        }
        self.notify_ui(UiEvent::ShutdownAndRelaunch);
        Ok(())
    }

    /// Returns `true` when this process is an ephemeral `--ui-worker` managed by the thin daemon.
    pub fn is_ephemeral_ui_worker(&self) -> bool {
        self.worker_ipc.is_some()
    }

    /// Signals `Ready` to the parent thin daemon once the initial GPUI window has been created.
    pub fn signal_worker_ready_once(&self) {
        if let Some(ipc) = self.worker_ipc.as_ref()
            && !self.worker_ready_sent.swap(true, Ordering::AcqRel)
        {
            ipc.send_ready();
        }
    }

    /// Expands the UI worker's initial 200-item fast-start hot index to the full soft cap after
    /// the first frame is visible.
    pub fn expand_hot_index_if_needed(&self) {
        if !self.hot_index_expanded.swap(true, Ordering::AcqRel) {
            let _ = self.engine.expand_hot_index(DEFAULT_HOT_INDEX_SOFT_CAP);
        }
    }

    /// Applies a daemon-originated pause state change locally without echoing back over IPC.
    pub fn sync_remote_paused_state(&self, paused: bool) {
        if paused {
            self.capture_gate.pause_indefinitely();
            self.paused.store(true, Ordering::Release);
        } else {
            if self.worker_ipc.is_none() {
                self.platform.resume_capture(&self.capture_gate);
            } else {
                self.capture_gate.resume();
            }
            self.paused.store(false, Ordering::Release);
        }
        self.sync_tray_labels();
    }

    /// Applies a daemon-originated one-shot privacy bypass state locally without echoing over IPC.
    pub fn sync_remote_ignore_next_copy(&self, armed: bool) {
        if armed {
            self.capture_gate.ignore_next_once();
        }
        self.sync_tray_labels();
    }

    /// Writes a multi-format clipboard batch via the parent thin daemon when running as an
    /// ephemeral UI worker (preserving X11 selection ownership and same-process self-write
    /// suppression), or directly through `PlatformBundle` in single-process mode.
    pub fn write_clipboard_batch_checked(
        &self,
        batch: &ClipboardWriteBatch,
    ) -> Result<(), PlatformError> {
        if let Some(ipc) = self.worker_ipc.as_ref() {
            ipc.write_clipboard_batch(batch)
        } else {
            self.platform.write_clipboard_batch(batch)
        }
    }

    /// Writes a single clipboard payload via the parent thin daemon in UI-worker mode or directly
    /// via `PlatformBundle` in single-process mode.
    pub fn write_clipboard_payload_checked(
        &self,
        payload: &ClipboardPayload,
    ) -> Result<(), PlatformError> {
        if let Some(ipc) = self.worker_ipc.as_ref() {
            ipc.write_clipboard_payload(payload)
        } else {
            self.platform.write_clipboard(payload)
        }
    }

    /// Exports the freshly unlocked vault DEK to the parent thin daemon's zeroizing handoff cache
    /// so subsequent ephemeral UI workers resume the session until timeout or manual lock.
    pub fn sync_daemon_vault_dek_after_unlock(&self) {
        let Some(ipc) = self.worker_ipc.as_ref() else {
            return;
        };
        if let Ok(Some(dek)) = self.engine.export_vault_dek() {
            ipc.cache_vault_dek(&dek);
        }
    }

    /// Clears the parent thin daemon's cached vault DEK immediately on manual lock or vault reset.
    pub fn notify_daemon_vault_locked(&self) {
        if let Some(ipc) = self.worker_ipc.as_ref() {
            ipc.lock_vault_session();
        }
    }

    /// Asks the parent thin daemon to terminate the entire resident application.
    pub fn request_daemon_quit(&self) {
        if let Some(ipc) = self.worker_ipc.as_ref() {
            ipc.quit_daemon();
        }
    }

    /// Consumes any one-shot startup migration outcome and enqueues a localized UI Toast.
    pub fn emit_startup_migration_toast_if_any(&self) {
        if self.data_dir_source.is_externally_locked() {
            return;
        }
        let Some(notice) = take_last_migration_notice(&self.bootstrap_dir) else {
            return;
        };
        let path_str = notice.target_dir.display().to_string();
        let msg = match notice.kind {
            MigrationNoticeKind::Migrated => {
                crate::t!("settings.storage.migration_done_toast", path = path_str).into_owned()
            }
            MigrationNoticeKind::AttachedExisting => {
                crate::t!("settings.storage.migration_attached_toast", path = path_str).into_owned()
            }
            MigrationNoticeKind::RestoredDefault => {
                crate::t!("settings.storage.migration_restored_toast", path = path_str).into_owned()
            }
            MigrationNoticeKind::RolledBackError => {
                let err = notice.detail.unwrap_or_else(|| "I/O error".to_owned());
                tracing::error!(error = %err, "storage directory migration rolled back on startup");
                crate::t!("settings.storage.migration_rolled_back_toast", error = err).into_owned()
            }
        };
        self.push_toast(msg);
    }

    /// Returns a cloneable `Send + Sync` sink for background worker threads to emit toasts and UI events.
    pub fn event_sink(&self) -> RuntimeEventSink {
        RuntimeEventSink {
            pending_toast: Arc::clone(&self.pending_toast),
            ui_tx: Arc::new(Mutex::new(self.ui_tx.clone())),
            ui_wakeup: Arc::clone(&self.ui_wakeup),
        }
    }

    /// Returns a cloneable handle to the encrypted sync credential store for background persistence tasks.
    pub fn sync_credentials_store(&self) -> SyncCredentialsStore {
        self.sync_credentials.clone()
    }

    /// Persists the WebDAV application password and E2EE master passphrase in the active secret store.
    pub fn save_sync_credentials(
        &self,
        webdav_password: &str,
        e2ee_passphrase: &[u8],
    ) -> Result<(), StorageError> {
        self.sync_credentials.save(webdav_password, e2ee_passphrase)
    }

    /// Loads previously saved `(webdav_password, e2ee_passphrase)` from the active secret store.
    pub fn load_sync_credentials(&self) -> Result<Option<LoadedSyncCredentials>, StorageError> {
        self.sync_credentials.load()
    }

    /// Clears stored WebDAV and E2EE sync credentials from the active secret store.
    pub fn clear_sync_credentials(&self) -> Result<(), StorageError> {
        self.sync_credentials.clear()
    }

    pub fn import_cbx(
        &self,
        path: &Path,
        passphrase: Option<&[u8]>,
    ) -> Result<CbxImportStats, ClipboardXError> {
        let (stats, restored_cfg_opt) = self.engine.import_cbx(path, passphrase)?;
        if let Some(restored) = restored_cfg_opt {
            let local_os = self.platform.capabilities().os_kind();
            let archive_source_os = stats.source_os;
            self.update_config(|current| {
                *current =
                    merge_imported_config_for_os(current, restored, archive_source_os, local_os);
            });
        }
        self.notify_ui(UiEvent::HistoryUpdated);
        Ok(stats)
    }

    pub fn import_ditto(&self, path: &Path) -> Result<DittoImportStats, ClipboardXError> {
        let stats = self.engine.import_ditto(path)?;
        self.notify_ui(UiEvent::HistoryUpdated);
        Ok(stats)
    }

    pub fn trigger_ocr_now(&self, id: ClipItemId) {
        if !self.has_available_ocr_engine() {
            tracing::debug!(
                item_id = id.0,
                "skipping OCR request: no native or plugin OCR engine is available on this platform"
            );
            return;
        }
        if let Ok(mut set) = self.ocr_in_flight.lock() {
            set.insert(id);
        }
        self.notify_ui(UiEvent::HistoryUpdated);
        self.ocr_worker.enqueue(id);
    }

    pub fn is_ocr_running(&self, id: ClipItemId) -> bool {
        self.ocr_in_flight
            .lock()
            .map(|set| set.contains(&id))
            .unwrap_or(false)
    }

    /// Returns whether the built-in OS native OCR engine is available on this platform.
    pub fn native_ocr_available(&self) -> bool {
        self.platform.system.native_ocr_provider().is_available()
    }

    /// Returns whether either the selected OCR plugin or the OS native OCR engine is available.
    pub fn has_available_ocr_engine(&self) -> bool {
        let active_plugin = self.snapshot_config().active_ocr_plugin.clone();
        let system_for_hook = Arc::clone(&self.platform.system);
        let hook: ChildCommandConfigurator = Arc::new(move |cmd| {
            system_for_hook.configure_background_child_command(cmd);
        });
        resolve_active_provider_with_configurator(
            active_plugin.as_deref(),
            self.ocr_plugins.plugins_dir(),
            self.platform.system.native_ocr_provider(),
            Some(hook),
        )
        .is_available()
    }

    /// Returns whether one-click RapidOCR download is supported on this platform/environment.
    pub fn supports_automatic_rapidocr_download(&self) -> bool {
        supports_automatic_rapidocr_download()
    }

    /// Short label for the native platform OCR engine (`WinRT` / `Vision` / `Tesseract` / `Native`).
    pub fn native_ocr_short_name(&self) -> &'static str {
        let provider = self.platform.system.native_ocr_provider();
        let full = provider.display_name();
        if full.contains("WinRT") {
            "WinRT"
        } else if full.contains("Vision") {
            "Vision"
        } else if full.contains("Tesseract") {
            "Tesseract"
        } else {
            "Native"
        }
    }

    /// Short label for whichever OCR engine is currently active (plugin or native).
    pub fn active_ocr_short_name(&self) -> String {
        if let Some(plugin_id) = self.snapshot_config().active_ocr_plugin.clone() {
            if plugin_id.to_ascii_lowercase().contains("rapidocr") {
                return "RapidOCR".to_owned();
            }
            return plugin_id;
        }
        self.native_ocr_short_name().to_owned()
    }

    pub fn list_ocr_plugins(&self) -> Vec<InstalledOcrPlugin> {
        self.ocr_plugins.list_installed().unwrap_or_default()
    }

    pub fn install_ocr_plugin(
        &self,
        source: &str,
        expected_sha256: Option<&str>,
    ) -> Result<InstalledOcrPlugin, ClipboardXError> {
        let trimmed = source.trim();
        let installed = if trimmed.to_ascii_lowercase().starts_with("https://") {
            let sha = expected_sha256.unwrap_or("").trim();
            self.ocr_plugins.install_from_url(trimmed, sha)?
        } else {
            self.ocr_plugins
                .install_from_local_zip(Path::new(trimmed), expected_sha256)?
        };
        let plugin_id = installed.manifest.id.clone();
        self.update_config(|c| c.active_ocr_plugin = Some(plugin_id));
        Ok(installed)
    }

    pub fn uninstall_ocr_plugin(&self, plugin_id: &str) -> Result<(), ClipboardXError> {
        self.ocr_plugins.uninstall(plugin_id)?;
        let cfg = self.snapshot_config();
        if cfg.active_ocr_plugin.as_deref() == Some(plugin_id) {
            self.update_config(|c| c.active_ocr_plugin = None);
        }
        Ok(())
    }

    pub fn ocr_download_status(&self) -> OcrDownloadStatus {
        self.ocr_download_status
            .lock()
            .map(|s| s.clone())
            .unwrap_or_default()
    }

    pub fn clear_ocr_download_error(&self) {
        if let Ok(mut s) = self.ocr_download_status.lock()
            && matches!(*s, OcrDownloadStatus::Error(_))
        {
            *s = OcrDownloadStatus::Idle;
        }
    }

    /// Downloads the RapidOCR ONNX offline plugin package from the official release manifest.
    pub fn download_rapidocr_async(&self) {
        if let Ok(mut s) = self.ocr_download_status.lock() {
            if matches!(*s, OcrDownloadStatus::Downloading { .. }) {
                return;
            }
            *s = OcrDownloadStatus::Downloading {
                stage: "connecting".to_owned(),
                downloaded_bytes: 0,
                total_bytes: None,
            };
        }
        self.notify_ui(UiEvent::UpdateStateChanged);

        spawn_rapidocr_download(RapidOcrDownloadDeps {
            manager: self.ocr_plugins.clone(),
            status_arc: Arc::clone(&self.ocr_download_status),
            config_arc: Arc::clone(&self.config),
            config_write_lock: Arc::clone(&self.config_write_lock),
            engine: self.engine.clone(),
            config_persister: self.config_persister.clone(),
            worker_ipc: self.worker_ipc.clone(),
            ui_tx: self.ui_tx.clone(),
            ui_wakeup: Arc::clone(&self.ui_wakeup),
        });
    }

    /// Probes the live desktop capability matrix for the active OS session.
    pub fn capabilities(&self) -> PlatformCapabilities {
        self.platform.capabilities()
    }

    /// Detects the active cross-platform self-update strategy for the running executable.
    pub fn self_update_strategy(&self) -> SelfUpdateStrategy {
        detect_self_update_strategy()
    }

    pub fn update_status(&self) -> UpdateStatus {
        self.update_status
            .lock()
            .map(|s| s.clone())
            .unwrap_or_default()
    }

    pub fn is_update_banner_dismissed(&self) -> bool {
        self.update_banner_dismissed.load(Ordering::Acquire)
    }

    pub fn dismiss_update_banner(&self) {
        self.update_banner_dismissed.store(true, Ordering::Release);
        self.notify_ui(UiEvent::UpdateStateChanged);
    }

    pub fn ignore_update_version(&self, version: &str) {
        let normalized = version.trim().trim_start_matches(['v', 'V']).to_owned();
        if !normalized.is_empty() {
            self.update_config(|cfg| {
                cfg.ignored_update_version = Some(normalized);
            });
        }
        if let Ok(mut s) = self.update_status.lock() {
            *s = UpdateStatus::Idle;
        }
        self.update_banner_dismissed.store(true, Ordering::Release);
        self.notify_ui(UiEvent::UpdateStateChanged);
    }

    pub fn check_updates_manual(&self) {
        if let Ok(mut s) = self.update_status.lock() {
            if matches!(*s, UpdateStatus::Checking | UpdateStatus::Downloading(_)) {
                return;
            }
            *s = UpdateStatus::Checking;
        }
        self.update_banner_dismissed.store(false, Ordering::Release);
        self.notify_ui(UiEvent::UpdateStateChanged);

        spawn_manual_update_check(
            self.snapshot_config().update_channel,
            Arc::clone(&self.update_status),
            self.ui_tx.clone(),
            Arc::clone(&self.ui_wakeup),
        );
    }

    pub fn download_update_async(&self, info: UpdateReleaseInfo) {
        if let Ok(mut s) = self.update_status.lock() {
            if matches!(*s, UpdateStatus::Downloading(_)) {
                return;
            }
            *s = UpdateStatus::Downloading(info.clone());
        }
        self.update_banner_dismissed.store(false, Ordering::Release);
        self.notify_ui(UiEvent::UpdateStateChanged);

        spawn_update_download(
            info,
            self.updates_dir.clone(),
            Arc::clone(&self.update_status),
            self.ui_tx.clone(),
            Arc::clone(&self.ui_wakeup),
        );
    }

    pub fn apply_staged_update(&self) -> Result<UpdateApplyOutcome, ClipboardXError> {
        let (version, staged) = match self.update_status() {
            UpdateStatus::ReadyToRestart { info, staged } => (info.version, staged),
            _ => return Ok(UpdateApplyOutcome::AppliedManualRestartRequired),
        };

        let locale = self.snapshot_config().locale.code().to_owned();
        let staged = staged.with_locale(locale);
        match cbx_updater::apply_staged_update(
            staged,
            &self.data_dir,
            self.platform.system.as_ref(),
        ) {
            Ok(outcome) => {
                super::save_or_clear_pending_update(&self.data_dir, None);
                if !matches!(outcome, UpdateApplyOutcome::OpenedExternalDownload { .. })
                    && let Ok(mut s) = self.update_status.lock()
                {
                    *s = UpdateStatus::AppliedPendingRelaunch(version);
                }
                self.notify_ui(UiEvent::UpdateStateChanged);
                Ok(outcome)
            }
            Err(err) => {
                if let Ok(mut s) = self.update_status.lock() {
                    *s = UpdateStatus::Error(err.to_string());
                }
                self.notify_ui(UiEvent::UpdateStateChanged);
                Err(ClipboardXError::Updater(err))
            }
        }
    }

    /// Applies the staged update and coordinates clean dual-process daemon shutdown whenever
    /// the OS installer requires the running application tree to exit first.
    ///
    /// Returns `Ok(true)` when the caller should immediately terminate the UI loop (`cx.quit()`).
    pub fn apply_staged_update_and_handoff(&self) -> Result<bool, ClipboardXError> {
        let outcome = self.apply_staged_update()?;
        if !outcome.should_exit_current_process() {
            return Ok(false);
        }
        self.config_persister.flush_now();
        if let Some(ipc) = self.worker_ipc.as_ref() {
            let _ = ipc.quit_for_update();
        }
        Ok(true)
    }
}
