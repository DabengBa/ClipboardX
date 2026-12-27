//! OCR plugin lifecycle and download-status methods of [`AppRuntime`].
//!
//! Moved verbatim from `runtime/services.rs` to keep that file focused; behavior is unchanged.

use std::path::Path;
use std::sync::Arc;

use cbx_domain::InstalledOcrPlugin;
use cbx_domain::{ClipItemId, ClipboardXError};
use cbx_ocr::supports_automatic_rapidocr_download;

use super::ocr_download_worker::{RapidOcrDownloadDeps, spawn_rapidocr_download};
use cbx_ipc::host::OcrDownloadStatus;

use super::{AppRuntime, UiEvent};

impl AppRuntime {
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
        if !self.ocr_worker.enqueue(id)
            && let Ok(mut set) = self.ocr_in_flight.lock()
        {
            set.remove(&id);
            self.notify_ui(UiEvent::HistoryUpdated);
        }
    }

    pub(super) fn shutdown_ocr(&self) {
        self.ocr_plugins.cancel();
        if !self.ocr_worker.shutdown() {
            tracing::warn!("OCR worker shutdown was not confirmed");
        }
        if let Ok(mut set) = self.ocr_in_flight.lock() {
            set.clear();
        }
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
        self.ocr_registry.is_available_fast()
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
        if let Some(plugin_id) = self.snapshot_config().local.active_ocr_plugin.clone() {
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

    /// Releases the warm OCR worker and invalidates the availability registry before modifying files.
    pub fn begin_ocr_plugin_change(&self) {
        self.ocr_registry.invalidate();
        self.ocr_worker.release_warm_worker();
    }

    /// Commits the outcome of an OCR plugin installation on the UI thread, activating the plugin on success.
    pub fn finish_ocr_plugin_install(
        &self,
        install_res: Result<InstalledOcrPlugin, ClipboardXError>,
    ) -> Result<InstalledOcrPlugin, ClipboardXError> {
        let installed = match install_res {
            Ok(plugin) => plugin,
            Err(err) => {
                let current_plugin = self.snapshot_config().local.active_ocr_plugin.clone();
                self.ocr_registry.refresh(current_plugin.as_deref());
                return Err(err);
            }
        };
        let plugin_id = installed.manifest.id.clone();
        self.update_config(|c| c.local.active_ocr_plugin = Some(plugin_id.clone()));
        self.ocr_registry.refresh(Some(&plugin_id));
        Ok(installed)
    }

    pub fn install_ocr_plugin(
        &self,
        source: &str,
        expected_sha256: Option<&str>,
    ) -> Result<InstalledOcrPlugin, ClipboardXError> {
        let trimmed = source.trim();
        self.begin_ocr_plugin_change();
        let install_res = if trimmed.to_ascii_lowercase().starts_with("https://") {
            let sha = expected_sha256.unwrap_or("").trim();
            self.ocr_plugins.install_from_url(trimmed, sha)
        } else {
            self.ocr_plugins
                .install_from_local_zip(Path::new(trimmed), expected_sha256)
        };
        self.finish_ocr_plugin_install(install_res.map_err(Into::into))
    }

    pub fn uninstall_ocr_plugin(&self, plugin_id: &str) -> Result<(), ClipboardXError> {
        self.ocr_registry.invalidate();
        self.ocr_worker.release_warm_worker();
        if let Err(err) = self.ocr_plugins.uninstall(plugin_id) {
            let current_plugin = self.snapshot_config().local.active_ocr_plugin.clone();
            self.ocr_registry.refresh(current_plugin.as_deref());
            return Err(err.into());
        }
        let cfg = self.snapshot_config();
        if cfg.local.active_ocr_plugin.as_deref() == Some(plugin_id) {
            self.update_config(|c| c.local.active_ocr_plugin = None);
        } else {
            self.ocr_registry
                .refresh(cfg.local.active_ocr_plugin.as_deref());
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
            ocr_registry: Arc::clone(&self.ocr_registry),
            ocr_worker: self.ocr_worker.clone(),
            status_arc: Arc::clone(&self.ocr_download_status),
            config_arc: Arc::clone(&self.config),
            config_write_lock: Arc::clone(&self.config_write_lock),
            engine: self.engine.clone(),
            config_persister: self.config_persister.clone(),
            maintenance_worker: self.maintenance_worker.clone(),
            ui_tx: self.ui.ui_tx.clone(),
            ui_wakeup: Arc::clone(&self.ui.ui_wakeup),
        });
    }
}
