//! Refreshes settings capability and tab data on relevant UI events.

use cbx_domain::SettingsTab;
use gpui_kit::Context;

use crate::SettingsView;

impl SettingsView {
    /// Refreshes disk and capability metrics for the currently active tab outside animation frames.
    pub fn refresh_active_tab_metrics(&mut self) {
        self.refresh_tab_metrics(self.active_tab);
    }

    /// Reprobes displayed desktop capabilities after a window activation or settings action.
    pub fn refresh_platform_capabilities(&mut self, cx: &mut Context<'_, Self>) {
        let capabilities = self.ports.shell().capabilities();
        if capabilities != self.cached_capabilities {
            self.cached_capabilities = capabilities;
            cx.notify();
        }
    }

    /// Lightweight refresh of the persisted latest WebDAV sync summary (zero disk tree scan).
    pub fn refresh_last_sync_status(&mut self) {
        self.sync.cached_last_status = self.ports.sync().load_last_webdav_sync_status();
    }

    pub(crate) fn refresh_tab_metrics(&mut self, tab: SettingsTab) {
        self.cached_capabilities = self.ports.shell().capabilities();
        match tab {
            SettingsTab::StorageBackup => {
                self.storage.cached_total_count = self
                    .ports
                    .maintenance()
                    .maintenance_status()
                    .total_clip_count;
                self.storage.cached_usage = self.ports.data().storage_breakdown();
                self.storage.cached_ditto_path = self.ports.data().default_ditto_db_path();
                self.sync.cached_last_status = self.ports.sync().load_last_webdav_sync_status();
            }
            SettingsTab::OcrPlugins => {
                self.cached_ocr_plugins = self.ports.ocr().list_ocr_plugins();
            }
            SettingsTab::AboutUpdates => {
                self.cached_update_strategy = self.ports.updates().self_update_strategy();
            }
            SettingsTab::GeneralPaste | SettingsTab::PrivacyFilter => {
                self.privacy.running_apps = self.ports.desktop().list_running_desktop_apps();
            }
            SettingsTab::WindowSticker
            | SettingsTab::Hotkeys
            | SettingsTab::AppearanceTheme
            | SettingsTab::AccountVault => {}
        }
    }
}
