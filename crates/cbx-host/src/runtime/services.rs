//! Runtime facade methods for `.cbx` archives, Ditto migration, OCR plugin management,
//! and background/manual self-update orchestration.

use cbx_ipc::host::{
    LoadedSyncCredentials, ModalDialogGuard, StorageBreakdown, WebDavSyncUiSnapshot,
};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use cbx_config::{
    AppPaths, DataDirSource, MigrationNoticeKind, PlannedStorageSwitch,
    stage_pending_storage_switch, take_last_migration_notice,
};
use cbx_domain::{CbxExportStats, CbxImportStats, VaultFailureKind, VaultPassphraseChangePlan};
use cbx_domain::{
    ClipboardPayload, ClipboardWriteBatch, ClipboardXError, PlatformCapabilities, PlatformError,
    PortablePreferences, SelfUpdateStrategy, StorageError, UpdateReleaseInfo, VaultUnlockPolicy,
};
use cbx_engine::{CoreEngineActor, merge_imported_preferences_for_os};
use cbx_updater::{UpdateApplyOutcome, detect_self_update_strategy};

use crate::host::storage_worker::SyncCredentialsStore;

use super::update_worker::{spawn_manual_update_check, spawn_update_download};
use super::{
    AppRuntime, PendingToastSlot, UiEvent, UiWakeupSlot, UpdateState, dir_size, file_len,
    trigger_ui_wakeup,
};

/// Runs a vault passphrase rotation, attachment, or initialization against `engine`.
pub fn execute_vault_passphrase_change(
    engine: &CoreEngineActor,
    plan: VaultPassphraseChangePlan,
    current: &[u8],
    next: &[u8],
) -> Result<(), VaultFailureKind> {
    if next.len() < 4 {
        return Err(VaultFailureKind::PassphraseTooShort);
    }
    let res = if plan.has_passphrase {
        engine.change_vault_passphrase(current, next)
    } else if plan.unlocked {
        engine.attach_vault_passphrase_while_unlocked(next)
    } else {
        engine.init_vault_with_passphrase(next, plan.cache_trusted)
    };
    res.map_err(|err| {
        tracing::warn!(error = %err, "vault passphrase update failed");
        VaultFailureKind::classify(&err)
    })
}

impl SyncCredentialsStore {
    /// Persists the WebDAV application password and E2EE master passphrase into the active secret store.
    pub fn save(
        &self,
        scope: &str,
        webdav_password: &str,
        e2ee_passphrase: &[u8],
    ) -> Result<(), StorageError> {
        self.0
            .save_sync_credentials(scope, webdav_password, e2ee_passphrase)
    }

    /// Loads previously saved `(webdav_password, e2ee_passphrase)` from the active secret store.
    pub fn load(&self) -> Result<Option<LoadedSyncCredentials>, StorageError> {
        self.0.load_sync_credentials()
    }

    /// Loads previously saved credentials together with any cached Argon2id-derived AEAD key.
    pub fn load_with_cache(
        &self,
        scope: &str,
    ) -> Result<Option<cbx_storage::StoredSyncCredentialsWithCache>, StorageError> {
        self.0.load_sync_credentials_for_remote(scope)
    }

    /// Persists or clears the cached Argon2id-derived AEAD key inside the sealed credentials entry.
    pub fn update_cached_derived_key(
        &self,
        cached: Option<&cbx_storage::CachedDerivedSyncKey>,
    ) -> Result<(), StorageError> {
        self.0.update_cached_sync_derived_key(cached)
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
        let dir = self.paths.data_dir.join("backups");
        let _ = std::fs::create_dir_all(&dir);
        dir
    }

    /// Computes real local disk usage across databases (including active WAL/SHM sidecars),
    /// CAS blobs, and thumbnails.
    pub fn storage_breakdown(&self) -> StorageBreakdown {
        let db_bytes = sqlite_bundle_bytes(&self.paths.history_db_path)
            .saturating_add(sqlite_bundle_bytes(&self.paths.vault_db_path));
        let all_blobs = dir_size(&self.paths.blobs_dir);
        let legacy_thumbs = dir_size(&self.paths.thumbs_dir);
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
        &self.paths.data_dir
    }

    pub fn updates_dir(&self) -> &Path {
        &self.paths.updates_dir
    }

    pub fn bootstrap_dir(&self) -> &Path {
        &self.paths.bootstrap_dir
    }

    pub fn data_dir_source(&self) -> DataDirSource {
        self.paths.data_dir_source
    }

    /// Reconstructs an [`AppPaths`] snapshot reflecting the active runtime paths and provenance.
    pub fn app_paths_snapshot(&self) -> AppPaths {
        AppPaths::from_root_with_meta(
            self.paths.data_dir.clone(),
            self.paths.bootstrap_dir.clone(),
            self.paths.data_dir_source,
        )
    }

    /// Directory holding rolling daily and crash diagnostic logs under the active data root.
    pub fn logs_dir(&self) -> PathBuf {
        self.paths.data_dir.join("logs")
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
        self.write_clipboard_with_copy_cue(&cbx_domain::ClipboardPayload::Text { plain })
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
        stage_pending_storage_switch(&self.paths.bootstrap_dir, plan)?;
        super::request_relaunch_on_exit(None);
        self.notify_ui(UiEvent::ShutdownAndRelaunch);
        Ok(())
    }

    /// Writes a multi-format clipboard batch with self-write loop suppression.
    pub fn write_clipboard_batch_checked(
        &self,
        batch: &ClipboardWriteBatch,
    ) -> Result<(), PlatformError> {
        self.dispatch.write_clipboard_batch(batch)
    }

    /// Writes a single clipboard payload with self-write loop suppression.
    pub fn write_clipboard_payload_checked(
        &self,
        payload: &ClipboardPayload,
    ) -> Result<(), PlatformError> {
        self.dispatch.write_clipboard_payload(payload)
    }

    fn should_cache_trusted_vault_dek(&self) -> bool {
        self.capabilities().secret_store_state().is_supported()
            && self.snapshot_config().local.vault_unlock_policy
                == VaultUnlockPolicy::TrustedDeviceNoPrompt
    }

    /// Initializes, attaches a passphrase to, or unlocks the account vault using `passphrase`.
    pub fn unlock_or_init_vault_with_passphrase(
        &self,
        passphrase: &[u8],
    ) -> Result<(), VaultFailureKind> {
        if passphrase.len() < 4 {
            return Err(VaultFailureKind::PassphraseTooShort);
        }
        let snap = self.render_snapshot();
        let cache_trusted = self.should_cache_trusted_vault_dek();
        let res = if !snap.vault_exists || !snap.vault_has_passphrase {
            if snap.vault_unlocked {
                self.engine
                    .attach_vault_passphrase_while_unlocked(passphrase)
            } else {
                self.engine
                    .init_vault_with_passphrase(passphrase, cache_trusted)
            }
        } else {
            self.engine
                .unlock_vault_with_passphrase(passphrase, cache_trusted)
        };
        res.map_err(|err| {
            tracing::warn!(error = %err, "vault passphrase unlock failed");
            VaultFailureKind::classify(&err)
        })
    }

    /// Snapshots the required vault passphrase mutation path so Argon2id can run off the UI thread.
    pub fn prepare_vault_passphrase_change(&self) -> VaultPassphraseChangePlan {
        let snap = self.render_snapshot();
        VaultPassphraseChangePlan {
            has_passphrase: snap.vault_has_passphrase,
            unlocked: snap.vault_unlocked,
            cache_trusted: self.should_cache_trusted_vault_dek(),
        }
    }

    /// Rotates an existing vault passphrase or initializes/attaches one when no envelope exists yet.
    pub fn change_or_attach_vault_passphrase(
        &self,
        current: &[u8],
        next: &[u8],
    ) -> Result<(), VaultFailureKind> {
        let plan = self.prepare_vault_passphrase_change();
        execute_vault_passphrase_change(&self.engine, plan, current, next)
    }

    /// Attempts silent unlock via the OS keyring when the current policy permits it.
    pub fn try_unlock_vault_trusted_session(&self) -> Result<bool, VaultFailureKind> {
        if !self.capabilities().secret_store_state().is_supported() {
            return Ok(false);
        }
        self.engine.try_unlock_vault_trusted().map_err(|err| {
            tracing::warn!(error = %err, "trusted vault unlock failed");
            VaultFailureKind::classify(&err)
        })
    }

    /// Locks the account vault non-blockingly under `ManualUserLock`, revoking read authorization
    /// immediately and suppressing silent auto-unlock on subsequent refreshes.
    pub fn lock_vault_session(&self) -> Result<(), ClipboardXError> {
        self.lock_vault_session_with_reason(cbx_domain::VaultLockReason::ManualUserLock)
    }

    /// Locks the account vault non-blockingly with an explicit [`cbx_domain::VaultLockReason`].
    pub fn lock_vault_session_with_reason(
        &self,
        reason: cbx_domain::VaultLockReason,
    ) -> Result<(), ClipboardXError> {
        let res = self.engine.lock_vault_with_reason(reason);
        self.dispatch.revoke_confidential_clipboard();
        if let Err(ref err) = res {
            tracing::warn!(error = %err, ?reason, "lock_vault_session failed to dispatch lock request");
        }
        self.notify_ui(UiEvent::HistoryUpdated);
        res
    }

    /// Resets the encrypted vault database and notifies registered lock hooks automatically.
    pub fn reset_vault_session(&self) -> Result<(), ClipboardXError> {
        let result = self.engine.reset_vault();
        self.dispatch.revoke_confidential_clipboard();
        self.notify_ui(UiEvent::HistoryUpdated);
        result
    }

    /// Consumes any one-shot startup migration outcome and enqueues a localized UI Toast.
    pub fn emit_startup_migration_toast_if_any(&self) {
        if self.paths.data_dir_source.is_externally_locked() {
            return;
        }
        let Some(notice) = take_last_migration_notice(&self.paths.bootstrap_dir) else {
            return;
        };
        let path_str = notice.target_dir.display().to_string();
        let msg = match notice.kind {
            MigrationNoticeKind::Migrated => {
                cbx_config::t!("settings.storage.migration_done_toast", path = path_str)
                    .into_owned()
            }
            MigrationNoticeKind::AttachedExisting => {
                cbx_config::t!("settings.storage.migration_attached_toast", path = path_str)
                    .into_owned()
            }
            MigrationNoticeKind::RestoredDefault => {
                cbx_config::t!("settings.storage.migration_restored_toast", path = path_str)
                    .into_owned()
            }
            MigrationNoticeKind::RolledBackError => {
                let err = notice.detail.unwrap_or_else(|| "I/O error".to_owned());
                tracing::error!(error = %err, "storage directory migration rolled back on startup");
                cbx_config::t!("settings.storage.migration_rolled_back_toast", error = err)
                    .into_owned()
            }
        };
        self.push_toast(msg);
    }

    /// Returns a cloneable `Send + Sync` sink for background worker threads to emit toasts and UI events.
    pub fn event_sink(&self) -> RuntimeEventSink {
        RuntimeEventSink {
            pending_toast: Arc::clone(&self.ui.pending_toast),
            ui_tx: Arc::new(Mutex::new(self.ui.ui_tx.clone())),
            ui_wakeup: Arc::clone(&self.ui.ui_wakeup),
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
        let cfg = self.config.load();
        let scope = super::sync_worker::configured_remote_scope(&cfg)
            .map_err(|error| StorageError::keyring(error.to_string()))?;
        self.sync_credentials
            .save(&scope, webdav_password, e2ee_passphrase)
    }

    /// Loads previously saved `(webdav_password, e2ee_passphrase)` from the active secret store.
    pub fn load_sync_credentials(&self) -> Result<Option<LoadedSyncCredentials>, StorageError> {
        self.sync_credentials.load()
    }

    /// Clears stored WebDAV and E2EE sync credentials from the active secret store.
    pub fn clear_sync_credentials(&self) -> Result<(), StorageError> {
        self.sync_credentials.clear()
    }

    /// Applies optional portable preferences restored from a `.cbx` import and notifies the UI.
    pub fn apply_imported_cbx_preferences(
        &self,
        source_os: Option<cbx_domain::OsKind>,
        restored_cfg_opt: Option<PortablePreferences>,
    ) {
        if let Some(restored) = restored_cfg_opt {
            let local_os = self.platform.capabilities().os_kind();
            self.update_config(|current| {
                *current =
                    merge_imported_preferences_for_os(current, restored, source_os, local_os);
            });
        }
        self.notify_ui(UiEvent::HistoryUpdated);
    }

    pub fn import_cbx(
        &self,
        path: &Path,
        passphrase: Option<&[u8]>,
    ) -> Result<CbxImportStats, ClipboardXError> {
        let (stats, restored_cfg_opt) = self.engine.import_cbx(path, passphrase)?;
        self.apply_imported_cbx_preferences(stats.source_os, restored_cfg_opt);
        Ok(stats)
    }

    /// Probes the live desktop capability matrix for the active OS session.
    pub fn capabilities(&self) -> PlatformCapabilities {
        self.platform.capabilities()
    }

    /// Detects the active cross-platform self-update strategy for the running executable.
    pub fn self_update_strategy(&self) -> SelfUpdateStrategy {
        detect_self_update_strategy()
    }

    pub fn update_status(&self) -> UpdateState {
        self.update_status
            .lock()
            .map(|s| s.clone())
            .unwrap_or_default()
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn test_set_update_status(&self, status: UpdateState) {
        if let Ok(mut guard) = self.update_status.lock() {
            *guard = status;
        }
    }

    /// Signals the background auto-sync worker that the main panel was just summoned so an
    /// asynchronous, cooldown-gated pull can fetch fresh remote items without blocking UI open.
    /// Automatically attempts to respawn the worker in-process if a prior spawn failed.
    pub fn notify_panel_summoned_for_sync(&self) {
        if let Some(ref worker) = self.auto_sync_worker
            && super::sync_worker::auto_sync_configured(&self.config.load())
        {
            let _ = worker.send(super::sync_worker::AutoSyncSignal::SummonPull);
        }
    }
    pub fn notify_sync_recovery(&self) {
        if let Some(worker) = &self.auto_sync_worker
            && super::sync_worker::auto_sync_configured(&self.config.load())
        {
            let _ = worker.send(super::sync_worker::AutoSyncSignal::Recovery);
        }
    }

    /// Silently persists the user's preferred slim-mode hover preview zoom steps independently
    /// for image cards (`is_image == true`) and non-image cards (`is_image == false`) without
    /// broadcasting `ConfigUpdated`.
    pub fn persist_hover_zoom_steps(&self, is_image: bool, steps: i32) {
        let clamped = cbx_domain::AppConfig::clamp_hover_zoom_steps(steps);
        let unchanged = {
            let cfg = self.config.load();
            if is_image {
                cfg.window.hover_image_zoom_steps == clamped
            } else {
                cfg.window.hover_text_zoom_steps == clamped
            }
        };
        if unchanged {
            return;
        }
        let _ = self.mutate_config_locked(|cfg| {
            if is_image {
                cfg.window.hover_image_zoom_steps = clamped;
            } else {
                cfg.window.hover_text_zoom_steps = clamped;
            }
        });
        self.save_window_state();
    }

    /// Acquires a RAII guard indicating a WebDAV/LAN sync transfer is in progress.
    pub fn enter_sync_operation(&self) -> ModalDialogGuard {
        ModalDialogGuard::acquire(Arc::clone(&self.sync_in_flight_depth))
    }

    /// Returns `true` while any WebDAV/LAN sync operation is running in this process.
    pub fn has_in_flight_sync(&self) -> bool {
        self.sync_in_flight_depth.load(Ordering::Acquire) > 0
    }

    /// Signals the background auto-sync worker to immediately apply updated WebDAV settings and
    /// clears in-memory derived key / transport caches when endpoint or credentials may have changed.
    pub fn notify_sync_config_changed(&self) {
        self.engine.invalidate_sync_session_cache();
        if let Some(ref worker) = self.auto_sync_worker {
            if super::sync_worker::auto_sync_configured(&self.config.load()) {
                let _ = worker.send(super::sync_worker::AutoSyncSignal::ConfigChanged);
            } else {
                worker.notify_disabled();
            }
        }
    }

    /// Invalidates both in-memory and on-disk WebDAV sync metadata caches (e.g. after updating
    /// credentials or disabling sync).
    pub fn invalidate_webdav_sync_caches(&self) {
        self.engine.invalidate_sync_session_cache();
        cbx_sync::clear_persisted_sync_cache(&self.paths.data_dir);
        self.notify_sync_config_changed();
    }

    /// Loads the latest persisted cross-process WebDAV sync status summary from `data_dir` and
    /// refreshes the in-memory UI snapshot cache.
    pub fn load_last_webdav_sync_status(&self) -> Option<cbx_domain::WebDavSyncStatusRecord> {
        let loaded = cbx_sync::load_webdav_sync_status(&self.paths.data_dir);
        if let Ok(mut slot) = self.last_webdav_sync_status.lock() {
            *slot = loaded.clone();
        }
        loaded
    }

    /// Returns a fast, zero-disk-I/O UI snapshot of live WebDAV sync state for top-bar chrome
    /// and toolbox rendering.
    pub fn webdav_sync_ui_snapshot(&self) -> WebDavSyncUiSnapshot {
        let cfg = self.config.load();
        let enabled_and_configured =
            cfg.local.webdav_sync_enabled && !cfg.local.webdav_endpoint_url.trim().is_empty();
        let is_syncing = self.has_in_flight_sync();
        let last_status = self
            .last_webdav_sync_status
            .lock()
            .ok()
            .and_then(|g| g.clone());
        WebDavSyncUiSnapshot {
            enabled_and_configured,
            is_syncing,
            last_status,
        }
    }

    pub fn record_manual_webdav_sync_outcome(
        &self,
        result: Result<cbx_domain::SyncRunReport, &cbx_ipc::host::SyncRunFailure>,
    ) -> cbx_domain::WebDavSyncStatusRecord {
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        let prev = self
            .last_webdav_sync_status
            .lock()
            .ok()
            .and_then(|g| g.clone());
        let outcome = cbx_sync::persist_webdav_sync_attempt(
            &self.paths.data_dir,
            prev.as_ref(),
            now_ms,
            cbx_domain::WebDavSyncTrigger::Manual,
            result.as_ref().ok().copied(),
            result.as_ref().err().map(|failure| {
                (
                    failure.message.as_str(),
                    failure.rate_limit_secs,
                    failure.completion_status,
                )
            }),
        );
        if let Some(ref persist_err) = outcome.persist_error {
            tracing::warn!(error = %persist_err, "failed to persist manual WebDAV sync status");
        }
        let record = outcome.record;
        if let Ok(mut slot) = self.last_webdav_sync_status.lock() {
            *slot = Some(record.clone());
        }
        record
    }

    /// Unified non-blocking entry point shared by the main panel chrome and slim toolbox popover
    /// to trigger an immediate bidirectional E2EE WebDAV sync using persisted credentials.
    pub fn trigger_manual_webdav_sync(&self, emit_toast: bool) -> bool {
        if self.has_in_flight_sync() {
            return false;
        }
        let cfg = self.config.load();
        let endpoint_url = cfg.local.webdav_endpoint_url.trim().to_owned();
        if endpoint_url.is_empty() {
            if emit_toast {
                self.push_toast(cbx_config::t!("sync.missing_endpoint_err").into_owned());
            }
            return false;
        }
        let remote_dir = if cfg.local.webdav_remote_dir.trim().is_empty() {
            "ClipboardX-Sync".to_owned()
        } else {
            cfg.local.webdav_remote_dir.trim().to_owned()
        };
        let username = cfg.local.webdav_username.trim().to_owned();
        let Ok(scope) = super::sync_worker::configured_remote_scope(&cfg) else {
            return false;
        };

        let busy_guard = self.enter_sync_operation();
        self.notify_ui(UiEvent::UpdateStateChanged);

        let engine = self.engine.clone();
        let data_dir = self.paths.data_dir.clone();
        let creds_store = self.sync_credentials.clone();
        let last_status_slot = Arc::clone(&self.last_webdav_sync_status);
        let sink = self.event_sink();

        let last_status_on_err = Arc::clone(&self.last_webdav_sync_status);
        let data_dir_on_err = self.paths.data_dir.clone();
        let sink_on_err = self.event_sink();

        if let Err(err) = std::thread::Builder::new()
            .name("clipboardx-manual-webdav-sync".to_owned())
            .spawn(move || {
                let _guard = busy_guard;
                let now_ms = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_millis() as i64)
                    .unwrap_or(0);

                let (password, e2ee_passphrase, seeded_key) = match creds_store.load_with_cache(&scope) {
                    Ok(Some((pw, pass, cached))) if !pass.is_empty() => (pw, pass, cached),
                    missing => {
                        let err = if missing.is_err() {
                            cbx_sync::SyncError::CredentialsUnreadable
                        } else {
                            cbx_sync::SyncError::CredentialsAbsent
                        };
                        let msg = err.to_string();
                        let prev = last_status_slot.lock().ok().and_then(|g| g.clone());
                        let outcome = cbx_sync::persist_webdav_sync_outcome(
                            &data_dir,
                            prev.as_ref(),
                            now_ms,
                            cbx_domain::WebDavSyncTrigger::Manual,
                            Err(&err),
                        );
                        if let Some(ref persist_err) = outcome.persist_error {
                            tracing::warn!(error = %persist_err, "failed to persist WebDAV sync status");
                        }
                        let rec = outcome.record;
                        if let Ok(mut slot) = last_status_slot.lock() {
                            *slot = Some(rec);
                        }
                        if emit_toast {
                            sink.push_toast(msg);
                        }
                        sink.notify_ui(UiEvent::UpdateStateChanged);
                        return;
                    }
                };

                let exec_res = engine.sync_webdav_with_options(cbx_engine::WebDavSyncOptions {
                    endpoint_url,
                    username,
                    password,
                    remote_dir,
                    e2ee_passphrase,
                    direction: cbx_engine::WebDavSyncDirection::Explicit(cbx_domain::SyncDirection::Bidirectional),
                    data_dir: &data_dir,
                    seeded_derived_key: seeded_key,
                });

                match exec_res {
                    Ok(exec) => {
                            let report = exec.report;
                            let outcome = cbx_sync::persist_webdav_sync_outcome(
                                &data_dir,
                                None,
                                now_ms,
                                cbx_domain::WebDavSyncTrigger::Manual,
                                Ok(report),
                            );
                            if let Some(ref persist_err) = outcome.persist_error {
                                tracing::warn!(error = %persist_err, "failed to persist WebDAV sync status");
                            }
                            let rec = outcome.record;
                            if let Ok(mut slot) = last_status_slot.lock() {
                                *slot = Some(rec);
                            }
                            if report.pulled_events > 0 {
                                sink.notify_ui(UiEvent::HistoryUpdated);
                            }
                            if emit_toast {
                                sink.push_toast(
                                    cbx_config::t!(
                                        "sync.sync_ok",
                                        pushed = report.pushed_events,
                                        pulled = report.pulled_events
                                    )
                                    .into_owned(),
                                );
                            }
                        sink.notify_ui(UiEvent::UpdateStateChanged);
                    }
                    Err(err) => {
                        let prev = last_status_slot.lock().ok().and_then(|g| g.clone());
                        let outcome = cbx_sync::persist_webdav_sync_outcome(
                            &data_dir,
                            prev.as_ref(),
                            now_ms,
                            cbx_domain::WebDavSyncTrigger::Manual,
                            Err(&err),
                        );
                        if let Some(ref persist_err) = outcome.persist_error {
                            tracing::warn!(error = %persist_err, "failed to persist WebDAV sync status");
                        }
                        let rec = outcome.record;
                        if let Ok(mut slot) = last_status_slot.lock() {
                            *slot = Some(rec);
                        }
                        if emit_toast {
                            sink.push_toast(cbx_sync::sanitize_sync_error_summary(
                                &err.to_string(),
                            ));
                        }
                        sink.notify_ui(UiEvent::UpdateStateChanged);
                    }
                }
            })
        {
            tracing::warn!(error = %err, "failed to spawn manual WebDAV sync worker thread");
            let now_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as i64)
                .unwrap_or(0);
            let sync_err =
                cbx_sync::SyncError::Transport(format!("failed to start sync worker: {err}"));
            let prev = last_status_on_err.lock().ok().and_then(|g| g.clone());
            let outcome = cbx_sync::persist_webdav_sync_outcome(
                &data_dir_on_err,
                prev.as_ref(),
                now_ms,
                cbx_domain::WebDavSyncTrigger::Manual,
                Err(&sync_err),
            );
            if let Ok(mut slot) = last_status_on_err.lock() {
                *slot = Some(outcome.record);
            }
            if emit_toast {
                sink_on_err.push_toast(cbx_sync::sanitize_sync_error_summary(&sync_err.to_string()));
            }
            sink_on_err.notify_ui(UiEvent::UpdateStateChanged);
            return false;
        }
        true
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
                cfg.local.ignored_update_version = Some(normalized);
            });
        }
        if let Ok(mut s) = self.update_status.lock() {
            *s = UpdateState::Idle;
        }
        cbx_updater::clear_staged_update_protection(&self.paths.updates_dir);
        self.update_banner_dismissed.store(true, Ordering::Release);
        self.notify_ui(UiEvent::UpdateStateChanged);
    }

    pub fn check_updates_manual(&self) {
        let Ok(mut state) = self.update_status.lock() else {
            return;
        };
        if matches!(*state, UpdateState::Checking | UpdateState::Downloading(_)) {
            return;
        }
        *state = UpdateState::Checking;
        drop(state);
        self.update_banner_dismissed.store(false, Ordering::Release);
        self.notify_ui(UiEvent::UpdateStateChanged);

        spawn_manual_update_check(
            self.snapshot_config().local.update_channel,
            Arc::clone(&self.update_status),
            self.ui.ui_tx.clone(),
            Arc::clone(&self.ui.ui_wakeup),
        );
    }

    /// Opens the official release page in the OS browser when the active installation uses
    /// [`cbx_domain::SelfUpdateStrategy::ExternalManual`], surfacing a toast if launching fails.
    pub fn open_external_release_page(&self, release_url: &str) -> bool {
        let trimmed = release_url.trim();
        if trimmed.is_empty() {
            return false;
        }
        match self.platform.system.open_external_url(trimmed) {
            Ok(()) => true,
            Err(err) => {
                tracing::warn!(error = %err, "failed to open external release page");
                self.push_toast(
                    cbx_config::t!("settings.about.diag_action_failed_toast", error = err)
                        .to_string(),
                );
                false
            }
        }
    }

    pub fn download_update_async(&self, info: UpdateReleaseInfo) {
        if self.update_status.lock().is_err() {
            return;
        }
        if !cbx_updater::is_newer_semver(env!("CARGO_PKG_VERSION"), &info.version) {
            tracing::warn!(
                current = env!("CARGO_PKG_VERSION"),
                candidate = %info.version,
                "refusing to download stale or older update release"
            );
            super::save_or_clear_pending_update(&self.paths.data_dir, None);
            if let Ok(mut s) = self.update_status.lock() {
                *s = UpdateState::UpToDate;
            }
            self.notify_ui(UiEvent::UpdateStateChanged);
            return;
        }
        if matches!(
            self.self_update_strategy(),
            cbx_domain::SelfUpdateStrategy::ExternalManual
        ) {
            let _ = self.open_external_release_page(&info.release_url);
            return;
        }
        let Ok(mut state) = self.update_status.lock() else {
            return;
        };
        if matches!(*state, UpdateState::Downloading(_)) {
            return;
        }
        *state = UpdateState::Downloading(info.clone());
        drop(state);
        self.update_banner_dismissed.store(false, Ordering::Release);
        self.notify_ui(UiEvent::UpdateStateChanged);

        spawn_update_download(
            info,
            self.paths.updates_dir.clone(),
            Arc::clone(&self.update_status),
            self.ui.ui_tx.clone(),
            Arc::clone(&self.ui.ui_wakeup),
        );
    }

    pub fn apply_staged_update(&self) -> Result<UpdateApplyOutcome, ClipboardXError> {
        let Some(_lease) = self.update_status.begin() else {
            return Ok(UpdateApplyOutcome::NoStagedUpdateReady);
        };
        let (version, staged) = match self.update_status() {
            UpdateState::ReadyToRestart { info, staged } => (info.version, staged),
            _ => return Ok(UpdateApplyOutcome::NoStagedUpdateReady),
        };
        if !cbx_updater::is_newer_semver(env!("CARGO_PKG_VERSION"), &version) {
            super::save_or_clear_pending_update(&self.paths.data_dir, None);
            cbx_updater::clear_staged_update_protection(&self.paths.updates_dir);
            if let Ok(mut s) = self.update_status.lock() {
                *s = UpdateState::UpToDate;
            }
            self.notify_ui(UiEvent::UpdateStateChanged);
            return Ok(UpdateApplyOutcome::NoStagedUpdateReady);
        }

        let locale = self.snapshot_config().portable.locale.code().to_owned();
        let staged = (*staged).with_locale(locale);
        match cbx_updater::apply_staged_update(
            staged,
            &self.paths.data_dir,
            self.platform.system.as_ref(),
        ) {
            Ok(outcome) => {
                super::save_or_clear_pending_update(&self.paths.data_dir, None);
                cbx_updater::clear_staged_update_protection(&self.paths.updates_dir);
                if matches!(
                    outcome,
                    UpdateApplyOutcome::SwappedPendingExitRelaunch { .. }
                        | UpdateApplyOutcome::HandoffToHelper
                ) && let Ok(mut s) = self.update_status.lock()
                {
                    *s = UpdateState::AppliedPendingRelaunch(version);
                }
                self.notify_ui(UiEvent::UpdateStateChanged);
                Ok(outcome)
            }
            Err(err) => {
                if let Ok(mut s) = self.update_status.lock() {
                    *s = UpdateState::Error(err.to_string());
                }
                self.notify_ui(UiEvent::UpdateStateChanged);
                Err(ClipboardXError::Updater(err))
            }
        }
    }

    /// Applies the staged update and coordinates either post-lock-release self-relaunch (for
    /// in-place binary/AppImage swaps) or clean exit for a detached installer helper (macOS bundle
    /// transaction or Windows MSI).
    ///
    /// Returns `Ok(true)` when the caller should exit so the relaunch or installer handoff runs.
    #[must_use = "only exit the UI when update handoff returns Ok(true)"]
    pub fn apply_staged_update_and_handoff(&self) -> Result<bool, ClipboardXError> {
        match self.apply_staged_update()? {
            UpdateApplyOutcome::SwappedPendingExitRelaunch { relaunch_target } => {
                if let Err(err) = self.config_persister.flush_now() {
                    tracing::warn!(error = %err, "pre-relaunch config flush failed");
                }
                super::request_relaunch_on_exit(Some(relaunch_target));
                Ok(true)
            }
            UpdateApplyOutcome::HandoffToHelper => {
                if let Err(err) = self.config_persister.flush_now() {
                    tracing::warn!(error = %err, "pre-update-handoff config flush failed");
                }
                Ok(true)
            }
            UpdateApplyOutcome::OpenedExternalDownload { .. }
            | UpdateApplyOutcome::NoStagedUpdateReady => Ok(false),
        }
    }

    /// Returns `true` when any supervised single-process background actor is awaiting respawn
    /// after a transient OS thread-creation failure (`O(1)` lock-free atomic check).
    pub fn has_degraded_background_supervisors(&self) -> bool {
        self.maintenance_worker
            .as_ref()
            .is_some_and(|w| w.needs_respawn())
            || self
                .auto_sync_worker
                .as_ref()
                .is_some_and(|w| w.needs_respawn())
    }

    /// Polls supervised single-process background actors during idle UI heartbeats and respawns
    /// any actor whose thread previously failed to start. Returns `true` if any actor recovered.
    pub fn poll_background_supervisors(&self) -> bool {
        let mut recovered = false;
        if let Some(ref w) = self.maintenance_worker
            && w.poll_health()
        {
            recovered = true;
        }
        if let Some(ref w) = self.auto_sync_worker
            && w.poll_health()
        {
            recovered = true;
        }
        recovered
    }

    /// Toggles OS launch-at-startup. When the OS registration fails, the config is left unchanged
    /// and the error is surfaced so the toggle never diverges from OS startup state.
    #[must_use = "surface OS startup registration failure to the settings UI"]
    pub fn set_launch_at_startup(&self, enabled: bool) -> Result<(), String> {
        self.set_launch_at_startup_with_backend(enabled, self.platform.desktop.as_ref())
    }

    fn set_launch_at_startup_with_backend(
        &self,
        enabled: bool,
        desktop: &dyn cbx_platform::DesktopBackend,
    ) -> Result<(), String> {
        let prev = self.snapshot_config().local.launch_at_startup;
        if prev == enabled {
            return Ok(());
        }

        desktop
            .sync_launch_at_startup(enabled)
            .map_err(|err| err.to_string())?;
        self.mutate_config_locked(|cfg| cfg.local.launch_at_startup = enabled);
        self.save_config(None);
        self.refresh_engine_config();
        self.notify_ui(UiEvent::ConfigUpdated);
        Ok(())
    }
}

#[cfg(test)]
mod launch_startup_tests {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    use cbx_domain::{NativeTrayLabels, PlatformError};
    use cbx_platform::{DesktopBackend, TrayController};

    use super::AppRuntime;

    struct RejectingStartupDesktop {
        fail_sync: AtomicBool,
        os_registered: AtomicBool,
    }

    impl RejectingStartupDesktop {
        fn new(fail_sync: bool) -> Self {
            Self {
                fail_sync: AtomicBool::new(fail_sync),
                os_registered: AtomicBool::new(false),
            }
        }
    }

    impl DesktopBackend for RejectingStartupDesktop {
        fn try_acquire_single_instance(&self) -> Option<Box<dyn Send>> {
            None
        }

        fn sync_launch_at_startup(&self, enabled: bool) -> Result<(), PlatformError> {
            if self.fail_sync.load(Ordering::Acquire) {
                return Err(PlatformError::unsupported(
                    "simulated OS startup registry refusal".to_owned(),
                ));
            }
            self.os_registered.store(enabled, Ordering::Release);
            Ok(())
        }

        fn create_tray(
            &self,
            _initial_labels: &NativeTrayLabels,
        ) -> Result<Box<dyn TrayController>, PlatformError> {
            Err(PlatformError::unsupported("test".to_owned()))
        }
    }

    #[test]
    fn counterexample_launch_at_startup_failure_preserves_config_and_returns_error() {
        let dir = std::env::temp_dir().join(format!(
            "cbx_startup_rollback_{}_{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let desktop = RejectingStartupDesktop::new(true);
        let Ok(rt) = AppRuntime::new_for_headless_ui_test(dir.clone()) else {
            let _ = std::fs::remove_dir_all(&dir);
            panic!("bootstrap headless test runtime failed");
        };
        assert!(!rt.snapshot_config().local.launch_at_startup);

        let err = rt.set_launch_at_startup_with_backend(true, &desktop);
        assert!(
            err.is_err(),
            "OS startup failure must propagate to settings UI"
        );
        assert!(
            !rt.snapshot_config().local.launch_at_startup,
            "config must stay disabled when OS registration fails"
        );
        assert!(!desktop.os_registered.load(Ordering::Acquire));

        // Control: once OS backend permits registration, toggle persists cleanly.
        desktop.fail_sync.store(false, Ordering::Release);
        assert!(
            rt.set_launch_at_startup_with_backend(true, &desktop)
                .is_ok()
        );
        assert!(rt.snapshot_config().local.launch_at_startup);
        assert!(desktop.os_registered.load(Ordering::Acquire));

        // Disabling failure keeps toggle enabled.
        desktop.fail_sync.store(true, Ordering::Release);
        assert!(
            rt.set_launch_at_startup_with_backend(false, &desktop)
                .is_err()
        );
        assert!(rt.snapshot_config().local.launch_at_startup);
        assert!(desktop.os_registered.load(Ordering::Acquire));

        rt.shutdown_gracefully();
        rt.engine.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
